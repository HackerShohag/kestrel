// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `kestrel-blk`: the block layer.
//!
//! - [`Device`]: what a block driver provides. It has one or more queues,
//!   as an NVMe controller has a submission and completion queue pair per
//!   core, and finishes requests by completing their [`Completion`].
//! - [`Disk`]: what file systems use. It checks every request against the
//!   device's size and puts it on the queue of the CPU it is made on, so
//!   CPUs never share a block-layer lock.
//! - [`cache::Cache`]: the page cache, write-back, in shards.
//! - [`partitions`]: partition tables (GPT), and partitions as devices.
//! - `ramdisk::RamDisk`: a device in memory (machine only).
//!
//! A request owns its buffer. The buffer goes to the driver with the
//! request and comes back with the completion, so nothing else can touch
//! it in between.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod cache;
pub mod genhd;
pub mod partitions;
#[cfg(target_os = "none")]
pub mod ramdisk;

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use kestrel_core::sync::SpinLock;
use kestrel_vfs::{Errno, Result};

/// The size of a block, the unit of every request. The same as a page, so
/// that the page cache holds whole blocks.
pub const BLOCK_SIZE: usize = 4096;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Operation {
    /// Fill the buffer from the device.
    Read,
    /// Store the buffer on the device.
    Write,
    /// Make every completed write durable.
    Flush,
}

/// One request: `data.len() / BLOCK_SIZE` blocks from `block` on.
#[derive(Debug)]
pub struct Request {
    pub operation: Operation,
    pub block: u64,
    pub data: Vec<u8>,
}

struct Done {
    result: SpinLock<Option<Result<Vec<u8>>>>,
    #[cfg(target_os = "none")]
    waiters: kestrel_sync::WaitQueue,
}

/// How a request ends: its buffer back, or an error. The driver completes
/// it, from any context; the submitter waits for it.
#[derive(Clone)]
pub struct Completion(Arc<Done>);

impl Completion {
    fn new() -> Completion {
        Completion(Arc::new(Done {
            result: SpinLock::new(None),
            #[cfg(target_os = "none")]
            waiters: kestrel_sync::WaitQueue::new(),
        }))
    }

    /// The driver's part: the request is finished. Only the first call
    /// counts.
    pub fn complete(&self, result: Result<Vec<u8>>) {
        {
            let mut slot = self.0.result.lock();
            if slot.is_none() {
                *slot = Some(result);
            }
        }
        #[cfg(target_os = "none")]
        self.0.waiters.wake_all();
    }

    /// Whether the request has finished.
    pub fn is_done(&self) -> bool {
        self.0.result.lock().is_some()
    }

    /// Wait for the request to finish.
    pub fn wait(self) -> Result<Vec<u8>> {
        #[cfg(target_os = "none")]
        return self.0.waiters.wait_until(|| self.0.result.lock().take());
        #[cfg(not(target_os = "none"))]
        self.0
            .result
            .lock()
            .take()
            .expect("host test devices finish at once")
    }
}

/// A block driver.
pub trait Device: Send + Sync {
    /// How many blocks it holds.
    fn blocks(&self) -> u64;

    /// How many queues it has. Requests on different queues share
    /// nothing in the block layer.
    fn queues(&self) -> usize {
        1
    }

    /// Whether it refuses writes (Linux's `get_disk_ro`): the block layer
    /// fails them with `EROFS` before the driver sees them.
    fn read_only(&self) -> bool {
        false
    }

    /// Whether it takes a write of `blocks` blocks from `block` on. A
    /// read-only device may still take writes in some places, a phone's
    /// disk in the one partition opened for them, and says so here; the
    /// block layer refuses every other write with `EROFS`.
    fn writable(&self, block: u64, blocks: u64) -> bool {
        let _ = (block, blocks);
        !self.read_only()
    }

    /// The size of its logical blocks (sectors), which partition tables
    /// count in; a divisor of [`BLOCK_SIZE`].
    fn logical_block_size(&self) -> usize {
        BLOCK_SIZE
    }

    /// Start `request` on queue `queue` (below [`queues`](Device::queues))
    /// and complete `done` when it has finished, perhaps before returning.
    /// The block layer has checked the request against the device's size.
    fn submit(&self, queue: usize, request: Request, done: Completion);
}

/// A device as file systems use it.
pub struct Disk {
    device: Arc<dyn Device>,
    blocks: u64,
    /// Requests made on each queue, for tests and statistics.
    submitted: Vec<AtomicU64>,
}

/// The queue for the calling CPU.
fn this_cpu() -> usize {
    #[cfg(target_os = "none")]
    return kestrel_core::cpu::current_id();
    #[cfg(not(target_os = "none"))]
    0
}

impl Disk {
    pub fn new(device: Arc<dyn Device>) -> Disk {
        let queues = device.queues().max(1);
        Disk {
            blocks: device.blocks(),
            device,
            submitted: (0..queues).map(|_| AtomicU64::new(0)).collect(),
        }
    }

    pub fn blocks(&self) -> u64 {
        self.blocks
    }

    pub fn queues(&self) -> usize {
        self.submitted.len()
    }

    /// Whether the device refuses writes.
    pub fn read_only(&self) -> bool {
        self.device.read_only()
    }

    /// Whether it takes a write of `blocks` blocks from `block` on.
    pub fn writable(&self, block: u64, blocks: u64) -> bool {
        self.device.writable(block, blocks)
    }

    /// Requests made on queue `queue` so far.
    pub fn submitted(&self, queue: usize) -> u64 {
        self.submitted
            .get(queue)
            .map_or(0, |count| count.load(Ordering::Relaxed))
    }

    /// Start a request on this CPU's queue. Requests outside the device or
    /// with a buffer that is not whole blocks are refused here, before the
    /// driver sees them, and so are writes where the device does not take
    /// them ([`Device::writable`]); a flush of a read-only device has
    /// nothing to do.
    pub fn submit(&self, request: Request) -> Result<Completion> {
        if request.operation == Operation::Flush {
            if self.device.read_only() {
                let done = Completion::new();
                done.complete(Ok(Vec::new()));
                return Ok(done);
            }
        } else {
            let count = request.data.len() / BLOCK_SIZE;
            if count == 0 || !request.data.len().is_multiple_of(BLOCK_SIZE) {
                return Err(Errno::EINVAL);
            }
            let end = request.block.checked_add(count as u64).ok_or(Errno::EIO)?;
            if end > self.blocks {
                return Err(Errno::EIO);
            }
            if request.operation == Operation::Write
                && !self.device.writable(request.block, count as u64)
            {
                return Err(Errno::EROFS);
            }
        }
        let queue = this_cpu() % self.submitted.len();
        self.submitted[queue].fetch_add(1, Ordering::Relaxed);
        let done = Completion::new();
        self.device.submit(queue, request, done.clone());
        Ok(done)
    }

    /// Read `count` blocks from `block` on.
    pub fn read(&self, block: u64, count: usize) -> Result<Vec<u8>> {
        let data = alloc::vec![0; count * BLOCK_SIZE];
        let data = self
            .submit(Request {
                operation: Operation::Read,
                block,
                data,
            })?
            .wait()?;
        if data.len() != count * BLOCK_SIZE {
            // A driver that hands back the wrong buffer is a driver bug;
            // the caller gets an error, not short data.
            return Err(Errno::EIO);
        }
        Ok(data)
    }

    /// Write whole blocks from `block` on.
    pub fn write(&self, block: u64, data: Vec<u8>) -> Result<()> {
        self.submit(Request {
            operation: Operation::Write,
            block,
            data,
        })?
        .wait()
        .map(|_| ())
    }

    /// Make every completed write durable.
    pub fn flush(&self) -> Result<()> {
        self.submit(Request {
            operation: Operation::Flush,
            block: 0,
            data: Vec::new(),
        })?
        .wait()
        .map(|_| ())
    }
}

/// A device in ordinary memory, for host tests. Its contents can be
/// copied out as they would survive a power cut: what was written, not
/// what a cache above it still holds.
#[cfg(test)]
pub mod memory {
    use super::*;

    pub struct MemoryDisk {
        pub blocks: SpinLock<Vec<u8>>,
        pub queues: usize,
        pub writes: AtomicU64,
        pub read_only: core::sync::atomic::AtomicBool,
        /// Blocks `start..end` that a read-only disk still takes writes to.
        pub window: SpinLock<Option<(u64, u64)>>,
        pub sector: usize,
    }

    impl MemoryDisk {
        pub fn new(blocks: u64) -> Arc<MemoryDisk> {
            Self::from_image(alloc::vec![0; blocks as usize * BLOCK_SIZE])
        }

        pub fn from_image(image: Vec<u8>) -> Arc<MemoryDisk> {
            Arc::new(MemoryDisk {
                blocks: SpinLock::new(image),
                queues: 2,
                writes: AtomicU64::new(0),
                read_only: core::sync::atomic::AtomicBool::new(false),
                window: SpinLock::new(None),
                sector: BLOCK_SIZE,
            })
        }

        pub fn image(&self) -> Vec<u8> {
            self.blocks.lock().clone()
        }
    }

    impl Device for MemoryDisk {
        fn blocks(&self) -> u64 {
            (self.blocks.lock().len() / BLOCK_SIZE) as u64
        }

        fn queues(&self) -> usize {
            self.queues
        }

        fn read_only(&self) -> bool {
            self.read_only.load(Ordering::Relaxed)
        }

        fn writable(&self, block: u64, blocks: u64) -> bool {
            !self.read_only()
                || self
                    .window
                    .lock()
                    .is_some_and(|(start, end)| block >= start && block + blocks <= end)
        }

        fn logical_block_size(&self) -> usize {
            self.sector
        }

        fn submit(&self, _queue: usize, mut request: Request, done: Completion) {
            let start = request.block as usize * BLOCK_SIZE;
            let mut blocks = self.blocks.lock();
            match request.operation {
                Operation::Read => {
                    let len = request.data.len();
                    request.data.copy_from_slice(&blocks[start..start + len]);
                }
                Operation::Write => {
                    self.writes.fetch_add(1, Ordering::Relaxed);
                    blocks[start..start + request.data.len()].copy_from_slice(&request.data);
                }
                Operation::Flush => {}
            }
            drop(blocks);
            done.complete(Ok(request.data));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::memory::MemoryDisk;
    use super::*;

    #[test]
    fn requests_are_checked_before_the_driver() {
        let disk = Disk::new(MemoryDisk::new(8));
        assert_eq!(disk.blocks(), 8);
        assert_eq!(disk.queues(), 2);
        let mut data = alloc::vec![7u8; BLOCK_SIZE * 2];
        data[BLOCK_SIZE] = 9;
        disk.write(6, data).unwrap();
        let back = disk.read(6, 2).unwrap();
        assert_eq!((back[0], back[BLOCK_SIZE]), (7, 9));
        assert_eq!(disk.read(7, 2), Err(Errno::EIO));
        assert_eq!(disk.read(u64::MAX, 1), Err(Errno::EIO));
        assert_eq!(disk.write(0, alloc::vec![0; 100]), Err(Errno::EINVAL));
        assert_eq!(disk.write(0, Vec::new()), Err(Errno::EINVAL));
        disk.flush().unwrap();
        assert_eq!(disk.submitted(0), 3);
    }
}
