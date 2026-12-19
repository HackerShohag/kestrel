// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The pages of shared mappings: one frame per page of what is mapped,
//! the same frame in every mapping of it, so that processes that map one
//! file (or share anonymous memory after `fork`) see each other's writes,
//! as on Linux.
//!
//! A file's pages are kept per inode while some mapping holds them, and
//! filled from the file the first time a mapping touches them. Reads and
//! writes through the file (`read`, `write`, `pread`...) go to the same
//! pages while they are kept, so the file and its mappings agree; the
//! pages go back to the file when a mapping is synced or unmapped
//! (`Memory::write_back`), and are freed with the last mapping.

use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

use kestrel_core::mm::PAGE_SIZE;
use kestrel_core::mm::vm::UFrame;
use kestrel_core::sync::SpinLock;
use kestrel_vfs::{FileType, Inode};

use crate::file::File;

const PAGE: u64 = PAGE_SIZE as u64;

/// The files whose pages are kept, by inode (its address, unique while
/// the pages hold the file open).
static CACHE: SpinLock<BTreeMap<usize, Weak<Pages>>> = SpinLock::new(BTreeMap::new());
/// How many files are in `CACHE`: reads and writes look there only when
/// some are.
static CACHED: AtomicUsize = AtomicUsize::new(0);

/// The pages of one shared mapping's object: a file, anonymous memory, or
/// a System V segment.
pub struct Pages {
    /// What fills a page the first time it is wanted; anonymous memory
    /// starts zeroed.
    source: Option<Arc<dyn File>>,
    /// Its key in `CACHE`, for a file's pages.
    key: Option<usize>,
    frames: SpinLock<BTreeMap<u64, UFrame>>,
}

fn key(inode: &Arc<dyn Inode>) -> usize {
    Arc::as_ptr(inode) as *const u8 as usize
}

impl Pages {
    /// Anonymous shared memory (`MAP_SHARED | MAP_ANONYMOUS`).
    pub fn anonymous() -> Arc<Pages> {
        Arc::new(Pages {
            source: None,
            key: None,
            frames: SpinLock::new(BTreeMap::new()),
        })
    }

    /// Pages that exist already (a System V segment's).
    pub fn of_frames(frames: &[UFrame]) -> Arc<Pages> {
        let pages = (0..).zip(frames.iter().cloned()).collect();
        Arc::new(Pages {
            source: None,
            key: None,
            frames: SpinLock::new(pages),
        })
    }

    /// The pages of `file`: a regular file's are shared with every other
    /// mapping of it; another file (a device) gets pages of its own,
    /// filled from it.
    pub fn of_file(file: &Arc<dyn File>) -> Arc<Pages> {
        let Some(open) = file
            .vfs()
            .filter(|_| file.metadata().kind == FileType::Regular)
        else {
            return Arc::new(Pages {
                source: Some(file.clone()),
                key: None,
                frames: SpinLock::new(BTreeMap::new()),
            });
        };
        let key = key(open.inode());
        let mut cache = CACHE.lock();
        if let Some(pages) = cache.get(&key).and_then(Weak::upgrade) {
            return pages;
        }
        let pages = Arc::new(Pages {
            source: Some(file.clone()),
            key: Some(key),
            frames: SpinLock::new(BTreeMap::new()),
        });
        if cache.insert(key, Arc::downgrade(&pages)).is_none() {
            CACHED.fetch_add(1, Ordering::Relaxed);
        }
        pages
    }

    /// The frame of page `index`, made (and filled) if it is not there.
    /// `None` when memory runs out.
    pub fn frame(&self, index: u64) -> Option<UFrame> {
        if let Some(frame) = self.frames.lock().get(&index) {
            return Some(frame.clone());
        }
        // Filled without the lock, which is a spin lock: reading the file
        // may wait for a disk.
        let frame = UFrame::alloc_zeroed()?;
        if let Some(source) = &self.source {
            fill(source.as_ref(), index * PAGE, &frame);
        }
        // Whoever filled the page first gives everyone its frame.
        Some(self.frames.lock().entry(index).or_insert(frame).clone())
    }

    /// Whether page `index` has a frame (`mincore`).
    pub fn has(&self, index: u64) -> bool {
        self.frames.lock().contains_key(&index)
    }

    /// The frames that hold any of `offset..offset + len`, with where.
    fn covering(&self, offset: u64, len: usize) -> Vec<(u64, UFrame)> {
        let first = offset / PAGE;
        let last = (offset + len as u64).div_ceil(PAGE);
        self.frames
            .lock()
            .range(first..last)
            .map(|(&index, frame)| (index, frame.clone()))
            .collect()
    }
}

impl Drop for Pages {
    fn drop(&mut self) {
        if let Some(key) = self.key {
            let mut cache = CACHE.lock();
            // A mapping made since may have put new pages there.
            if cache.get(&key).is_some_and(|weak| weak.strong_count() == 0) {
                cache.remove(&key);
                CACHED.fetch_sub(1, Ordering::Relaxed);
            }
        }
    }
}

/// Fill `frame` with the file's bytes at `offset`; past the end, zeros.
/// Straight from the file system: the kept pages are what is being made.
fn fill(source: &dyn File, offset: u64, frame: &UFrame) {
    let mut data = alloc::vec![0u8; PAGE as usize];
    let mut done = 0;
    while done < data.len() {
        let read = match source.vfs() {
            Some(open) => open.read_at(offset + done as u64, &mut data[done..]),
            None => source.read_at(offset + done as u64, &mut data[done..]),
        };
        match read {
            Ok(0) | Err(_) => break,
            Ok(read) => done += read,
        }
    }
    let _ = frame.write_bytes(0, &data);
}

/// The kept pages of `inode`, if a mapping holds them.
fn kept(inode: &Arc<dyn Inode>) -> Option<Arc<Pages>> {
    if CACHED.load(Ordering::Relaxed) == 0 {
        return None;
    }
    // Bound first: the cache lock is not held while the pages are used.
    CACHE.lock().get(&key(inode)).and_then(Weak::upgrade)
}

/// `buffer` was just read from `inode` at `offset`: what mappings wrote
/// and has not gone back to the file yet replaces it.
pub fn read(inode: &Arc<dyn Inode>, offset: u64, buffer: &mut [u8]) {
    let Some(pages) = kept(inode) else {
        return;
    };
    for (index, frame) in pages.covering(offset, buffer.len()) {
        let (from, to) = overlap(index, offset, buffer.len());
        let within = (from - index * PAGE) as usize;
        let at = (from - offset) as usize;
        let _ = frame.read_bytes(within, &mut buffer[at..at + (to - from) as usize]);
    }
}

/// `data` was just written to `inode` at `offset`: mappings see it.
pub fn wrote(inode: &Arc<dyn Inode>, offset: u64, data: &[u8]) {
    let Some(pages) = kept(inode) else {
        return;
    };
    for (index, frame) in pages.covering(offset, data.len()) {
        let (from, to) = overlap(index, offset, data.len());
        let within = (from - index * PAGE) as usize;
        let at = (from - offset) as usize;
        let _ = frame.write_bytes(within, &data[at..at + (to - from) as usize]);
    }
}

/// `inode` was cut to `size`: what lay past it reads as zeros if the file
/// grows again, as it does from the file system.
pub fn truncated(inode: &Arc<dyn Inode>, size: u64) {
    let Some(pages) = kept(inode) else {
        return;
    };
    let zeros = [0u8; PAGE as usize];
    for (index, frame) in pages.covering(size, usize::MAX / 2) {
        let within = size.saturating_sub(index * PAGE).min(PAGE) as usize;
        let _ = frame.write_bytes(within, &zeros[within..]);
    }
}

/// The part of page `index` that `offset..offset + len` covers.
fn overlap(index: u64, offset: u64, len: usize) -> (u64, u64) {
    let from = offset.max(index * PAGE);
    let to = (offset + len as u64).min((index + 1) * PAGE);
    (from, to)
}
