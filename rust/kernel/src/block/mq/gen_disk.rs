// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Disks, as Linux's `struct gendisk` behind
//! `kernel::block::mq::gen_disk`.

use core::fmt::Write;
use core::sync::atomic::{AtomicBool, Ordering};
use rust_alloc::string::String;
use rust_alloc::sync::Arc as StdArc;

use kestrel_blk::genhd::{self, DiskHandle};
use kestrel_blk::{BLOCK_SIZE, Completion, Operation};

use super::request::Shared;
use super::{Operations, ReqOp, Request, TagSet};
use crate::block::SECTOR_SHIFT;
use crate::error::code::{EAGAIN, EBUSY, EINVAL, ENOMEM, ENXIO};
use crate::error::{Error, Result};
use crate::fmt;
use crate::sync::Arc;
use crate::types::ForeignOwnable;

/// The page size, the largest logical block Linux allows.
const PAGE_SIZE: u32 = BLOCK_SIZE as u32;

/// Linux's defaults for limits a driver leaves at zero
/// (`blk_validate_limits`), and its cap on a request's size. A segment
/// holds at least a page, so its size never limits a request of pages.
const BLK_SAFE_MAX_SECTORS: u32 = 255;
const BLK_MAX_SEGMENTS: u32 = 128;
const BLK_DEF_MAX_SECTORS_CAP: u32 = (4 << 20) >> SECTOR_SHIFT;

/// The most pages one request of a queue with these limits holds, as
/// Linux splits bios to them (`bio_split_rw`): no more sectors than
/// `max_sectors` (the hardware limit, at most 4 MiB, in whole logical
/// blocks), and one segment per page, as the pages of a request in
/// Kestrel (and of a direct or page cache I/O in Linux) seldom touch.
fn max_pages(max_hw_sectors: u32, max_segments: u32, logical_block_size: u32) -> usize {
    let logical = logical_block_size >> SECTOR_SHIFT;
    let hw = match max_hw_sectors {
        0 => BLK_SAFE_MAX_SECTORS,
        sectors => sectors,
    };
    let sectors = hw.min(BLK_DEF_MAX_SECTORS_CAP) / logical * logical;
    let segments = match max_segments {
        0 => BLK_MAX_SEGMENTS,
        segments => segments,
    };
    let pages = (u64::from(sectors) << SECTOR_SHIFT) / u64::from(PAGE_SIZE);
    (pages as usize).min(segments as usize).max(1)
}

/// Builds a [`GenDisk`].
pub struct GenDiskBuilder {
    rotational: bool,
    logical_block_size: u32,
    physical_block_size: u32,
    capacity_sectors: u64,
    read_only: bool,
    write_cache: bool,
    max_hw_sectors: u32,
    max_segments: u32,
    max_segment_size: u32,
    max_hw_discard_sectors: u32,
    discard_granularity: u32,
    max_write_zeroes_sectors: u32,
}

impl Default for GenDiskBuilder {
    fn default() -> GenDiskBuilder {
        GenDiskBuilder {
            rotational: false,
            logical_block_size: PAGE_SIZE,
            physical_block_size: PAGE_SIZE,
            capacity_sectors: 0,
            read_only: false,
            write_cache: false,
            max_hw_sectors: 0,
            max_segments: 0,
            max_segment_size: 0,
            max_hw_discard_sectors: 0,
            discard_granularity: 0,
            max_write_zeroes_sectors: 0,
        }
    }
}

impl GenDiskBuilder {
    /// A disk of no size with page-sized blocks.
    pub fn new() -> GenDiskBuilder {
        GenDiskBuilder::default()
    }

    /// Whether the disk spins.
    pub fn rotational(mut self, rotational: bool) -> GenDiskBuilder {
        self.rotational = rotational;
        self
    }

    /// `EINVAL` unless `size` is a power of two from 512 to the page size.
    pub fn validate_block_size(size: u32) -> Result {
        if !(512..=PAGE_SIZE).contains(&size) || !size.is_power_of_two() {
            Err(EINVAL)
        } else {
            Ok(())
        }
    }

    /// The smallest unit the disk can address.
    pub fn logical_block_size(mut self, block_size: u32) -> Result<GenDiskBuilder> {
        Self::validate_block_size(block_size)?;
        self.logical_block_size = block_size;
        Ok(self)
    }

    /// The smallest unit the disk writes without reading first.
    pub fn physical_block_size(mut self, block_size: u32) -> Result<GenDiskBuilder> {
        Self::validate_block_size(block_size)?;
        self.physical_block_size = block_size;
        Ok(self)
    }

    /// The disk's size in 512-byte sectors. Kestrel's block layer moves
    /// whole pages, so a last part smaller than a page is not used.
    pub fn capacity_sectors(mut self, capacity: u64) -> GenDiskBuilder {
        self.capacity_sectors = capacity;
        self
    }

    /// Whether the disk refuses writes (Kestrel's, for Linux's
    /// `set_disk_ro`): the block layer fails them before the driver sees
    /// them.
    pub fn read_only(mut self, read_only: bool) -> GenDiskBuilder {
        self.read_only = read_only;
        self
    }

    /// Whether the disk has a volatile write cache (Kestrel's, for
    /// Linux's `BLK_FEAT_WRITE_CACHE`). Only then do flushes reach the
    /// driver; without one a write is durable when it completes, so a
    /// flush has nothing to do.
    pub fn write_cache(mut self, write_cache: bool) -> GenDiskBuilder {
        self.write_cache = write_cache;
        self
    }

    /// The most sectors the hardware takes in one request (Kestrel's, for
    /// Linux's `queue_limits.max_hw_sectors`; 0 is Linux's default of 255).
    pub fn max_hw_sectors(mut self, sectors: u32) -> GenDiskBuilder {
        self.max_hw_sectors = sectors;
        self
    }

    /// The most data segments in one request (Kestrel's, for Linux's
    /// `queue_limits.max_segments`; 0 is Linux's default of 128).
    pub fn max_segments(mut self, segments: u32) -> GenDiskBuilder {
        self.max_segments = segments;
        self
    }

    /// The largest data segment (Kestrel's, for Linux's
    /// `queue_limits.max_segment_size`; 0 is Linux's default of 64 KiB). As
    /// in Linux it must hold at least a page.
    pub fn max_segment_size(mut self, size: u32) -> GenDiskBuilder {
        self.max_segment_size = size;
        self
    }

    /// The most sectors the hardware discards in one request (Kestrel's,
    /// for Linux's `queue_limits.max_hw_discard_sectors`; 0, the default,
    /// for no discards).
    pub fn max_hw_discard_sectors(mut self, sectors: u32) -> GenDiskBuilder {
        self.max_hw_discard_sectors = sectors;
        self
    }

    /// The unit it discards in, in bytes (Kestrel's, for Linux's
    /// `queue_limits.discard_granularity`); at least the physical block,
    /// as Linux makes it.
    pub fn discard_granularity(mut self, bytes: u32) -> GenDiskBuilder {
        self.discard_granularity = bytes;
        self
    }

    /// The most sectors it zeroes in one write-zeroes request (Kestrel's,
    /// for Linux's `queue_limits.max_write_zeroes_sectors`; 0, the
    /// default, for none).
    pub fn max_write_zeroes_sectors(mut self, sectors: u32) -> GenDiskBuilder {
        self.max_write_zeroes_sectors = sectors;
        self
    }

    /// Make the disk and list it as `name` (`add_disk`), with the
    /// partitions its table describes. `EEXIST` if the name is taken.
    pub fn build<T: Operations + 'static>(
        self,
        name: fmt::Arguments<'_>,
        tagset: Arc<TagSet<T>>,
        queue_data: T::QueueData,
    ) -> Result<GenDisk<T>> {
        // Linux's `blk_validate_limits`: a request and a segment hold at
        // least a page.
        let page_sectors = PAGE_SIZE >> SECTOR_SHIFT;
        if (self.max_hw_sectors != 0 && self.max_hw_sectors < page_sectors)
            || (self.max_segment_size != 0 && self.max_segment_size < PAGE_SIZE)
        {
            return Err(EINVAL);
        }
        let mut text = String::new();
        text.write_fmt(name).map_err(|_| EINVAL)?;
        if text.is_empty() || text.contains('/') {
            return Err(EINVAL);
        }
        let queue = StdArc::new(Queue {
            tagset,
            queue_data,
            blocks: (self.capacity_sectors << SECTOR_SHIFT) / BLOCK_SIZE as u64,
            logical_block_size: self.logical_block_size,
            read_only: self.read_only,
            write_cache: self.write_cache,
            max_pages: max_pages(
                self.max_hw_sectors,
                self.max_segments,
                self.logical_block_size,
            ),
            max_discard_sectors: self.max_hw_discard_sectors,
            // `blk_validate_limits`.
            discard_granularity: self
                .discard_granularity
                .max(self.physical_block_size)
                .max(self.logical_block_size),
            max_write_zeroes_sectors: self.max_write_zeroes_sectors,
            gone: AtomicBool::new(false),
        });
        let (handle, warnings) =
            genhd::add_disk(&text, queue.clone()).map_err(crate::scsi::from_errno)?;
        for warning in warnings {
            crate::pr_warn!("{}: {}\n", text, warning);
        }
        let _ = self.rotational;
        Ok(GenDisk {
            queue,
            handle: Some(handle),
        })
    }
}

/// A disk of driver `T`, listed until it is dropped (`del_gendisk`).
pub struct GenDisk<T: Operations + 'static> {
    queue: StdArc<Queue<T>>,
    handle: Option<DiskHandle>,
}

impl<T: Operations + 'static> GenDisk<T> {
    /// The name it is listed under.
    pub fn name(&self) -> &str {
        self.handle.as_ref().map_or("", DiskHandle::name)
    }
}

impl<T: Operations + 'static> Drop for GenDisk<T> {
    fn drop(&mut self) {
        // New requests fail from here on; those in flight end as the
        // driver ends them.
        self.queue.gone.store(true, Ordering::Release);
        drop(self.handle.take());
    }
}

/// A disk's request queue: what the block layer submits to.
struct Queue<T: Operations + 'static> {
    tagset: Arc<TagSet<T>>,
    queue_data: T::QueueData,
    blocks: u64,
    logical_block_size: u32,
    read_only: bool,
    write_cache: bool,
    /// The most pages a request holds ([`max_pages`]).
    max_pages: usize,
    max_discard_sectors: u32,
    discard_granularity: u32,
    max_write_zeroes_sectors: u32,
    gone: AtomicBool,
}

/// Whether `queue_rq` refused a request for now rather than for good.
fn retryable(error: Error) -> bool {
    error == ENOMEM || error == EBUSY || error == EAGAIN
}

impl<T: Operations + 'static> kestrel_blk::Device for Queue<T> {
    fn blocks(&self) -> u64 {
        self.blocks
    }

    fn queues(&self) -> usize {
        self.tagset.hw_queues()
    }

    fn logical_block_size(&self) -> usize {
        self.logical_block_size as usize
    }

    fn max_blocks(&self) -> usize {
        self.max_pages
    }

    fn read_only(&self) -> bool {
        self.read_only
    }

    fn max_discard_sectors(&self) -> u32 {
        self.max_discard_sectors
    }

    fn discard_granularity(&self) -> u32 {
        self.discard_granularity
    }

    fn max_write_zeroes_sectors(&self) -> u32 {
        self.max_write_zeroes_sectors
    }

    fn submit(&self, queue: usize, request: kestrel_blk::Request, done: Completion) {
        if self.gone.load(Ordering::Acquire) {
            done.complete(Err(kestrel_vfs::Errno::ENXIO));
            return;
        }
        let sector = request.block * (BLOCK_SIZE as u64 >> SECTOR_SHIFT);
        let bytes = request.data.len() as u32;
        let what = match request.operation {
            Operation::Read => (ReqOp::Read, sector, bytes, false),
            Operation::Write => (ReqOp::Write, sector, bytes, false),
            Operation::Flush if !self.write_cache => {
                done.complete(Ok(request.data));
                return;
            }
            Operation::Flush => (ReqOp::Flush, sector, bytes, false),
            Operation::Discard { sector, sectors } => {
                (ReqOp::Discard, sector, sectors << SECTOR_SHIFT, false)
            }
            Operation::WriteZeroes {
                sector,
                sectors,
                unmap,
            } => (ReqOp::WriteZeroes, sector, sectors << SECTOR_SHIFT, !unmap),
        };
        let hw_queue = queue % self.tagset.hw_queues();
        let tags = self.tagset.tags(hw_queue).clone();
        let tag = tags.get();
        let shared = Shared::new(what, request.data, hw_queue as u32, tags, tag, done);
        loop {
            let rq = Request::<T>::new(shared.clone());
            match T::queue_rq(T::QueueData::borrow(&self.queue_data), rq, true) {
                Ok(()) => {
                    shared.dispatched();
                    return;
                }
                Err(error) if retryable(error) && shared.requeue() => {
                    // blk-mq would run the queue again after a while.
                    crate::time::delay::msleep(1);
                    if self.gone.load(Ordering::Acquire) {
                        shared.finish(Err(ENXIO));
                        return;
                    }
                }
                Err(error) => {
                    shared.finish(Err(error));
                    return;
                }
            }
        }
    }
}
