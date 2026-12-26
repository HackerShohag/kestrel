// SPDX-License-Identifier: GPL-2.0-only

// Copyright 2007 Rusty Russell IBM Corporation

// Translated in part from Linux 7.3.5's drivers/block/virtio_blk.c
// (GPL-2.0-only), onto kestrel-rfl. Linux's file carries no copyright
// line; Rusty Russell wrote it at IBM in 2007, and many have worked on it
// since.

//! Virtio block driver.
//!
//! Each virtqueue is a hardware queue of the disk (`vda`, `vdb` and so
//! on). A request goes to the device as three or more buffers: the header
//! (type, priority, sector), the data, and the status byte the device
//! writes. Kestrel has no streaming DMA mappings, so every request gets a
//! buffer of the device's DMA memory that holds all three, and the data
//! is copied in (writes) or out (reads); its tag is the token the queue
//! gives back when the device is done.
//!
//! A discard or write-zeroes request sends a range (sector, count,
//! flags) where a write sends data; Kestrel's block layer never merges
//! them, so there is one range per request.
//!
//! Left out: secure erase, zoned devices, polled queues, the serial
//! number (`VIRTIO_BLK_T_GET_ID`), resizing on a configuration change,
//! the sysfs attributes and freezing.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use kernel::block::SECTOR_SHIFT;
use kernel::block::mq::gen_disk::{GenDisk, GenDiskBuilder};
use kernel::block::mq::{Operations, ReqOp, Request, TagSet};
use kernel::device::Core;
use kernel::dma::{self, Coherent, Mapped};
use kernel::error::code::{EBUSY, EINVAL, EIO, ENOMEM, ENOSPC, EOPNOTSUPP};
use kernel::ida::Ida;
use kernel::prelude::*;
use kernel::sync::aref::ARef;
use kernel::sync::{Arc, ArcBorrow, SpinLock};
use kernel::virtio::{self, Device, DeviceId, Driver, Sg, Virtqueue, VirtqueueInfo};

const VIRTIO_BLK_F_SIZE_MAX: u32 = 1;
const VIRTIO_BLK_F_SEG_MAX: u32 = 2;
const VIRTIO_BLK_F_GEOMETRY: u32 = 4;
const VIRTIO_BLK_F_RO: u32 = 5;
const VIRTIO_BLK_F_BLK_SIZE: u32 = 6;
const VIRTIO_BLK_F_FLUSH: u32 = 9;
const VIRTIO_BLK_F_TOPOLOGY: u32 = 10;
const VIRTIO_BLK_F_CONFIG_WCE: u32 = 11;
const VIRTIO_BLK_F_MQ: u32 = 12;
const VIRTIO_BLK_F_DISCARD: u32 = 13;
const VIRTIO_BLK_F_WRITE_ZEROES: u32 = 14;

/// Offsets in `struct virtio_blk_config`.
mod config {
    pub const CAPACITY: usize = 0;
    pub const SIZE_MAX: usize = 8;
    pub const SEG_MAX: usize = 12;
    pub const BLK_SIZE: usize = 20;
    pub const PHYSICAL_BLOCK_EXP: usize = 24;
    pub const ALIGNMENT_OFFSET: usize = 25;
    pub const MIN_IO_SIZE: usize = 26;
    pub const OPT_IO_SIZE: usize = 28;
    pub const WCE: usize = 32;
    pub const NUM_QUEUES: usize = 34;
    pub const MAX_DISCARD_SECTORS: usize = 36;
    pub const MAX_DISCARD_SEG: usize = 40;
    pub const DISCARD_SECTOR_ALIGNMENT: usize = 44;
    pub const MAX_WRITE_ZEROES_SECTORS: usize = 48;
}

const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const VIRTIO_BLK_T_FLUSH: u32 = 4;
const VIRTIO_BLK_T_DISCARD: u32 = 11;
const VIRTIO_BLK_T_WRITE_ZEROES: u32 = 13;

/// The device may let go of the space it zeroes.
const VIRTIO_BLK_WRITE_ZEROES_FLAG_UNMAP: u32 = 1 << 0;

/// The most ranges of a discard Linux sends (`MAX_DISCARD_SEGMENTS`).
const MAX_DISCARD_SEGMENTS: u32 = 256;

/// `struct virtio_blk_discard_write_zeroes`: sector, number of sectors,
/// flags.
const RANGE_LEN: usize = 16;

const VIRTIO_BLK_S_OK: u8 = 0;
const VIRTIO_BLK_S_UNSUPP: u8 = 2;

/// The maximum number of sg elements that fit into a virtqueue.
const VIRTIO_BLK_MAX_SG_ELEMS: u32 = 32768;

/// `struct virtio_blk_outhdr`: type, priority and sector, little-endian.
const OUT_HDR_LEN: usize = 16;

// A request's buffer holds its data first, then the out header, then the
// status byte: the data starts on a page, as the block layer's buffers
// do, so that copying it in or out moves whole pages. With the header in
// front, every copy ran 16 bytes off the page of its source or target
// (4K aliasing): a 1 MiB copy then ran at about 2.7 GB/s and made direct
// 1 MiB writes slower than Linux's. The device sees the same chain either
// way: header, data, status.
//
// The data of a direct I/O is not in the buffer: the device has it where the
// program keeps it.

/// Where the out header is in a request's buffer.
fn header_at(data_len: usize) -> usize {
    data_len
}

/// Where the status byte is in a request's buffer.
fn status_at(data_len: usize) -> usize {
    data_len + OUT_HDR_LEN
}

/// The queue names Linux makes with `snprintf("req.%u")`; Kestrel's
/// queue names are static, so there are this many queues at most.
const VQ_NAMES: [&CStr; 16] = [
    c"req.0", c"req.1", c"req.2", c"req.3", c"req.4", c"req.5", c"req.6", c"req.7", c"req.8",
    c"req.9", c"req.10", c"req.11", c"req.12", c"req.13", c"req.14", c"req.15",
];

/// Disk indices in use (Linux's `vd_index_ida`).
static VD_INDEX_IDA: Ida = Ida::new();

/// How many bytes of finished requests' buffers a disk keeps for the
/// next ones.
const POOL_BYTES: usize = 8 << 20;

/// Data shorter than this is copied even if the device could have it where
/// it is: having the IOMMU forget a mapping costs more. It is the short end
/// of a transfer that was split to the queue's limits.
const MIN_MAPPED: usize = 64 << 10;

/// DMA buffers of finished requests, still mapped for the device, kept
/// for the next requests of the same size: allocating, zeroing, mapping
/// and, after the request, unmapping and flushing the IOMMU for each one
/// costs more than the transfer of a small one. Kestrel's alone: Linux
/// maps the request's own pages instead, which Kestrel's devices reach
/// only if they are a program's ([`Request::map_data`]). A buffer the
/// device has had holds only this disk's data.
struct BufferPool {
    free: SpinLock<(Vec<Coherent<[u8]>>, usize)>,
}

impl BufferPool {
    /// A buffer of `size` bytes (a whole number of pages): one kept, or a
    /// new one.
    fn get(pool: &alloc::sync::Arc<BufferPool>, vdev: &Device, size: usize) -> Result<Buffer> {
        let kept = {
            let mut free = pool.free.lock();
            let (buffers, bytes) = &mut *free;
            // One that a reader still has a lease of is not free yet.
            let found = buffers
                .iter()
                .position(|buffer| buffer.size() == size && !buffer.is_leased());
            found.map(|at| {
                *bytes -= size;
                buffers.swap_remove(at)
            })
        };
        let buffer = match kept {
            Some(buffer) => buffer,
            None => vdev.dma().zeroed_slice::<u8>(size).map_err(|_| ENOMEM)?,
        };
        Ok(Buffer {
            buffer: Some(buffer),
            pool: alloc::sync::Arc::downgrade(pool),
        })
    }

    fn put(&self, buffer: Coherent<[u8]>) {
        let mut free = self.free.lock();
        let (buffers, bytes) = &mut *free;
        if *bytes + buffer.size() <= POOL_BYTES {
            *bytes += buffer.size();
            buffers.push(buffer);
        }
    }
}

/// A request's buffer, which goes back to its pool when the last holder
/// (the driver, or for a read the reader it was lent to) lets go.
struct Buffer {
    buffer: Option<Coherent<[u8]>>,
    pool: alloc::sync::Weak<BufferPool>,
}

impl core::ops::Deref for Buffer {
    type Target = Coherent<[u8]>;

    fn deref(&self) -> &Coherent<[u8]> {
        self.buffer.as_ref().expect("held until dropped")
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        if let (Some(buffer), Some(pool)) = (self.buffer.take(), self.pool.upgrade()) {
            pool.put(buffer);
        }
    }
}

impl kernel::block::Memory for Buffer {
    fn len(&self) -> usize {
        self.size()
    }

    fn read(&self, offset: usize, bytes: &mut [u8]) {
        kernel::block::Memory::read(&**self, offset, bytes);
    }

    fn lease(&self) -> Option<alloc::sync::Arc<dyn kernel::block::Memory>> {
        kernel::block::Memory::lease(&**self)
    }
}

/// A request the device has: its buffer, and the request to end.
struct VirtblkReq {
    rq: ARef<Request<VirtioBlk>>,
    /// The data (or a discard's range) unless the device has that where
    /// the request keeps it, then header and status.
    buffer: Buffer,
    /// How long the data part of the buffer is.
    data_len: usize,
}

/// What a virtqueue's callback shares with the queue's users (Linux's
/// `struct virtio_blk_vq` but for the queue, which the callback is given).
struct VirtioBlkVqState {
    /// Requests the device has, by tag. Its lock is Linux's `vq->lock`.
    inflight: SpinLock<BTreeMap<usize, VirtblkReq>>,
}

struct VirtioBlkVq {
    vq: Virtqueue,
    state: Arc<VirtioBlkVqState>,
}

/// The queue data of the disk (Linux's `struct virtio_blk`, but for the
/// disk, which the device's data holds).
struct VirtioBlkQueues {
    vdev: ARef<Device>,
    vqs: Vec<VirtioBlkVq>,
    /// Largest data segment (`max_segment_size`).
    max_segment_size: u32,
    /// Most data segments in a request (`max_segments`).
    max_segments: u32,
    pool: alloc::sync::Arc<BufferPool>,
}

/// The driver's data for a device.
struct VirtioBlkData {
    index: u32,
    disk: SpinLock<Option<GenDisk<VirtioBlk>>>,
}

impl Drop for VirtioBlkData {
    fn drop(&mut self) {
        VD_INDEX_IDA.free(self.index);
    }
}

/// The driver.
struct VirtioBlk;

fn virtblk_result(status: u8) -> Result {
    match status {
        VIRTIO_BLK_S_OK => Ok(()),
        VIRTIO_BLK_S_UNSUPP => Err(EOPNOTSUPP),
        _ => Err(EIO),
    }
}

/// How long the data part of `req`'s buffer is: its data, or the ranges
/// of a discard or write-zeroes request.
fn virtblk_data_len(req: &Request<VirtioBlk>) -> usize {
    match req.op() {
        ReqOp::Discard | ReqOp::WriteZeroes => RANGE_LEN * usize::from(req.nr_discard_segments()),
        _ => req.bytes() as usize,
    }
}

/// The range of a discard or write-zeroes request (Linux's
/// `virtblk_setup_discard_write_zeroes_erase`): one, from the request's
/// position, as the block layer sends no merged ones.
fn virtblk_setup_discard_write_zeroes(
    req: &Request<VirtioBlk>,
    buffer: &Coherent<[u8]>,
    unmap: bool,
) -> Result {
    let flags = if unmap {
        VIRTIO_BLK_WRITE_ZEROES_FLAG_UNMAP
    } else {
        0
    };
    let mut range = [0u8; RANGE_LEN];
    range[0..8].copy_from_slice(&req.sector().to_le_bytes());
    range[8..12].copy_from_slice(&req.sectors().to_le_bytes());
    range[12..16].copy_from_slice(&flags.to_le_bytes());
    buffer.write_bytes(0, &range)
}

/// Fill the out header, and the data or range the device reads (Linux's
/// `virtblk_setup_cmd`): whether the device reads the data part.
///
/// `data_len` is how long the data part of `buffer` is: 0 if the device has
/// the data where it is.
fn virtblk_setup_cmd(
    req: &Request<VirtioBlk>,
    buffer: &Coherent<[u8]>,
    data_len: usize,
) -> Result<bool> {
    let mut unmap = false;
    let (kind, sector, out) = match req.op() {
        ReqOp::Read => (VIRTIO_BLK_T_IN, req.sector(), false),
        ReqOp::Write => (VIRTIO_BLK_T_OUT, req.sector(), true),
        ReqOp::Flush => (VIRTIO_BLK_T_FLUSH, 0, false),
        ReqOp::Discard => (VIRTIO_BLK_T_DISCARD, 0, true),
        ReqOp::WriteZeroes => {
            unmap = !req.nounmap();
            (VIRTIO_BLK_T_WRITE_ZEROES, 0, true)
        }
    };
    let mut header = [0u8; OUT_HDR_LEN];
    header[0..4].copy_from_slice(&kind.to_le_bytes());
    // ioprio stays 0: Kestrel's requests have no priorities.
    header[8..16].copy_from_slice(&sector.to_le_bytes());
    buffer.write_bytes(header_at(data_len), &header)?;
    match req.op() {
        ReqOp::Discard | ReqOp::WriteZeroes => {
            virtblk_setup_discard_write_zeroes(req, buffer, unmap)?
        }
        ReqOp::Write if data_len == 0 => {}
        ReqOp::Write => req.with_data(|bytes| buffer.write_bytes(0, bytes))??,
        ReqOp::Read | ReqOp::Flush => {}
    }
    Ok(out)
}

/// The `bytes` bytes of a request's data as segments of at most
/// `max_segment_size`: in `buffer`, or where the request has them.
fn virtblk_map_data(
    queues: &VirtioBlkQueues,
    buffer: &Coherent<[u8]>,
    mapped: Option<Mapped>,
    bytes: usize,
) -> Result<Vec<Sg>> {
    let mut sgs = Vec::new();
    let mut at = 0;
    while at < bytes {
        let len = (bytes - at).min(queues.max_segment_size as usize);
        sgs.push(match &mapped {
            Some(data) => Sg::mapped(data, at, len)?,
            None => Sg::new(buffer, at, len)?,
        });
        at += len;
    }
    if sgs.len() > queues.max_segments as usize {
        // The block layer splits requests to the limits the disk was made
        // with, so this is a request it should not have sent.
        return Err(EIO);
    }
    Ok(sgs)
}

/// Put the request on `vq`: header out, data out or in, status in.
fn virtblk_add_req(
    vq: &Virtqueue,
    vbr: &VirtblkReq,
    data: Vec<Sg>,
    out: bool,
    tag: usize,
) -> Result {
    let out_hdr = Sg::new(&vbr.buffer, header_at(vbr.data_len), OUT_HDR_LEN)?;
    let in_hdr = Sg::new(&vbr.buffer, status_at(vbr.data_len), 1)?;
    let (mut outs, mut ins) = (alloc::vec![out_hdr], Vec::new());
    if out {
        outs.extend(data);
    } else {
        ins.extend(data);
    }
    ins.push(in_hdr);
    vq.add_sgs(&outs, &ins, tag)
}

/// The device is done with `vbr`: copy what it read and end the request
/// with its status.
fn virtblk_request_done(vbr: VirtblkReq) {
    let bytes = vbr.data_len;
    let mut status = [0xff];
    let mut result = vbr
        .buffer
        .read_bytes(status_at(bytes), &mut status)
        .and_then(|()| virtblk_result(status[0]));
    let VirtblkReq { rq, buffer, .. } = vbr;
    if result.is_ok() && rq.op() == ReqOp::Read && bytes > 0 {
        // The data stays where the device put it, and goes to the reader
        // with the buffer.
        result = rq.lend_data(alloc::sync::Arc::new(buffer), 0);
    } else {
        // The device has let go of the buffer.
        drop(buffer);
    }
    if Request::end(rq, result).is_err() {
        pr_err!("virtio_blk: a request is still referenced at its end\n");
    }
}

/// The callback of each queue (Linux's `virtblk_done`).
fn virtblk_done(state: &VirtioBlkVqState, vq: &Virtqueue) {
    let mut done = Vec::new();
    {
        let mut inflight = state.inflight.lock();
        loop {
            vq.disable_cb();
            while let Some((token, _len)) = vq.get_buf() {
                match inflight.remove(&token) {
                    Some(vbr) => done.push(vbr),
                    None => pr_err!("virtio_blk: the device used unknown token {}\n", token),
                }
            }
            if vq.enable_cb() {
                break;
            }
        }
    }
    // Ended outside the queue's lock: ending wakes the submitters.
    for vbr in done {
        virtblk_request_done(vbr);
    }
}

#[vtable]
impl Operations for VirtioBlk {
    type QueueData = Arc<VirtioBlkQueues>;

    fn queue_rq(
        queues: ArcBorrow<'_, VirtioBlkQueues>,
        rq: ARef<Request<Self>>,
        is_last: bool,
    ) -> Result {
        let qid = rq.hw_queue() as usize;
        let vq = queues.vqs.get(qid).ok_or(EIO)?;
        let bytes = virtblk_data_len(&rq);
        let mapped = if bytes >= MIN_MAPPED {
            rq.map_data(queues.vdev.dma())
        } else {
            None
        };
        let data_len = if mapped.is_some() { 0 } else { bytes };
        let size = (OUT_HDR_LEN + data_len + 1).next_multiple_of(4096);
        let buffer = BufferPool::get(&queues.pool, &queues.vdev, size)?;
        // A kept buffer has the last request's status: the device writes
        // this one's, and until it does the request has failed.
        buffer.write_bytes(status_at(data_len), &[0xff])?;
        let out = virtblk_setup_cmd(&rq, &buffer, data_len)?;
        let data = virtblk_map_data(&queues, &buffer, mapped, bytes)?;
        let tag = rq.tag() as usize;
        let vbr = VirtblkReq {
            rq,
            buffer,
            data_len,
        };

        let notify = {
            let mut inflight = vq.state.inflight.lock();
            if let Err(err) = virtblk_add_req(&vq.vq, &vbr, data, out, tag) {
                vq.vq.kick();
                // Full for now: the request comes again after others end.
                return Err(if err == ENOSPC { EBUSY } else { err });
            }
            inflight.insert(tag, vbr);
            is_last && vq.vq.kick_prepare()
        };
        if notify {
            vq.vq.notify();
        }
        Ok(())
    }

    fn commit_rqs(queues: ArcBorrow<'_, VirtioBlkQueues>) {
        for vq in &queues.vqs {
            let kick = {
                let _inflight = vq.state.inflight.lock();
                vq.vq.kick_prepare()
            };
            if kick {
                vq.vq.notify();
            }
        }
    }

    fn complete(rq: ARef<Request<Self>>) {
        // Linux's `virtblk_request_done` reads the status from the
        // request's private data; Kestrel's requests have none, so
        // `virtblk_done` ends each request itself and never hands one
        // back through `Request::complete`.
        let _ = Request::end(rq, Err(EIO));
    }
}

/// `virtio_cread_feature` for a 32-bit field.
fn cread32_feature(vdev: &Device<Core<'_>>, fbit: u32, offset: usize) -> Option<u32> {
    vdev.has_feature(fbit).then(|| vdev.cread32(offset))
}

/// Make the queues (Linux's `init_vq`).
fn init_vq(vdev: &Device<Core<'_>>) -> Result<Vec<VirtioBlkVq>> {
    let mut num_vqs = 1u32;
    if vdev.has_feature(VIRTIO_BLK_F_MQ) {
        num_vqs = u32::from(vdev.cread16(config::NUM_QUEUES));
        if num_vqs == 0 {
            dev_err!(vdev.as_ref(), "MQ advertised but zero queues reported\n");
            return Err(EINVAL);
        }
    }
    let num_vqs = num_vqs
        .min(kernel::cpu::nr_cpu_ids())
        .min(VQ_NAMES.len() as u32) as usize;
    dev_info!(vdev.as_ref(), "{}/0/0 default/read/poll queues\n", num_vqs);

    let states: Vec<Arc<VirtioBlkVqState>> = (0..num_vqs)
        .map(|_| {
            Arc::new(
                VirtioBlkVqState {
                    inflight: SpinLock::__new(BTreeMap::new()),
                },
                GFP_KERNEL,
            )
        })
        .collect::<core::result::Result<_, _>>()?;
    let infos: Vec<VirtqueueInfo> = states
        .iter()
        .enumerate()
        .map(|(i, state)| {
            let state = state.clone();
            let callback: virtio::Callback =
                alloc::sync::Arc::new(move |vq: &Virtqueue| virtblk_done(&state, vq));
            VirtqueueInfo {
                name: Some(VQ_NAMES[i]),
                callback: Some(callback),
            }
        })
        .collect();
    let vqs = vdev.find_vqs(&infos)?;
    vqs.into_iter()
        .zip(states)
        .map(|(vq, state)| {
            Ok(VirtioBlkVq {
                vq: vq.ok_or(EINVAL)?,
                state,
            })
        })
        .collect()
}

/// Legacy naming scheme used for virtio devices: `vda` to `vdz`, then
/// `vdaa` and so on.
fn virtblk_name_format(prefix: &str, mut index: u32) -> alloc::string::String {
    let base = u32::from(b'z' - b'a' + 1);
    let mut letters = Vec::new();
    loop {
        letters.push(b'a' + (index % base) as u8);
        if index < base {
            break;
        }
        index = index / base - 1;
    }
    letters.reverse();
    let mut name = alloc::string::String::from(prefix);
    name.extend(letters.into_iter().map(char::from));
    name
}

/// Whether the device has a write-back cache.
fn virtblk_get_cache_mode(vdev: &Device<Core<'_>>) -> bool {
    if vdev.has_feature(VIRTIO_BLK_F_CONFIG_WCE) {
        vdev.cread8(config::WCE) != 0
    } else {
        // If WCE is not configurable and flush is not available, assume
        // no writeback cache is in use.
        vdev.has_feature(VIRTIO_BLK_F_FLUSH)
    }
}

/// The disk's limits (Linux's `virtblk_read_limits`).
struct Limits {
    max_segments: u32,
    max_hw_sectors: u32,
    max_segment_size: u32,
    /// Of data the device has where the program keeps it: no longer than
    /// one mapping. Data that is copied shares its buffer with the header
    /// and the status, so there is less of it (`max_hw_sectors`).
    max_mapped_size: usize,
    logical_block_size: u32,
    physical_block_size: u32,
    max_hw_discard_sectors: u32,
    discard_granularity: u32,
    max_write_zeroes_sectors: u32,
}

fn virtblk_read_limits(vdev: &Device<Core<'_>>) -> Limits {
    // We need at least one SG element, whatever they say.
    let sg_elems = cread32_feature(vdev, VIRTIO_BLK_F_SEG_MAX, config::SEG_MAX)
        .filter(|&elems| elems != 0)
        .unwrap_or(1)
        .min(VIRTIO_BLK_MAX_SG_ELEMS - 2);
    // No real sector limit in Linux. Kestrel moves a request's data
    // through one buffer with its header and status, so the request is as
    // long as that buffer can be.
    let max_dma_size = vdev.max_dma_size();
    let max_hw_sectors =
        u32::try_from((max_dma_size - OUT_HDR_LEN - 1) >> SECTOR_SHIFT).unwrap_or(u32::MAX);
    let max_size = u32::try_from(max_dma_size).unwrap_or(u32::MAX);
    // Host can optionally specify maximum segment size and number of
    // segments.
    let max_size = cread32_feature(vdev, VIRTIO_BLK_F_SIZE_MAX, config::SIZE_MAX)
        .map_or(max_size, |size| max_size.min(size));
    let logical_block_size = cread32_feature(vdev, VIRTIO_BLK_F_BLK_SIZE, config::BLK_SIZE)
        .unwrap_or(kernel::block::SECTOR_SIZE);
    let mut physical_block_size = logical_block_size;
    if vdev.has_feature(VIRTIO_BLK_F_TOPOLOGY) {
        let exp = vdev.cread8(config::PHYSICAL_BLOCK_EXP);
        if exp != 0 && exp < 16 {
            physical_block_size = logical_block_size << exp;
        }
        // Read as Linux reads them; Kestrel's block layer has no use for
        // the alignment and the I/O sizes yet.
        let _alignment_offset = vdev.cread8(config::ALIGNMENT_OFFSET);
        let _min_io_size = vdev.cread16(config::MIN_IO_SIZE);
        let _opt_io_size = vdev.cread32(config::OPT_IO_SIZE);
    }
    let (mut max_hw_discard_sectors, mut discard_granularity) = (0, 0);
    let mut max_discard_segs = 0;
    if vdev.has_feature(VIRTIO_BLK_F_DISCARD) {
        discard_granularity = vdev.cread32(config::DISCARD_SECTOR_ALIGNMENT);
        max_hw_discard_sectors = match vdev.cread32(config::MAX_DISCARD_SECTORS) {
            0 => u32::MAX,
            sectors => sectors,
        };
        max_discard_segs = vdev.cread32(config::MAX_DISCARD_SEG);
    }
    let mut max_write_zeroes_sectors = 0;
    if vdev.has_feature(VIRTIO_BLK_F_WRITE_ZEROES) {
        max_write_zeroes_sectors = match vdev.cread32(config::MAX_WRITE_ZEROES_SECTORS) {
            0 => u32::MAX,
            sectors => sectors,
        };
    }
    if vdev.has_feature(VIRTIO_BLK_F_DISCARD) {
        // Both are 0 only if the device says nothing: defaults then.
        if max_discard_segs == 0 {
            max_discard_segs = sg_elems;
        }
        // Kestrel sends one range a request, which any number allows.
        let _max_discard_segments = max_discard_segs.min(MAX_DISCARD_SEGMENTS);
        discard_granularity = match discard_granularity {
            0 => logical_block_size,
            sectors => sectors << SECTOR_SHIFT,
        };
    }
    Limits {
        max_segments: sg_elems,
        max_hw_sectors,
        max_segment_size: max_size,
        max_mapped_size: if dma::maps_in_place() {
            max_dma_size.min((max_size as usize).saturating_mul(sg_elems as usize))
        } else {
            0
        },
        logical_block_size,
        physical_block_size,
        max_hw_discard_sectors,
        discard_granularity,
        max_write_zeroes_sectors,
    }
}

kernel::virtio_device_table!(
    ID_TABLE,
    <VirtioBlk as Driver>::IdInfo,
    [(DeviceId::new(virtio::id::BLOCK), ())]
);

impl Driver for VirtioBlk {
    type IdInfo = ();
    type Data<'bound> = VirtioBlkData;
    const ID_TABLE: virtio::IdTable<()> = &ID_TABLE;
    const FEATURES: &'static [u32] = &[
        VIRTIO_BLK_F_SEG_MAX,
        VIRTIO_BLK_F_SIZE_MAX,
        VIRTIO_BLK_F_GEOMETRY,
        VIRTIO_BLK_F_RO,
        VIRTIO_BLK_F_BLK_SIZE,
        VIRTIO_BLK_F_FLUSH,
        VIRTIO_BLK_F_TOPOLOGY,
        VIRTIO_BLK_F_CONFIG_WCE,
        VIRTIO_BLK_F_MQ,
        VIRTIO_BLK_F_DISCARD,
        VIRTIO_BLK_F_WRITE_ZEROES,
    ];

    fn probe<'bound>(
        vdev: &'bound Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<VirtioBlkData, Error> + 'bound {
        kernel::init::pin_init_from_fn(move || virtblk_probe(vdev))
    }

    fn unbind(_vdev: &Device<Core<'_>>, this: Pin<&VirtioBlkData>) {
        // del_gendisk: no new requests. The bus resets the device next,
        // and the queues and the requests still in them go with the data.
        drop(this.disk.lock().take());
    }
}

fn virtblk_probe(vdev: &Device<Core<'_>>) -> Result<VirtioBlkData> {
    let index = VD_INDEX_IDA.alloc()?;
    // Given back by the data's drop from here on.
    let data = VirtioBlkData {
        index,
        disk: SpinLock::__new(None),
    };

    let vqs = init_vq(vdev)?;
    // Default queue sizing is to fill the ring, but without indirect
    // descriptors a request takes two (or more) descriptors.
    let mut queue_depth = vqs[0].vq.num_free();
    if !vdev.has_feature(virtio::feature::RING_F_INDIRECT_DESC) {
        queue_depth /= 2;
    }
    let queue_depth = queue_depth.max(1);
    let tag_set = Arc::pin_init(TagSet::new(vqs.len() as u32, queue_depth, 1), GFP_KERNEL)?;
    let lim = virtblk_read_limits(vdev);
    let write_cache = virtblk_get_cache_mode(vdev);
    let capacity = vdev.cread64(config::CAPACITY);
    let name = virtblk_name_format("vd", index);
    let queues = Arc::new(
        VirtioBlkQueues {
            vdev: ARef::from(&**vdev),
            vqs,
            max_segment_size: lim.max_segment_size,
            max_segments: lim.max_segments,
            pool: alloc::sync::Arc::new(BufferPool {
                free: SpinLock::__new((Vec::new(), 0)),
            }),
        },
        GFP_KERNEL,
    )?;
    let nblocks = capacity.div_ceil(u64::from(lim.logical_block_size >> 9));
    dev_notice!(
        vdev.as_ref(),
        "[{}] {} {}-byte logical blocks ({} MiB)\n",
        name,
        nblocks,
        lim.logical_block_size,
        (capacity << 9) >> 20
    );

    // The queues are used from here on, by the partition scan.
    vdev.device_ready();
    let disk = GenDiskBuilder::new()
        .rotational(true)
        .logical_block_size(lim.logical_block_size)?
        .physical_block_size(lim.physical_block_size)?
        .capacity_sectors(capacity)
        .read_only(vdev.has_feature(VIRTIO_BLK_F_RO))
        .write_cache(write_cache)
        .max_segments(lim.max_segments)
        .max_hw_sectors(lim.max_hw_sectors)
        .max_segment_size(lim.max_segment_size)
        .max_mapped_size(lim.max_mapped_size)
        .max_hw_discard_sectors(lim.max_hw_discard_sectors)
        .discard_granularity(lim.discard_granularity)
        .max_write_zeroes_sectors(lim.max_write_zeroes_sectors)
        .build(fmt!("{}", name), tag_set, queues)?;
    *data.disk.lock() = Some(disk);
    Ok(data)
}

kernel::module_virtio_driver! {
    type: VirtioBlk,
    name: "virtio_blk",
    authors: ["Rusty Russell"],
    description: "Virtio block driver",
    license: "GPL",
}
