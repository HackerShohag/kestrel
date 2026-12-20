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

/// The most blocks a request is made of before it is split to the
/// device's limit: Linux builds a bio of at most `BIO_MAX_VECS` pages and
/// splits each bio on its own, so a long request is cut here first.
pub const BIO_MAX_BLOCKS: usize = 256;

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
    /// Set for a piece of a request the block layer split: where its
    /// result goes instead.
    piece: Option<(Arc<Split>, usize)>,
}

/// A request cut to what the device takes in one ([`Device::max_blocks`]),
/// as Linux splits a bio to its queue's limits: the pieces' results, and
/// the completion of the whole, which ends when its last piece does.
struct Split {
    whole: Completion,
    pieces: SpinLock<Pieces>,
}

struct Pieces {
    /// Each piece's result, once it has one.
    results: Vec<Option<Result<Vec<u8>>>>,
    left: usize,
}

impl Split {
    fn piece_done(&self, index: usize, result: Result<Vec<u8>>) {
        let results = {
            let mut pieces = self.pieces.lock();
            let Some(slot @ None) = pieces.results.get_mut(index) else {
                return;
            };
            *slot = Some(result);
            pieces.left -= 1;
            if pieces.left > 0 {
                return;
            }
            core::mem::take(&mut pieces.results)
        };
        // The whole fails with the first piece that failed.
        let mut data = Vec::new();
        for result in results.into_iter().flatten() {
            match result {
                Ok(piece) => data.extend_from_slice(&piece),
                Err(error) => {
                    self.whole.complete(Err(error));
                    return;
                }
            }
        }
        self.whole.complete(Ok(data));
    }
}

/// How a request ends: its buffer back, or an error. The driver completes
/// it, from any context; the submitter waits for it.
#[derive(Clone)]
pub struct Completion(Arc<Done>);

impl Completion {
    fn new() -> Completion {
        Completion::with(None)
    }

    fn with(piece: Option<(Arc<Split>, usize)>) -> Completion {
        Completion(Arc::new(Done {
            result: SpinLock::new(None),
            #[cfg(target_os = "none")]
            waiters: kestrel_sync::WaitQueue::new(),
            piece,
        }))
    }

    /// The driver's part: the request is finished. Only the first call
    /// counts.
    pub fn complete(&self, result: Result<Vec<u8>>) {
        if let Some((split, index)) = &self.0.piece {
            split.piece_done(*index, result);
            return;
        }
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

    /// The most blocks one request may hold (what Linux derives from a
    /// queue's limits). The block layer splits longer ones into pieces
    /// that end together, so the driver never sees them.
    fn max_blocks(&self) -> usize {
        usize::MAX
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

    /// Start a request on this CPU's queue, in pieces if it is longer than
    /// the device takes ([`Device::max_blocks`]). Requests outside the device or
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
        let most = self.device.max_blocks().max(1).saturating_mul(BLOCK_SIZE);
        if request.data.len() > most.min(BIO_MAX_BLOCKS * BLOCK_SIZE) {
            return Ok(self.split(queue, request, most));
        }
        self.submitted[queue].fetch_add(1, Ordering::Relaxed);
        let done = Completion::new();
        self.device.submit(queue, request, done.clone());
        Ok(done)
    }

    /// Submit `request` as pieces, in order, on `queue`: bios of
    /// [`BIO_MAX_BLOCKS`], each cut to pieces of at most `most` bytes, the
    /// front first, as Linux sends a split bio.
    fn split(&self, queue: usize, request: Request, most: usize) -> Completion {
        let Request {
            operation,
            block,
            data,
        } = request;
        let lengths: Vec<usize> = data
            .chunks(BIO_MAX_BLOCKS * BLOCK_SIZE)
            .flat_map(|bio| bio.chunks(most).map(<[u8]>::len))
            .collect();
        let whole = Completion::new();
        let split = Arc::new(Split {
            whole: whole.clone(),
            pieces: SpinLock::new(Pieces {
                results: lengths.iter().map(|_| None).collect(),
                left: lengths.len(),
            }),
        });
        let mut at = 0;
        for (index, &len) in lengths.iter().enumerate() {
            // What a read fills needs no copy of the zeroes it starts as.
            let piece = match operation {
                Operation::Read => alloc::vec![0; len],
                _ => data[at..at + len].to_vec(),
            };
            self.submitted[queue].fetch_add(1, Ordering::Relaxed);
            let done = Completion::with(Some((split.clone(), index)));
            self.device.submit(
                queue,
                Request {
                    operation,
                    block: block + (at / BLOCK_SIZE) as u64,
                    data: piece,
                },
                done,
            );
            at += len;
        }
        whole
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

    /// A disk that takes at most `most` blocks a request, notes what it is
    /// given, and holds the requests until the test ends them.
    struct Limited {
        disk: Arc<MemoryDisk>,
        most: usize,
        held: SpinLock<Vec<Option<(Request, Completion)>>>,
    }

    impl Limited {
        fn new(blocks: u64, most: usize) -> Arc<Limited> {
            Arc::new(Limited {
                disk: MemoryDisk::new(blocks),
                most,
                held: SpinLock::new(Vec::new()),
            })
        }

        /// What it was given: operation, first block and blocks.
        fn seen(&self) -> Vec<(Operation, u64, usize)> {
            let held = self.held.lock();
            held.iter()
                .flatten()
                .map(|(r, _)| (r.operation, r.block, r.data.len() / BLOCK_SIZE))
                .collect()
        }

        /// End held requests in the order of `order` (indexes among those
        /// given so far), the one at `fail` with `EIO`.
        fn finish(&self, order: &[usize], fail: Option<usize>) {
            for &index in order {
                let (request, done) = self.held.lock()[index].take().unwrap();
                if Some(index) == fail {
                    done.complete(Err(Errno::EIO));
                } else {
                    self.disk.submit(0, request, done);
                }
            }
        }
    }

    impl Device for Limited {
        fn blocks(&self) -> u64 {
            self.disk.blocks()
        }

        fn max_blocks(&self) -> usize {
            self.most
        }

        fn submit(&self, _queue: usize, request: Request, done: Completion) {
            assert!(request.data.len() <= self.most.saturating_mul(BLOCK_SIZE));
            self.held.lock().push(Some((request, done)));
        }
    }

    fn pattern(blocks: usize) -> Vec<u8> {
        (0..blocks * BLOCK_SIZE)
            .map(|i| (i / BLOCK_SIZE * 7 + i % 251) as u8)
            .collect()
    }

    #[test]
    fn requests_longer_than_the_device_takes_are_split() {
        let device = Limited::new(16, 3);
        let disk = Disk::new(device.clone());
        let write = disk
            .submit(Request {
                operation: Operation::Write,
                block: 4,
                data: pattern(8),
            })
            .unwrap();
        assert_eq!(
            device.seen(),
            [
                (Operation::Write, 4, 3),
                (Operation::Write, 7, 3),
                (Operation::Write, 10, 2)
            ]
        );
        assert!(!write.is_done());
        device.finish(&[0, 1, 2], None);
        write.wait().unwrap();
        assert_eq!(
            device.disk.image()[4 * BLOCK_SIZE..12 * BLOCK_SIZE],
            pattern(8)
        );

        // The pieces of a read may end in any order; the data comes back
        // in the order of the disk, once the last has ended.
        let read = disk
            .submit(Request {
                operation: Operation::Read,
                block: 4,
                data: alloc::vec![0; 8 * BLOCK_SIZE],
            })
            .unwrap();
        assert_eq!(device.seen().len(), 3);
        device.finish(&[5, 3], None);
        assert!(!read.is_done());
        device.finish(&[4], None);
        assert_eq!(read.wait().unwrap(), pattern(8));
        // What fits goes as it is; a flush has no blocks to split.
        assert_eq!(disk.submitted(0), 6);
        let small = disk
            .submit(Request {
                operation: Operation::Read,
                block: 0,
                data: alloc::vec![0; 3 * BLOCK_SIZE],
            })
            .unwrap();
        let flush = disk
            .submit(Request {
                operation: Operation::Flush,
                block: 0,
                data: Vec::new(),
            })
            .unwrap();
        assert_eq!(
            device.seen(),
            [(Operation::Read, 0, 3), (Operation::Flush, 0, 0)]
        );
        device.finish(&[6, 7], None);
        small.wait().unwrap();
        flush.wait().unwrap();
    }

    #[test]
    fn long_requests_are_cut_into_bios_first() {
        // Linux's split of a 600-page direct read with 254 segments: two
        // bios of 256 pages and one of 88, each cut to 254.
        let device = Limited::new(600, 254);
        let disk = Disk::new(device.clone());
        let read = disk
            .submit(Request {
                operation: Operation::Read,
                block: 0,
                data: alloc::vec![0; 600 * BLOCK_SIZE],
            })
            .unwrap();
        let blocks: Vec<usize> = device.seen().iter().map(|&(_, _, n)| n).collect();
        assert_eq!(blocks, [254, 2, 254, 2, 88]);
        device.finish(&[0, 1, 2, 3, 4], None);
        read.wait().unwrap();
        // Without a limit of its own, a device gets bios.
        let device = Limited::new(600, usize::MAX);
        let disk = Disk::new(device.clone());
        let read = disk
            .submit(Request {
                operation: Operation::Read,
                block: 0,
                data: alloc::vec![0; 300 * BLOCK_SIZE],
            })
            .unwrap();
        let blocks: Vec<usize> = device.seen().iter().map(|&(_, _, n)| n).collect();
        assert_eq!(blocks, [256, 44]);
        device.finish(&[0, 1], None);
        read.wait().unwrap();
    }

    #[test]
    fn a_piece_that_fails_fails_the_whole() {
        let device = Limited::new(16, 2);
        let disk = Disk::new(device.clone());
        let read = disk
            .submit(Request {
                operation: Operation::Read,
                block: 0,
                data: alloc::vec![0; 5 * BLOCK_SIZE],
            })
            .unwrap();
        device.finish(&[0, 1, 2], Some(1));
        assert_eq!(read.wait(), Err(Errno::EIO));
    }
}
