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
//! - [`shell`]: the part of a disk that outlives its driver.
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
mod data;
pub mod genhd;
pub mod partitions;
#[cfg(target_os = "none")]
pub mod ramdisk;
pub mod shell;
mod span;

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use kestrel_core::sync::SpinLock;
use kestrel_vfs::{Errno, Result};

pub use data::{Data, Memory};
pub use span::Span;

/// The size of a block, the unit of every request. The same as a page, so
/// that the page cache holds whole blocks.
pub const BLOCK_SIZE: usize = 4096;

/// The most blocks a request is made of before it is split to the
/// device's limit: Linux builds a bio of at most `BIO_MAX_VECS` pages and
/// splits each bio on its own, so a long request is cut here first.
pub const BIO_MAX_BLOCKS: usize = 256;

/// Linux's sector, the unit of discard and write-zeroes ranges whatever
/// the device's own block.
pub const SECTOR_SIZE: u64 = 512;

/// The most bytes one bio covers (`BIO_MAX_SIZE`).
const BIO_MAX_SIZE: u64 = u32::MAX as u64;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Operation {
    /// Fill the buffer from the device.
    Read,
    /// Store the buffer on the device.
    Write,
    /// Make every completed write durable.
    Flush,
    /// Let the device forget `sectors` sectors from `sector` on: what they
    /// read afterwards is up to it (`REQ_OP_DISCARD`). The request's
    /// block and buffer are not used.
    Discard { sector: u64, sectors: u32 },
    /// Make `sectors` sectors from `sector` on read as zeros, without
    /// sending them; with `unmap` the device may let go of their space
    /// as well (`REQ_OP_WRITE_ZEROES`, `REQ_NOUNMAP` when not).
    WriteZeroes {
        sector: u64,
        sectors: u32,
        unmap: bool,
    },
}

impl Operation {
    /// The sectors a discard or write-zeroes request covers.
    pub fn range(&self) -> Option<(u64, u32)> {
        match *self {
            Operation::Discard { sector, sectors }
            | Operation::WriteZeroes {
                sector, sectors, ..
            } => Some((sector, sectors)),
            _ => None,
        }
    }
}

/// How [`Disk::issue_zeroout`] may zero (Linux's `BLKDEV_ZERO_*`).
#[derive(Clone, Copy, Default, Debug)]
pub struct ZeroFlags {
    /// Keep the space allocated (`BLKDEV_ZERO_NOUNMAP`).
    pub nounmap: bool,
    /// Only with the device's write-zeroes, never by writing zeros
    /// (`BLKDEV_ZERO_NOFALLBACK`).
    pub nofallback: bool,
}

/// One request: `data.len() / BLOCK_SIZE` blocks from `block` on.
#[derive(Debug)]
pub struct Request {
    pub operation: Operation,
    pub block: u64,
    pub data: Vec<u8>,
}

/// A read or write whose data the device moves to or from where the
/// submitter has it, a program's pages (Linux's direct I/O).
#[derive(Clone, Debug)]
pub struct Transfer {
    /// Whether it writes the device.
    pub write: bool,
    pub block: u64,
    /// The bytes, whole blocks.
    pub span: Span,
}

struct Done {
    result: SpinLock<Option<Result<Data>>>,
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
    results: Vec<Option<Result<Data>>>,
    left: usize,
}

impl Split {
    fn piece_done(&self, index: usize, result: Result<Data>) {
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
        // The whole fails with the first piece that failed. The pieces'
        // data is put together as it is, not copied.
        let mut data = Data::default();
        for result in results.into_iter().flatten() {
            match result {
                Ok(piece) => data.append(piece),
                Err(error) => {
                    self.whole.complete_data(Err(error));
                    return;
                }
            }
        }
        self.whole.complete_data(Ok(data));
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
        self.complete_data(result.map(Data::from));
    }

    /// [`complete`](Completion::complete) with data that may be in a
    /// driver's memory: a read the device made into a DMA buffer, handed
    /// on without a copy.
    pub fn complete_data(&self, result: Result<Data>) {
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

    /// Wait for the request to finish: its data in one buffer.
    pub fn wait(self) -> Result<Vec<u8>> {
        self.wait_data().map(Data::into_vec)
    }

    /// Wait for the request to finish: its data as the driver handed it
    /// back, for a reader that copies it to where it goes.
    pub fn wait_data(self) -> Result<Data> {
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

    /// The most blocks one transfer in place may move
    /// ([`submit_in_place`](Device::submit_in_place)); 0 if the driver
    /// takes none.
    fn max_blocks_in_place(&self) -> usize {
        0
    }

    /// The most sectors one discard may cover (`max_discard_sectors`); 0
    /// if the device does not discard, and is never asked to.
    fn max_discard_sectors(&self) -> u32 {
        0
    }

    /// The unit the device discards in, in bytes (`discard_granularity`).
    fn discard_granularity(&self) -> u32 {
        self.logical_block_size() as u32
    }

    /// The most sectors one write-zeroes may cover
    /// (`max_write_zeroes_sectors`); 0 if the device has none, and is
    /// never asked.
    fn max_write_zeroes_sectors(&self) -> u32 {
        0
    }

    /// Where the device starts on the disk underneath, in sectors: a
    /// partition's start (`bd_start_sect`), which discards align to.
    fn start_sector(&self) -> u64 {
        0
    }

    /// Start `request` on queue `queue` (below [`queues`](Device::queues))
    /// and complete `done` when it has finished, perhaps before returning.
    /// The block layer has checked the request against the device's size.
    fn submit(&self, queue: usize, request: Request, done: Completion);

    /// Start `transfer`, of at most
    /// [`max_blocks_in_place`](Device::max_blocks_in_place) blocks, as
    /// [`submit`](Device::submit) does a request. It completes with no data
    /// when the device has moved it all; what a read hands back instead was
    /// not put in place, and the block layer copies it there. Nothing of
    /// the driver's reaches the memory once it has completed.
    fn submit_in_place(&self, queue: usize, transfer: Transfer, done: Completion) {
        let _ = (queue, transfer);
        done.complete(Err(Errno::EOPNOTSUPP));
    }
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
        if let Some((sector, sectors)) = request.operation.range() {
            return self.submit_range(request.operation, sector, sectors);
        }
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

    /// Start a discard or write-zeroes request of `sectors` sectors from
    /// `sector` on, as one: inside the disk, where the device takes
    /// writes, and only of a kind the device has.
    fn submit_range(&self, operation: Operation, sector: u64, sectors: u32) -> Result<Completion> {
        let most = match operation {
            Operation::Discard { .. } => self.device.max_discard_sectors(),
            _ => self.device.max_write_zeroes_sectors(),
        };
        if most == 0 {
            return Err(Errno::EOPNOTSUPP);
        }
        let end = sector.checked_add(u64::from(sectors)).ok_or(Errno::EIO)?;
        if sectors == 0 || sectors > most || end > self.sectors() {
            return Err(Errno::EIO);
        }
        let per_block = BLOCK_SIZE as u64 / SECTOR_SIZE;
        let first = sector / per_block;
        if !self.device.writable(first, end.div_ceil(per_block) - first) {
            return Err(Errno::EROFS);
        }
        let queue = this_cpu() % self.submitted.len();
        self.submitted[queue].fetch_add(1, Ordering::Relaxed);
        let done = Completion::new();
        self.device.submit(
            queue,
            Request {
                operation,
                block: 0,
                data: Vec::new(),
            },
            done.clone(),
        );
        Ok(done)
    }

    /// Its size in sectors.
    pub fn sectors(&self) -> u64 {
        self.blocks * (BLOCK_SIZE as u64 / SECTOR_SIZE)
    }

    /// The device's logical block size.
    pub fn logical_block_size(&self) -> usize {
        self.device.logical_block_size()
    }

    /// The most sectors one discard covers; 0 if the device does not
    /// discard (`bdev_max_discard_sectors`).
    pub fn max_discard_sectors(&self) -> u32 {
        self.device.max_discard_sectors()
    }

    /// The most sectors one write-zeroes covers
    /// (`bdev_write_zeroes_sectors`).
    pub fn max_write_zeroes_sectors(&self) -> u32 {
        self.device.max_write_zeroes_sectors()
    }

    /// Discard `sectors` sectors from `sector` on (Linux's
    /// `blkdev_issue_discard`), in the pieces Linux sends: bios that
    /// end on the discard granularity (`bio_discard_limit`), each split
    /// to what the device takes (`bio_split_discard`). A device that
    /// turns out not to discard is no error, as in Linux.
    pub fn issue_discard(&self, sector: u64, sectors: u64) -> Result<()> {
        let granularity = (u64::from(self.device.discard_granularity()) / SECTOR_SIZE).max(1);
        let start = self.device.start_sector();
        // `bio_allowed_max_sectors`, less what is not whole granules.
        let logical = self.device.logical_block_size().max(1) as u64;
        let allowed = BIO_MAX_SIZE / logical * logical / SECTOR_SIZE;
        let mut most = u64::from(self.device.max_discard_sectors()).min(allowed);
        most -= most % granularity;
        let mut pending = Vec::new();
        let (mut sector, mut left) = (sector, sectors);
        while left > 0 {
            let absolute = start + sector;
            let aligned = absolute.div_ceil(granularity) * granularity;
            let limit = if aligned != absolute {
                aligned - absolute
            } else {
                BIO_MAX_SIZE / (granularity * SECTOR_SIZE) * granularity
            };
            let bio = left.min(limit);
            let (mut at, mut rest) = (sector, bio);
            while rest > 0 {
                let mut piece = rest;
                if most != 0 && piece > most {
                    piece = most;
                    // Where the next piece would start misaligned, stop
                    // this one at the granule before.
                    let over = (start + at + piece) % granularity;
                    if piece > over {
                        piece -= over;
                    }
                }
                let operation = Operation::Discard {
                    sector: at,
                    sectors: piece as u32,
                };
                pending.push(self.submit_range(operation, at, piece as u32));
                at += piece;
                rest -= piece;
            }
            sector += bio;
            left -= bio;
        }
        wait_all(pending, Some(Errno::EOPNOTSUPP))
    }

    /// Make `sectors` sectors from `sector` on read as zeros (Linux's
    /// `blkdev_issue_zeroout`): with the device's write-zeroes if it has
    /// them, otherwise by writing zeros unless `flags` forbids it
    /// (`EOPNOTSUPP` then).
    pub fn issue_zeroout(&self, sector: u64, sectors: u64, flags: ZeroFlags) -> Result<()> {
        let logical = self.device.logical_block_size().max(1) as u64 / SECTOR_SIZE;
        if (sector | sectors) & (logical.max(1) - 1) != 0 {
            return Err(Errno::EINVAL);
        }
        if self.read_only() {
            return Err(Errno::EPERM);
        }
        // `bio_write_zeroes_limit`: whole logical blocks.
        let limit = u64::from(self.device.max_write_zeroes_sectors())
            .min((BIO_MAX_SIZE / SECTOR_SIZE) & !(logical.max(1) - 1));
        if limit != 0 {
            let mut pending = Vec::new();
            let (mut at, mut left) = (sector, sectors);
            while left > 0 {
                let piece = left.min(limit);
                let operation = Operation::WriteZeroes {
                    sector: at,
                    sectors: piece as u32,
                    unmap: !flags.nounmap,
                };
                pending.push(self.submit_range(operation, at, piece as u32));
                at += piece;
                left -= piece;
            }
            match wait_all(pending, None) {
                // A device that turns out not to have them is written
                // zeros after all, as in Linux.
                Err(Errno::EOPNOTSUPP) => {}
                other => return other,
            }
        }
        if flags.nofallback {
            return Err(Errno::EOPNOTSUPP);
        }
        self.write_zeros(sector * SECTOR_SIZE, sectors * SECTOR_SIZE)
    }

    /// Write zeros over `len` bytes from `start` on: whole blocks as they
    /// are, the blocks only partly covered read first.
    fn write_zeros(&self, start: u64, len: u64) -> Result<()> {
        let block = BLOCK_SIZE as u64;
        let end = start.checked_add(len).ok_or(Errno::EINVAL)?;
        if end > self.blocks * block {
            return Err(Errno::EIO);
        }
        let mut at = start;
        while at < end {
            let first = at / block;
            let offset = (at - first * block) as usize;
            if offset == 0 && end - at >= block {
                // Whole blocks, a bio's worth at a time.
                let count = ((end - at) / block).min(BIO_MAX_BLOCKS as u64);
                self.write(first, alloc::vec![0; count as usize * BLOCK_SIZE])?;
                at += count * block;
            } else {
                let len = (end - at).min(block - offset as u64) as usize;
                let mut data = self.read(first, 1)?;
                data[offset..offset + len].fill(0);
                self.write(first, data)?;
                at += len as u64;
            }
        }
        Ok(())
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
        // The pieces are cut off the buffer from its end, so that each
        // byte is copied at most once and the first piece, the largest,
        // not at all; they are submitted front first.
        let mut rest = data;
        let mut pieces = Vec::with_capacity(lengths.len());
        for &len in lengths.iter().rev() {
            let piece = rest.split_off(rest.len() - len);
            pieces.push(piece);
        }
        let mut at = 0;
        for (index, piece) in pieces.into_iter().rev().enumerate() {
            let len = piece.len();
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
        self.read_data(block, count).map(Data::into_vec)
    }

    /// Read `count` blocks from `block` on, as the driver hands them back:
    /// for a reader that copies them to where they go, so that what the
    /// device put in a DMA buffer is copied once.
    pub fn read_data(&self, block: u64, count: usize) -> Result<Data> {
        let data = alloc::vec![0; count * BLOCK_SIZE];
        let data = self
            .submit(Request {
                operation: Operation::Read,
                block,
                data,
            })?
            .wait_data()?;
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
        .wait_data()
        .map(|_| ())
    }

    /// The most blocks the device takes in one transfer in place; 0 if
    /// there is no [`transfer`](Disk::transfer).
    pub fn max_blocks_in_place(&self) -> usize {
        self.device.max_blocks_in_place()
    }

    /// Read into, or write from, `span` in place, whole blocks from `block`
    /// on, in as many pieces as the device needs, and wait for all of
    /// them: when this returns, the device is done with the memory. A read
    /// that failed may have changed it.
    pub fn transfer(&self, write: bool, block: u64, span: &Span) -> Result<()> {
        let most = self.device.max_blocks_in_place().saturating_mul(BLOCK_SIZE);
        if most == 0 {
            return Err(Errno::EOPNOTSUPP);
        }
        let count = (span.len() / BLOCK_SIZE) as u64;
        if count == 0 || !span.len().is_multiple_of(BLOCK_SIZE) || !(write || span.is_written()) {
            return Err(Errno::EINVAL);
        }
        if block.checked_add(count).is_none_or(|end| end > self.blocks) {
            return Err(Errno::EIO);
        }
        if write && !self.device.writable(block, count) {
            return Err(Errno::EROFS);
        }
        let queue = this_cpu() % self.submitted.len();
        let mut pending = Vec::with_capacity(span.len().div_ceil(most));
        for at in (0..span.len()).step_by(most) {
            let piece = span.slice(at, most.min(span.len() - at))?;
            let transfer = Transfer {
                write,
                block: block + (at / BLOCK_SIZE) as u64,
                span: piece.clone(),
            };
            self.submitted[queue].fetch_add(1, Ordering::Relaxed);
            let done = Completion::new();
            self.device.submit_in_place(queue, transfer, done.clone());
            pending.push((done, piece));
        }
        // Every piece, also after one failed: the device may still be
        // moving the others.
        let mut result = Ok(());
        for (done, piece) in pending {
            let outcome = done.wait_data().and_then(|data| {
                if write || data.is_empty() {
                    return Ok(());
                }
                piece.fill(&data)
            });
            result = result.and(outcome);
        }
        result
    }

    /// Make every completed write durable.
    pub fn flush(&self) -> Result<()> {
        self.submit(Request {
            operation: Operation::Flush,
            block: 0,
            data: Vec::new(),
        })?
        .wait_data()
        .map(|_| ())
    }
}

/// Wait for every request in `pending`, in order: the first error, with
/// `ignored` counting as none.
fn wait_all(pending: Vec<Result<Completion>>, ignored: Option<Errno>) -> Result<()> {
    let mut result = Ok(());
    for submitted in pending {
        let outcome = submitted.and_then(|done| done.wait_data().map(|_| ()));
        if let Err(error) = outcome
            && Some(error) != ignored
            && result.is_ok()
        {
            result = Err(error);
        }
    }
    result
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
        /// Its discard limit, discard granularity and write-zeroes
        /// limit; none by default.
        pub limits: SpinLock<(u32, u32, u32)>,
        /// The discard and write-zeroes requests it got.
        pub ranges: SpinLock<Vec<Operation>>,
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
                limits: SpinLock::new((0, 0, 0)),
                ranges: SpinLock::new(Vec::new()),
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

        fn max_discard_sectors(&self) -> u32 {
            self.limits.lock().0
        }

        fn discard_granularity(&self) -> u32 {
            match self.limits.lock().1 {
                0 => self.sector as u32,
                granularity => granularity,
            }
        }

        fn max_write_zeroes_sectors(&self) -> u32 {
            self.limits.lock().2
        }

        fn submit(&self, _queue: usize, mut request: Request, done: Completion) {
            let start = request.block as usize * BLOCK_SIZE;
            if let Some((sector, sectors)) = request.operation.range() {
                // Both read as zeros afterwards here.
                self.ranges.lock().push(request.operation);
                let from = sector as usize * SECTOR_SIZE as usize;
                let len = sectors as usize * SECTOR_SIZE as usize;
                self.blocks.lock()[from..from + len].fill(0);
                done.complete(Ok(Vec::new()));
                return;
            }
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
                Operation::Flush | Operation::Discard { .. } | Operation::WriteZeroes { .. } => {}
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

    /// A disk of 64 blocks in 512-byte sectors, each byte `0xaa`.
    fn sectored(limits: (u32, u32, u32)) -> Arc<MemoryDisk> {
        let device = MemoryDisk::from_image(alloc::vec![0xaa; 64 * BLOCK_SIZE]);
        let mut device = Arc::into_inner(device).unwrap();
        device.sector = 512;
        *device.limits.lock() = limits;
        Arc::new(device)
    }

    /// The sectors of `image` that are zero, as ranges.
    fn zeroed(image: &[u8]) -> Vec<(u64, u64)> {
        let mut ranges: Vec<(u64, u64)> = Vec::new();
        for (index, sector) in image.chunks(512).enumerate() {
            if sector.iter().all(|&byte| byte == 0) {
                match ranges.last_mut() {
                    Some((start, len)) if *start + *len == index as u64 => *len += 1,
                    _ => ranges.push((index as u64, 1)),
                }
            }
        }
        ranges
    }

    fn discard(sector: u64, sectors: u32) -> Operation {
        Operation::Discard { sector, sectors }
    }

    #[test]
    fn discards_go_in_linux_s_pieces() {
        // At most 100 sectors, in granules of 8.
        let device = sectored((100, 4096, 0));
        let disk = Disk::new(device.clone());
        disk.issue_discard(3, 300).unwrap();
        // The first bio ends on a granule; the next is split at 96, the
        // most in whole granules.
        assert_eq!(
            *device.ranges.lock(),
            [
                discard(3, 5),
                discard(8, 96),
                discard(104, 96),
                discard(200, 96),
                discard(296, 7)
            ]
        );
        assert_eq!(zeroed(&device.image()), [(3, 300)]);
        // Past the end, or on a device that does not discard: refused,
        // and no error for the latter, as in Linux.
        assert_eq!(disk.issue_discard(500, 20), Err(Errno::EIO));
        let plain = sectored((0, 0, 0));
        Disk::new(plain.clone()).issue_discard(0, 8).unwrap();
        assert!(plain.ranges.lock().is_empty());
        assert!(zeroed(&plain.image()).is_empty());
    }

    #[test]
    fn discards_align_to_where_a_partition_starts() {
        let device = sectored((100, 4096, 0));
        let partition = crate::partitions::Partition {
            number: 1,
            start: 16,
            len: 256,
            type_guid: [0; 16],
            uuid: [0; 16],
            attributes: 0,
            name: String::new(),
        };
        let part = crate::partitions::PartitionDevice::new(device.clone(), partition).unwrap();
        assert_eq!(part.start_sector(), 16);
        Disk::new(Arc::new(part)).issue_discard(5, 20).unwrap();
        // Partition sector 5 is disk sector 21: to 24 first.
        assert_eq!(*device.ranges.lock(), [discard(21, 3), discard(24, 17)]);
    }

    #[test]
    fn zeroing_uses_write_zeroes_or_writes_zeros() {
        let device = sectored((0, 0, 50));
        let disk = Disk::new(device.clone());
        disk.issue_zeroout(
            16,
            120,
            ZeroFlags {
                nounmap: true,
                nofallback: false,
            },
        )
        .unwrap();
        let zeroes = |sector, sectors| Operation::WriteZeroes {
            sector,
            sectors,
            unmap: false,
        };
        assert_eq!(
            *device.ranges.lock(),
            [zeroes(16, 50), zeroes(66, 50), zeroes(116, 20)]
        );
        assert_eq!(device.writes.load(Ordering::Relaxed), 0);
        assert_eq!(zeroed(&device.image()), [(16, 120)]);

        // Without write-zeroes: zeros are written, the blocks only partly
        // covered read first.
        let device = sectored((0, 0, 0));
        let disk = Disk::new(device.clone());
        disk.issue_zeroout(3, 30, ZeroFlags::default()).unwrap();
        assert!(device.ranges.lock().is_empty());
        assert_eq!(zeroed(&device.image()), [(3, 30)]);
        assert_eq!(
            disk.issue_zeroout(
                40,
                8,
                ZeroFlags {
                    nounmap: false,
                    nofallback: true
                }
            ),
            Err(Errno::EOPNOTSUPP)
        );
        // Whole logical blocks only.
        let mut big = Arc::into_inner(sectored((0, 0, 50))).unwrap();
        big.sector = 4096;
        let disk = Disk::new(Arc::new(big));
        assert_eq!(
            disk.issue_zeroout(4, 8, ZeroFlags::default()),
            Err(Errno::EINVAL)
        );
    }
}
