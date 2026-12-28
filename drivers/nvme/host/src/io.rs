// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2011-2014, Intel Corporation.

// Translated in part from Linux 7.3.5's drivers/nvme/host/pci.c and core.c
// (GPL-2.0-only), onto kestrel-rfl.

//! Requests of the disks: each becomes a command on the queue of the CPU
//! it comes from.
//!
//! A request's data is in one piece for the controller: in a buffer of the
//! driver's pool, or, if it is a program's own memory and long enough, there.
//! Up to two pages are given by their addresses, more as a scatter gather
//! list of one entry, or as a list of pages to a controller without those.

use core::sync::atomic::{AtomicBool, Ordering};

use alloc::sync::Arc as StdArc;
use alloc::vec::Vec;

use kernel::block::mq::{Operations, ReqOp, Request};
use kernel::device;
use kernel::dma::{BufferPool, DmaDevice, PoolBuffer};
use kernel::error::code::{EINVAL, EIO};
use kernel::isolation::{Slip, slip};
use kernel::prelude::*;
use kernel::sync::aref::ARef;
use kernel::sync::{Arc, ArcBorrow, SpinLock};

use crate::queue::Queue;
use crate::spec::{CTRL_PAGE_SIZE, Command, DSM_RANGE_LEN, Status, WZ_DEAC, nvm_op};

/// Data shorter than this is copied even if the controller could have it
/// where it is: having the IOMMU forget a mapping costs more.
const MIN_MAPPED: usize = 64 << 10;

/// How often a command that failed is tried again (`nvme_max_retries`).
const MAX_RETRIES: u8 = 5;

/// An address the driver has no memory at.
const WILD: u64 = 0x7000_0000;

/// The low bits of a command's identifier are its tag, the others count the
/// uses of the tag (`nvme_cid`): so a completion that comes twice, or too
/// late, does not end the next request with the tag.
const TAG_BITS: u32 = 12;

/// What the queues share.
pub struct Host {
    pub dev: ARef<device::Device>,
    pub dma: DmaDevice,
    pub pool: BufferPool,
    /// The controller takes scatter gather lists.
    pub sgls: bool,
}

/// A request the controller has (`struct nvme_iod`).
struct Iod {
    rq: ARef<Request<NvmeDisk>>,
    command: Command,
    /// The data, or a discard's range, unless the controller has the data
    /// where it is.
    buffer: Option<PoolBuffer>,
    /// The list of the data's pages, if it needs one.
    _list: Option<PoolBuffer>,
    retries: u8,
}

/// A tag of a queue.
#[derive(Default)]
struct Slot {
    uses: u16,
    iod: Option<Iod>,
}

/// A queue for the disks' requests.
pub struct IoQueue {
    queue: Queue,
    host: StdArc<Host>,
    slots: SpinLock<Vec<Slot>>,
    /// The controller takes commands (`NVMEQ_ENABLED`).
    enabled: AtomicBool,
}

impl IoQueue {
    /// The requests on `queue`.
    pub fn new(queue: Queue, host: StdArc<Host>) -> IoQueue {
        let slots = (1..queue.depth()).map(|_| Slot::default()).collect();
        IoQueue {
            queue,
            host,
            slots: SpinLock::__new(slots),
            enabled: AtomicBool::new(false),
        }
    }

    /// The queue.
    pub fn queue(&self) -> &Queue {
        &self.queue
    }

    /// Take requests from now on, or refuse them.
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::SeqCst);
    }

    /// Give the controller the command of `iod`, under `tag`.
    fn send(&self, tag: usize, mut iod: Iod) -> Result {
        if !self.enabled.load(Ordering::SeqCst) {
            return Err(EIO);
        }
        // Mistakes on purpose.
        let lost = match slip() {
            None => false,
            Some(Slip::Forget) => true,
            Some(Slip::WildAddress) => {
                iod.command.0[24..32].copy_from_slice(&WILD.to_le_bytes());
                false
            }
        };
        let command = {
            let mut slots = self.slots.lock();
            let slot = slots.get_mut(tag).ok_or(EINVAL)?;
            if lost {
                slot.iod = Some(iod);
                return Ok(());
            }
            slot.uses = slot.uses.wrapping_add(1);
            iod.command.set_id(slot.uses << TAG_BITS | tag as u16);
            let command = iod.command;
            // Before the controller knows: it may be done at once.
            slot.iod = Some(iod);
            command
        };
        self.queue.submit(&command).inspect_err(|_| {
            let iod = self.slots.lock()[tag].iod.take();
            drop(iod);
        })
    }

    /// The request that a completion with identifier `id` is for.
    fn take(&self, id: u16) -> Option<(usize, Iod)> {
        let tag = usize::from(id & ((1 << TAG_BITS) - 1));
        let mut slots = self.slots.lock();
        let slot = slots.get_mut(tag)?;
        if slot.uses << TAG_BITS != id & !((1 << TAG_BITS) - 1) {
            return None;
        }
        Some((tag, slot.iod.take()?))
    }

    /// End the requests that are done (`nvme_irq`): whether any were.
    pub fn poll(&self) -> bool {
        let mut done = Vec::new();
        let found = self.queue.poll(|completion| done.push(completion));
        // Outside the queue's lock: ending wakes the submitters.
        for completion in done {
            match self.take(completion.id) {
                Some((tag, iod)) => self.complete(tag, iod, completion.status),
                None => kernel::dev_warn!(
                    &*self.host.dev,
                    "invalid id {} completed on queue {}\n",
                    completion.id,
                    self.queue.qid()
                ),
            }
        }
        found.unwrap_or(false)
    }

    /// `nvme_complete_rq`: end the request, or try it again
    /// (`nvme_decide_disposition`).
    fn complete(&self, tag: usize, mut iod: Iod, status: Status) {
        if status.is_ok() {
            iod.end(Ok(()));
            return;
        }
        if status.may_retry() && iod.retries < MAX_RETRIES && self.enabled.load(Ordering::SeqCst) {
            iod.retries += 1;
            // If it does not get there, the request ends with an error as
            // the last reference to it goes.
            let _ = self.send(tag, iod);
            return;
        }
        // `nvme_log_error`.
        kernel::dev_err!(
            &*self.host.dev,
            "I/O command {:#04x} @ sector {}, {} sectors, failed with status {:#x}\n",
            iod.command.opcode(),
            iod.rq.sector(),
            iod.rq.sectors(),
            status.0
        );
        iod.end(Err(status.error()));
    }
}

impl Iod {
    /// `nvme_end_req`.
    fn end(self, mut result: Result) {
        let Iod { rq, buffer, .. } = self;
        if let (Ok(()), ReqOp::Read, Some(buffer)) = (result, rq.op(), buffer) {
            // The data stays where the controller put it, and goes to the
            // reader with the buffer.
            result = rq.lend_data(StdArc::new(buffer), 0);
        }
        if Request::end(rq, result).is_err() {
            kernel::pr_err!("nvme: a request is still referenced at its end\n");
        }
    }
}

/// What a disk's requests need to know of its namespace (`struct nvme_ns`).
pub struct Namespace {
    pub nsid: u32,
    /// The size of a block, as a power of two.
    pub block_shift: u32,
    /// Zeroing may deallocate (`NVME_NS_DEAC`).
    pub deallocate_zeroes: bool,
    /// The controller zeroes what it deallocates, and should be asked for
    /// that instead of zeroing (`NVME_QUIRK_DEALLOCATE_ZEROES`).
    pub zero_by_deallocating: bool,
    pub host: StdArc<Host>,
    /// The queues, by the block layer's number: queue 1 is the first.
    pub queues: Vec<StdArc<IoQueue>>,
}

impl Namespace {
    /// `nvme_sect_to_lba`.
    fn lba(&self, sector: u64) -> u64 {
        sector >> (self.block_shift - kernel::block::SECTOR_SHIFT)
    }

    /// `nvme_setup_discard`: one range, as the block layer sends no merged
    /// ones.
    fn setup_discard(&self, rq: &Request<NvmeDisk>) -> Result<(Command, PoolBuffer)> {
        // A page, as some controllers read as much whatever the number of
        // ranges is.
        let buffer = self.host.pool.get(&self.host.dma, CTRL_PAGE_SIZE)?;
        let mut range = [0; DSM_RANGE_LEN];
        let blocks = self.lba(u64::from(rq.sectors())) as u32;
        range[4..8].copy_from_slice(&blocks.to_le_bytes());
        range[8..16].copy_from_slice(&self.lba(rq.sector()).to_le_bytes());
        buffer.write_bytes(0, &range)?;
        let mut command = Command::deallocate(self.nsid);
        command.set_prps(buffer.dma_address(), 0);
        Ok((command, buffer))
    }

    /// The command of a read or write, and what holds its data.
    fn setup_rw(&self, rq: &Request<NvmeDisk>, opcode: u8) -> Result<Prepared> {
        let len = rq.bytes() as usize;
        let blocks = self.lba(u64::from(rq.sectors())) as u32;
        let mut command = Command::rw(opcode, self.nsid, self.lba(rq.sector()), blocks);
        let mapped = if len >= MIN_MAPPED {
            rq.map_data(&self.host.dma)
        } else {
            None
        };
        let (address, buffer) = match mapped {
            Some(mapped) => (mapped.dma_address(), None),
            None => {
                let size = len.next_multiple_of(CTRL_PAGE_SIZE);
                let buffer = self.host.pool.get(&self.host.dma, size)?;
                if opcode == nvm_op::WRITE {
                    rq.with_data(|bytes| buffer.write_bytes(0, bytes))??;
                }
                (buffer.dma_address(), Some(buffer))
            }
        };
        let list = self.map_data(&mut command, address, len)?;
        Ok((command, buffer, list))
    }

    /// Point `command` to its `len` bytes of data at `address`
    /// (`nvme_map_data`). The list it may need has to live as long as the
    /// command.
    fn map_data(
        &self,
        command: &mut Command,
        address: u64,
        len: usize,
    ) -> Result<Option<PoolBuffer>> {
        const PAGE: u64 = CTRL_PAGE_SIZE as u64;
        // `nvme_pci_setup_data_simple`.
        let first = CTRL_PAGE_SIZE - (address % PAGE) as usize;
        if len <= first {
            command.set_prps(address, 0);
            return Ok(None);
        }
        let second = address + first as u64;
        if len <= first + CTRL_PAGE_SIZE {
            command.set_prps(address, second);
            return Ok(None);
        }
        if self.host.sgls {
            command.set_sgl(address, len as u32);
            return Ok(None);
        }
        // `nvme_pci_setup_data_prp`. One page of the list is enough for
        // twice the largest buffer the device can have.
        let pages = (len - first).div_ceil(CTRL_PAGE_SIZE);
        if pages > CTRL_PAGE_SIZE / 8 {
            return Err(EIO);
        }
        let entries: Vec<u8> = (0..pages as u64)
            .flat_map(|page| (second + page * PAGE).to_le_bytes())
            .collect();
        let list = self.host.pool.get(&self.host.dma, CTRL_PAGE_SIZE)?;
        list.write_bytes(0, &entries)?;
        command.set_prps(address, list.dma_address());
        Ok(Some(list))
    }

    /// `nvme_setup_cmd`.
    fn setup(&self, rq: &Request<NvmeDisk>) -> Result<Prepared> {
        match rq.op() {
            ReqOp::Flush => Ok((Command::new(nvm_op::FLUSH, self.nsid), None, None)),
            ReqOp::Discard => {
                let (command, buffer) = self.setup_discard(rq)?;
                Ok((command, Some(buffer), None))
            }
            ReqOp::WriteZeroes if self.zero_by_deallocating => {
                let (command, buffer) = self.setup_discard(rq)?;
                Ok((command, Some(buffer), None))
            }
            ReqOp::WriteZeroes => {
                let control = if !rq.nounmap() && self.deallocate_zeroes {
                    WZ_DEAC
                } else {
                    0
                };
                let blocks = self.lba(u64::from(rq.sectors())) as u32;
                let lba = self.lba(rq.sector());
                Ok((
                    Command::write_zeroes(self.nsid, lba, blocks, control),
                    None,
                    None,
                ))
            }
            ReqOp::Read => self.setup_rw(rq, nvm_op::READ),
            ReqOp::Write => self.setup_rw(rq, nvm_op::WRITE),
        }
    }
}

/// A command, what holds its data, and the list of the data's pages.
type Prepared = (Command, Option<PoolBuffer>, Option<PoolBuffer>);

/// The disks' operations.
pub struct NvmeDisk;

#[vtable]
impl Operations for NvmeDisk {
    type QueueData = Arc<Namespace>;

    /// `nvme_queue_rq`.
    fn queue_rq(ns: ArcBorrow<'_, Namespace>, rq: ARef<Request<Self>>, _is_last: bool) -> Result {
        let queue = ns.queues.get(rq.hw_queue() as usize).ok_or(EIO)?;
        let (command, buffer, list) = ns.setup(&rq)?;
        let tag = rq.tag() as usize;
        // Kestrel's block layer sends requests one by one, so each rings the
        // doorbell.
        queue.send(
            tag,
            Iod {
                rq,
                command,
                buffer,
                _list: list,
                retries: 0,
            },
        )
    }

    fn commit_rqs(_ns: ArcBorrow<'_, Namespace>) {}

    fn complete(rq: ARef<Request<Self>>) {
        // `IoQueue::complete` ends each request itself.
        let _ = Request::end(rq, Err(EIO));
    }
}
