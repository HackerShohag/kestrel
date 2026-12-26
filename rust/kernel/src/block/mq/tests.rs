// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of `kernel::block::mq`: a driver over a byte array, used
//! through the block layer, and drivers that misbehave in the ways the
//! block layer has to survive.

use core::sync::atomic::{AtomicU32, Ordering};
use rust_alloc::vec;
use rust_alloc::vec::Vec;

use kestrel_blk::{BLOCK_SIZE, Disk, genhd};

use super::gen_disk::{GenDisk, GenDiskBuilder};
use super::*;
use crate::error::code::{EBUSY, EINVAL, EIO};
use crate::prelude::*;
use crate::sync::aref::ARef;
use crate::sync::{Arc, SpinLock};

/// How the test driver treats a request.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Move the data and end it in `queue_rq`.
    AtOnce,
    /// Move the data and keep it, for the test to complete.
    Later,
    /// Refuse it with `EBUSY` this many times first, then as `AtOnce`.
    Busy(u32),
    /// Drop it without ending it.
    Forget,
    /// Keep a second reference and try to end it.
    Clone,
    /// End it, then fail `queue_rq` anyway.
    EndAndFail,
}

struct Ram {
    image: SpinLock<Vec<u8>>,
    mode: SpinLock<Mode>,
    held: SpinLock<Vec<ARef<Request<RamDisk>>>>,
    refused: AtomicU32,
    seen: SpinLock<Vec<(ReqOp, u64, u32, u32)>>,
    /// Whether each discard or write-zeroes request may unmap.
    unmaps: SpinLock<Vec<bool>>,
}

struct RamDisk;

impl RamDisk {
    fn transfer(ram: &Ram, rq: &Request<RamDisk>) {
        let start = rq.sector() as usize * 512;
        let mut image = ram.image.lock();
        match rq.op() {
            ReqOp::Read => {
                rq.fill_data(|data| data.copy_from_slice(&image[start..start + data.len()]))
            }
            ReqOp::Write => rq
                .with_data(|data| image[start..start + data.len()].copy_from_slice(data))
                .expect("a write has data"),
            ReqOp::Flush => {}
            ReqOp::Discard | ReqOp::WriteZeroes => {
                ram.unmaps.lock().push(!rq.nounmap());
                image[start..start + rq.bytes() as usize].fill(0);
            }
        }
    }
}

#[vtable]
impl Operations for RamDisk {
    type QueueData = Arc<Ram>;

    fn queue_rq(
        ram: crate::sync::ArcBorrow<'_, Ram>,
        rq: ARef<Request<Self>>,
        _is_last: bool,
    ) -> Result {
        ram.seen
            .lock()
            .push((rq.op(), rq.sector(), rq.sectors(), rq.tag()));
        let mode = *ram.mode.lock();
        match mode {
            Mode::Busy(left) if left > 0 => {
                *ram.mode.lock() = Mode::Busy(left - 1);
                ram.refused.fetch_add(1, Ordering::Relaxed);
                return Err(EBUSY);
            }
            Mode::Forget => return Ok(()),
            _ => {}
        }
        Self::transfer(&ram, &rq);
        match mode {
            Mode::Later => ram.held.lock().push(rq),
            Mode::Clone => {
                let other = rq.clone();
                let rq = Request::end_ok(rq).expect_err("a second reference is held");
                drop(other);
                assert!(Request::end_ok(rq).is_ok(), "the last reference ends it");
            }
            Mode::EndAndFail => {
                assert!(Request::end_ok(rq).is_ok());
                return Err(EIO);
            }
            _ => assert!(Request::end_ok(rq).is_ok()),
        }
        Ok(())
    }

    fn commit_rqs(_ram: crate::sync::ArcBorrow<'_, Ram>) {}

    fn complete(rq: ARef<Request<Self>>) {
        assert!(Request::end_ok(rq).is_ok());
    }
}

/// A disk of `blocks` pages called `name`, its driver's state, and its
/// tag set.
fn disk(
    name: &str,
    blocks: usize,
    mode: Mode,
) -> (GenDisk<RamDisk>, Arc<Ram>, Arc<TagSet<RamDisk>>) {
    disk_with(name, blocks, mode, |builder| builder)
}

/// [`disk`], its builder given to `limits` first.
fn disk_with(
    name: &str,
    blocks: usize,
    mode: Mode,
    limits: impl FnOnce(GenDiskBuilder) -> GenDiskBuilder,
) -> (GenDisk<RamDisk>, Arc<Ram>, Arc<TagSet<RamDisk>>) {
    let tagset = Arc::pin_init(TagSet::new(2, 4, 1), GFP_KERNEL).unwrap();
    let ram = Arc::new(
        Ram {
            image: SpinLock::__new(vec![0; blocks * BLOCK_SIZE]),
            // The partition scan reads at once.
            mode: SpinLock::__new(Mode::AtOnce),
            held: SpinLock::__new(Vec::new()),
            refused: AtomicU32::new(0),
            seen: SpinLock::__new(Vec::new()),
            unmaps: SpinLock::__new(Vec::new()),
        },
        GFP_KERNEL,
    )
    .unwrap();
    let builder = GenDiskBuilder::new()
        .capacity_sectors((blocks * BLOCK_SIZE / 512) as u64)
        .logical_block_size(512)
        .unwrap()
        .physical_block_size(512)
        .unwrap()
        .write_cache(true);
    let gendisk = limits(builder)
        .build(fmt!("{}", name), tagset.clone(), ram.clone())
        .unwrap();
    *ram.mode.lock() = mode;
    ram.seen.lock().clear();
    (gendisk, ram, tagset)
}

fn block_disk(name: &str) -> Disk {
    Disk::new(genhd::find(name).expect("listed").device)
}

fn free_tags(tagset: &TagSet<RamDisk>) -> usize {
    (0..tagset.hw_queues())
        .map(|queue| tagset.tags(queue).available())
        .sum()
}

#[test]
fn a_disk_is_listed_read_and_written_and_unlisted() {
    let (gendisk, ram, tagset) = disk("rmq0", 16, Mode::AtOnce);
    assert_eq!(gendisk.name(), "rmq0");
    let disk = block_disk("rmq0");
    assert_eq!(disk.blocks(), 16);
    assert_eq!(disk.queues(), 2, "one queue per hardware queue");
    disk.write(3, vec![0x5a; 2 * BLOCK_SIZE]).unwrap();
    assert_eq!(
        &ram.image.lock()[3 * BLOCK_SIZE..5 * BLOCK_SIZE],
        &[0x5a; 2 * BLOCK_SIZE][..]
    );
    ram.image.lock()[7 * BLOCK_SIZE] = 9;
    assert_eq!(disk.read(7, 1).unwrap()[0], 9);
    disk.flush().unwrap();
    let seen = ram.seen.lock().clone();
    assert_eq!(
        seen.iter()
            .map(|&(op, sector, sectors, _)| (op, sector, sectors))
            .collect::<Vec<_>>(),
        [
            (ReqOp::Write, 24, 16),
            (ReqOp::Read, 56, 8),
            (ReqOp::Flush, 0, 0)
        ],
        "positions and sizes in 512-byte sectors"
    );
    assert_eq!(free_tags(&tagset), 8, "every tag came back");

    drop(gendisk);
    assert!(genhd::find("rmq0").is_none(), "unlisted when dropped");
    assert_eq!(
        disk.read(0, 1),
        Err(kestrel_vfs::Errno::ENXIO),
        "a removed disk takes no more requests"
    );
}

#[test]
fn requests_in_flight_have_their_own_tags_and_end_later() {
    let (_gendisk, ram, tagset) = disk("rmq1", 8, Mode::Later);
    let disk = block_disk("rmq1");
    let first = disk
        .submit(kestrel_blk::Request {
            operation: kestrel_blk::Operation::Write,
            block: 1,
            data: vec![1; BLOCK_SIZE],
        })
        .unwrap();
    let second = disk
        .submit(kestrel_blk::Request {
            operation: kestrel_blk::Operation::Read,
            block: 1,
            data: vec![0; BLOCK_SIZE],
        })
        .unwrap();
    assert!(!first.is_done() && !second.is_done(), "the driver has them");
    let tags: Vec<u32> = ram.seen.lock().iter().map(|seen| seen.3).collect();
    assert_ne!(tags[0], tags[1], "two requests in flight, two tags");
    assert_eq!(free_tags(&tagset), 6);

    let held: Vec<_> = core::mem::take(&mut *ram.held.lock());
    for rq in held {
        Request::complete(rq);
    }
    assert_eq!(
        first.wait().unwrap(),
        vec![1; BLOCK_SIZE],
        "a write hands its buffer back"
    );
    assert_eq!(
        second.wait().unwrap(),
        vec![1; BLOCK_SIZE],
        "the read saw the write"
    );
    assert_eq!(free_tags(&tagset), 8);
}

#[test]
fn a_busy_driver_gets_the_request_again() {
    let (_gendisk, ram, tagset) = disk("rmq2", 4, Mode::Busy(3));
    let disk = block_disk("rmq2");
    disk.write(0, vec![7; BLOCK_SIZE]).unwrap();
    assert_eq!(ram.refused.load(Ordering::Relaxed), 3);
    assert_eq!(ram.image.lock()[0], 7, "written on the fourth try");
    let tags: Vec<u32> = ram.seen.lock().iter().map(|seen| seen.3).collect();
    assert!(
        tags.iter().all(|&tag| tag == tags[0]),
        "a retry keeps its tag"
    );
    assert_eq!(free_tags(&tagset), 8);
}

#[test]
fn a_request_the_driver_forgets_fails() {
    let (_gendisk, _ram, tagset) = disk("rmq3", 4, Mode::Forget);
    let disk = block_disk("rmq3");
    assert_eq!(disk.read(0, 1), Err(kestrel_vfs::Errno::EIO));
    assert_eq!(free_tags(&tagset), 8, "its tag came back");
}

#[test]
fn only_the_last_reference_ends_a_request() {
    let (_gendisk, ram, tagset) = disk("rmq4", 4, Mode::Clone);
    let disk = block_disk("rmq4");
    disk.write(1, vec![3; BLOCK_SIZE]).unwrap();
    assert_eq!(ram.image.lock()[BLOCK_SIZE], 3);
    assert_eq!(free_tags(&tagset), 8);
}

#[test]
fn a_request_ends_once() {
    let (_gendisk, _ram, tagset) = disk("rmq5", 4, Mode::EndAndFail);
    let disk = block_disk("rmq5");
    assert_eq!(
        disk.write(0, vec![1; BLOCK_SIZE]),
        Ok(()),
        "the end the driver made counts, not the error after it"
    );
    assert_eq!(free_tags(&tagset), 8, "its tag came back once");
}

#[test]
fn builders_and_tag_sets_check_what_they_are_given() {
    assert_eq!(GenDiskBuilder::validate_block_size(256), Err(EINVAL));
    assert_eq!(GenDiskBuilder::validate_block_size(1536), Err(EINVAL));
    assert_eq!(GenDiskBuilder::validate_block_size(8192), Err(EINVAL));
    assert_eq!(GenDiskBuilder::validate_block_size(4096), Ok(()));
    assert!(Arc::pin_init(TagSet::<RamDisk>::new(0, 4, 1), GFP_KERNEL).is_err());
    assert!(Arc::pin_init(TagSet::<RamDisk>::new(1, 0, 1), GFP_KERNEL).is_err());
    assert!(Arc::pin_init(TagSet::<RamDisk>::new(1, 4, 2), GFP_KERNEL).is_err());

    let (_gendisk, ram, tagset) = disk("rmq6", 4, Mode::AtOnce);
    let taken =
        GenDiskBuilder::new()
            .capacity_sectors(8)
            .build(fmt!("rmq6"), tagset.clone(), ram.clone());
    assert!(taken.is_err(), "a name is listed once");
    let slash = GenDiskBuilder::new()
        .capacity_sectors(8)
        .build(fmt!("a/b"), tagset, ram);
    assert_eq!(slash.err(), Some(EINVAL));
}

#[test]
fn flushes_reach_only_disks_with_a_write_cache_and_read_only_disks_take_no_writes() {
    let (_gendisk, ram, tagset) = disk("rmq7", 4, Mode::AtOnce);
    let plain = GenDiskBuilder::new()
        .capacity_sectors(32)
        .read_only(true)
        .build(fmt!("rmq8"), tagset, ram.clone())
        .unwrap();
    let disk = block_disk("rmq8");
    assert!(disk.read_only());
    assert_eq!(
        disk.write(0, vec![1; BLOCK_SIZE]),
        Err(kestrel_vfs::Errno::EROFS)
    );
    ram.seen.lock().clear();
    disk.flush().unwrap();
    disk.read(0, 1).unwrap();
    assert_eq!(
        ram.seen
            .lock()
            .iter()
            .map(|seen| seen.0)
            .collect::<Vec<_>>(),
        [ReqOp::Read],
        "no write cache, so the flush did not reach the driver"
    );
    drop(plain);
}

#[test]
fn requests_are_split_to_the_queue_limits() {
    // Without limits of its own a disk gets Linux's defaults: 255
    // sectors, so 31 pages, a request.
    let (_gendisk, ram, _tagset) = disk("rmq9", 64, Mode::AtOnce);
    let disk = block_disk("rmq9");
    ram.image.lock()[40 * BLOCK_SIZE - 1] = 3;
    let data = disk.read(0, 40).unwrap();
    assert_eq!(
        data[40 * BLOCK_SIZE - 1],
        3,
        "the pieces come back in order"
    );
    let sizes = |ram: &Ram| {
        let seen: Vec<_> = ram
            .seen
            .lock()
            .drain(..)
            .map(|(op, sector, sectors, _)| (op, sector, sectors))
            .collect();
        seen
    };
    assert_eq!(sizes(&ram), [(ReqOp::Read, 0, 248), (ReqOp::Read, 248, 72)]);

    // virtio-blk's: no sector limit, 254 segments of a page each.
    let tagset = Arc::pin_init(TagSet::<RamDisk>::new(1, 4, 1), GFP_KERNEL).unwrap();
    let limited = GenDiskBuilder::new()
        .capacity_sectors(600 * 8)
        .logical_block_size(512)
        .unwrap()
        .max_hw_sectors(u32::MAX)
        .max_segments(254)
        .max_segment_size(u32::MAX)
        .build(fmt!("rmq10"), tagset, ram.clone())
        .unwrap();
    ram.seen.lock().clear();
    *ram.image.lock() = vec![0; 600 * BLOCK_SIZE];
    block_disk("rmq10").read(0, 300).unwrap();
    assert_eq!(
        sizes(&ram),
        [
            (ReqOp::Read, 0, 254 * 8),
            (ReqOp::Read, 254 * 8, 2 * 8),
            (ReqOp::Read, 256 * 8, 44 * 8)
        ],
        "a bio of 256 pages split at 254, then the rest"
    );
    drop(limited);

    // As in Linux, a request and a segment hold at least a page.
    let tagset = Arc::pin_init(TagSet::<RamDisk>::new(1, 4, 1), GFP_KERNEL).unwrap();
    let small = GenDiskBuilder::new()
        .capacity_sectors(64)
        .max_hw_sectors(4)
        .build(fmt!("rmq11"), tagset.clone(), ram.clone());
    assert_eq!(small.err(), Some(EINVAL));
    let small = GenDiskBuilder::new()
        .capacity_sectors(64)
        .max_segment_size(2048)
        .build(fmt!("rmq11"), tagset, ram);
    assert_eq!(small.err(), Some(EINVAL));
}

#[test]
fn discards_and_write_zeroes_reach_disks_that_take_them() {
    let (_gendisk, ram, _) = disk_with("rmq20", 64, Mode::AtOnce, |builder| {
        builder
            .max_hw_discard_sectors(64)
            .discard_granularity(512)
            .max_write_zeroes_sectors(32)
    });
    ram.image.lock().fill(0x77);
    let rmq20 = block_disk("rmq20");
    assert_eq!(
        (
            rmq20.max_discard_sectors(),
            rmq20.max_write_zeroes_sectors()
        ),
        (64, 32)
    );
    rmq20.issue_discard(5, 100).unwrap();
    let zero = |nounmap| kestrel_blk::ZeroFlags {
        nounmap,
        nofallback: false,
    };
    rmq20.issue_zeroout(200, 40, zero(true)).unwrap();
    rmq20.issue_zeroout(300, 8, zero(false)).unwrap();
    let seen: Vec<_> = ram
        .seen
        .lock()
        .iter()
        .map(|&(op, sector, sectors, _)| (op, sector, sectors))
        .collect();
    assert_eq!(
        seen,
        [
            (ReqOp::Discard, 5, 64),
            (ReqOp::Discard, 69, 36),
            (ReqOp::WriteZeroes, 200, 32),
            (ReqOp::WriteZeroes, 232, 8),
            (ReqOp::WriteZeroes, 300, 8)
        ]
    );
    assert_eq!(*ram.unmaps.lock(), [true, true, false, false, true]);
    let image = ram.image.lock();
    assert!(image[5 * 512..105 * 512].iter().all(|&byte| byte == 0));
    assert_eq!(image[105 * 512], 0x77);
    drop(image);

    // A disk that takes neither: discards are dropped, zeros written.
    let (_plain, ram, _) = disk("rmq21", 4, Mode::AtOnce);
    ram.image.lock().fill(0x77);
    let rmq21 = block_disk("rmq21");
    rmq21.issue_discard(0, 8).unwrap();
    rmq21.issue_zeroout(8, 8, zero(false)).unwrap();
    assert!(
        ram.seen
            .lock()
            .iter()
            .all(|seen| seen.0 == ReqOp::Write || seen.0 == ReqOp::Read)
    );
    assert!(
        ram.image.lock()[8 * 512..16 * 512]
            .iter()
            .all(|&byte| byte == 0)
    );
    assert_eq!(ram.image.lock()[0], 0x77, "nothing was discarded");
}
