// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The page cache: blocks of a [`Disk`] kept in memory.
//!
//! Write-back: a write changes the cached block and marks it dirty, and
//! [`Cache::sync`] writes dirty blocks out in block order and flushes the
//! device. A file system that needs an order between writes (a log before
//! its checkpoint) syncs in between.
//!
//! The cache is split into shards by block number, each with its own lock,
//! so that CPUs working on different blocks do not meet on a lock. Each
//! shard holds at most its share of the capacity and drops the block used
//! longest ago, writing it out first if it is dirty.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use kestrel_core::sync::SpinLock;
use kestrel_vfs::{Errno, Result};

use crate::{BLOCK_SIZE, Disk};

struct Page {
    data: Vec<u8>,
    dirty: bool,
    /// When it was last used, by the shard's clock.
    used: u64,
}

#[derive(Default)]
struct Shard {
    pages: BTreeMap<u64, Page>,
    clock: u64,
}

/// What the cache did, for tests and statistics.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Stats {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub writebacks: u64,
}

pub struct Cache {
    disk: Arc<Disk>,
    shards: Vec<SpinLock<Shard>>,
    per_shard: usize,
    hits: AtomicU64,
    misses: AtomicU64,
    evictions: AtomicU64,
    writebacks: AtomicU64,
}

impl Cache {
    /// A cache of at most `capacity` blocks (at least one per shard) in
    /// `shards` shards.
    pub fn new(disk: Arc<Disk>, capacity: usize, shards: usize) -> Cache {
        let shards = shards.max(1);
        Cache {
            disk,
            per_shard: capacity.div_ceil(shards).max(1),
            shards: (0..shards)
                .map(|_| SpinLock::new(Shard::default()))
                .collect(),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
            evictions: AtomicU64::new(0),
            writebacks: AtomicU64::new(0),
        }
    }

    pub fn disk(&self) -> &Arc<Disk> {
        &self.disk
    }

    pub fn stats(&self) -> Stats {
        Stats {
            hits: self.hits.load(Ordering::Relaxed),
            misses: self.misses.load(Ordering::Relaxed),
            evictions: self.evictions.load(Ordering::Relaxed),
            writebacks: self.writebacks.load(Ordering::Relaxed),
        }
    }

    fn shard(&self, block: u64) -> &SpinLock<Shard> {
        &self.shards[(block % self.shards.len() as u64) as usize]
    }

    /// Make room in `shard` for one more page.
    fn make_room(&self, shard: &mut Shard) -> Result<()> {
        while shard.pages.len() >= self.per_shard {
            let (&oldest, _) = shard
                .pages
                .iter()
                .min_by_key(|(_, page)| page.used)
                .expect("a full shard has pages");
            let page = shard.pages.remove(&oldest).expect("just found");
            if page.dirty {
                self.writebacks.fetch_add(1, Ordering::Relaxed);
                if let Err(error) = self.disk.write(oldest, page.data.clone()) {
                    // Keep it rather than lose the data.
                    shard.pages.insert(oldest, page);
                    return Err(error);
                }
            }
            self.evictions.fetch_add(1, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Run `action` on the cached block, reading it in first unless
    /// `whole` says it is about to be overwritten completely.
    fn with_page<R>(
        &self,
        block: u64,
        whole: bool,
        action: impl FnOnce(&mut Page) -> R,
    ) -> Result<R> {
        if block >= self.disk.blocks() {
            return Err(Errno::EIO);
        }
        let mut shard = self.shard(block).lock();
        shard.clock += 1;
        let now = shard.clock;
        if !shard.pages.contains_key(&block) {
            self.misses.fetch_add(1, Ordering::Relaxed);
            let data = if whole {
                alloc::vec![0; BLOCK_SIZE]
            } else {
                self.disk.read(block, 1)?
            };
            self.make_room(&mut shard)?;
            shard.pages.insert(
                block,
                Page {
                    data,
                    dirty: false,
                    used: now,
                },
            );
        } else {
            self.hits.fetch_add(1, Ordering::Relaxed);
        }
        let page = shard.pages.get_mut(&block).expect("just made sure");
        page.used = now;
        Ok(action(page))
    }

    /// Copy part of a block out, from `offset` within it.
    pub fn read(&self, block: u64, offset: usize, buffer: &mut [u8]) -> Result<()> {
        let end = offset
            .checked_add(buffer.len())
            .filter(|&end| end <= BLOCK_SIZE);
        let end = end.ok_or(Errno::EINVAL)?;
        self.with_page(block, false, |page| {
            buffer.copy_from_slice(&page.data[offset..end])
        })
    }

    /// Change part of a block, from `offset` within it.
    pub fn write(&self, block: u64, offset: usize, data: &[u8]) -> Result<()> {
        let end = offset
            .checked_add(data.len())
            .filter(|&end| end <= BLOCK_SIZE);
        let end = end.ok_or(Errno::EINVAL)?;
        let whole = offset == 0 && end == BLOCK_SIZE;
        self.with_page(block, whole, |page| {
            page.data[offset..end].copy_from_slice(data);
            page.dirty = true;
        })
    }

    /// Write every dirty block to the device, in block order, and flush it.
    pub fn sync(&self) -> Result<()> {
        let mut dirty: Vec<(u64, Vec<u8>)> = Vec::new();
        for shard in &self.shards {
            let mut shard = shard.lock();
            for (&block, page) in shard.pages.iter_mut().filter(|(_, page)| page.dirty) {
                dirty.push((block, page.data.clone()));
                page.dirty = false;
            }
        }
        dirty.sort_unstable_by_key(|(block, _)| *block);
        // Neighbouring blocks go out as one request.
        let mut index = 0;
        while index < dirty.len() {
            let start = dirty[index].0;
            let mut data = Vec::new();
            let mut next = start;
            while index < dirty.len() && dirty[index].0 == next && data.len() < 64 * BLOCK_SIZE {
                data.extend_from_slice(&dirty[index].1);
                next += 1;
                index += 1;
            }
            self.writebacks.fetch_add(next - start, Ordering::Relaxed);
            if let Err(error) = self.disk.write(start, data) {
                // Mark what did not go out as dirty again.
                for (block, data) in &dirty[index - (next - start) as usize..] {
                    let _ = self.write(*block, 0, data);
                }
                return Err(error);
            }
        }
        self.disk.flush()
    }

    /// Forget every cached block, dirty or not: what a power cut does.
    pub fn drop_all(&self) {
        for shard in &self.shards {
            shard.lock().pages.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::MemoryDisk;

    #[test]
    fn writes_stay_in_the_cache_until_sync() {
        let device = MemoryDisk::new(16);
        let cache = Cache::new(Arc::new(Disk::new(device.clone())), 8, 2);
        cache.write(3, 10, b"hello").unwrap();
        let mut back = [0u8; 5];
        cache.read(3, 10, &mut back).unwrap();
        assert_eq!(&back, b"hello");
        // Not on the device yet.
        assert_eq!(&device.image()[3 * BLOCK_SIZE + 10..][..5], &[0; 5]);
        cache.sync().unwrap();
        assert_eq!(&device.image()[3 * BLOCK_SIZE + 10..][..5], b"hello");
        assert_eq!(cache.read(16, 0, &mut back), Err(Errno::EIO));
        assert_eq!(cache.read(0, 4094, &mut back), Err(Errno::EINVAL));
    }

    #[test]
    fn a_full_cache_writes_back_what_it_drops() {
        let device = MemoryDisk::new(64);
        let cache = Cache::new(Arc::new(Disk::new(device.clone())), 4, 1);
        for block in 0..10u64 {
            cache
                .write(block, 0, &[block as u8 + 1; BLOCK_SIZE])
                .unwrap();
        }
        let stats = cache.stats();
        assert_eq!(stats.evictions, 6);
        // The oldest blocks went to the device when they were dropped.
        assert_eq!(device.image()[0], 1);
        assert_eq!(device.image()[5 * BLOCK_SIZE], 6);
        // A whole-block write needs no read.
        assert_eq!(stats.misses, 10);
        let mut byte = [0u8];
        cache.read(0, 0, &mut byte).unwrap();
        assert_eq!(byte[0], 1);
        cache.sync().unwrap();
        cache.drop_all();
        for block in 0..10u64 {
            cache.read(block, 7, &mut byte).unwrap();
            assert_eq!(byte[0], block as u8 + 1);
        }
    }

    #[test]
    fn a_power_cut_loses_what_was_not_synced() {
        let device = MemoryDisk::new(8);
        let cache = Cache::new(Arc::new(Disk::new(device.clone())), 8, 4);
        cache.write(1, 0, b"kept").unwrap();
        cache.sync().unwrap();
        cache.write(2, 0, b"lost").unwrap();
        cache.drop_all();
        let mut text = [0u8; 4];
        cache.read(1, 0, &mut text).unwrap();
        assert_eq!(&text, b"kept");
        cache.read(2, 0, &mut text).unwrap();
        assert_eq!(&text, &[0; 4]);
    }
}
