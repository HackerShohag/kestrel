// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Requests, as Linux's `struct request` behind `kernel::block::mq::Request`.

use core::marker::PhantomData;
use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use kestrel_blk::shell::Ticket;
use kestrel_blk::{Data, Memory, Span};
use kestrel_core::exchange::View;

use super::Operations;
use super::tag_set::Tags;
use crate::dma::{DmaDevice, Mapped, SpanMapping};
use crate::error::Result;
use crate::error::code::{EINVAL, EIO};
use crate::isolation::{is_isolated, outside};
use crate::sync::SpinLock;
use crate::sync::aref::{ARef, AlwaysRefCounted};

/// What a request asks for, as Linux's `enum req_op`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReqOp {
    /// `REQ_OP_READ`: fill the data from the device.
    Read,
    /// `REQ_OP_WRITE`: store the data on the device.
    Write,
    /// `REQ_OP_FLUSH`: make the writes completed so far durable.
    Flush,
    /// `REQ_OP_DISCARD`: the sectors' contents may go.
    Discard,
    /// `REQ_OP_WRITE_ZEROES`: the sectors read as zeros, no data sent.
    WriteZeroes,
}

/// Where a request is in its life.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stage {
    /// In `queue_rq`; `dropped` says whether its last reference went.
    Dispatching { dropped: bool },
    /// With the driver.
    Issued,
    /// Ended: its submitter has the result.
    Ended,
}

/// What the driver's references to a request share. The request itself, and
/// what it moves, is the kernel's ([`kestrel_blk::shell`]): this goes with
/// the driver if that fails.
pub(crate) struct Shared {
    op: ReqOp,
    sector: u64,
    bytes: u32,
    /// `REQ_NOUNMAP`, for a write-zeroes request.
    nounmap: bool,
    hw_queue: u32,
    tag: u32,
    tags: Arc<Tags>,
    /// What to write.
    write: Option<View<Vec<u8>>>,
    /// Where the data is instead, if it is to be moved in place.
    span: Option<View<Span>>,
    /// The device's way to `span`, once the driver asked for one.
    mapping: SpinLock<Option<SpanMapping>>,
    /// What was read, if the driver copies it.
    filled: SpinLock<Vec<u8>>,
    /// What was read, if the driver lends it, and where it starts.
    lent: SpinLock<Option<(Arc<dyn Memory>, usize)>>,
    ticket: Ticket,
    stage: SpinLock<Stage>,
}

impl Shared {
    #[allow(clippy::too_many_arguments)]
    /// A request of `bytes` bytes, moving `write` if it is a write, or
    /// what is or is to be in `span`.
    pub(crate) fn new(
        (op, sector, bytes, nounmap): (ReqOp, u64, u32, bool),
        (write, span): (Option<View<Vec<u8>>>, Option<View<Span>>),
        hw_queue: u32,
        tags: Arc<Tags>,
        tag: u32,
        ticket: Ticket,
    ) -> Arc<Shared> {
        Arc::new(Shared {
            op,
            sector,
            bytes,
            nounmap,
            hw_queue,
            tag,
            tags,
            write,
            span,
            mapping: SpinLock::__new(None),
            filled: SpinLock::__new(Vec::new()),
            lent: SpinLock::__new(None),
            ticket,
            stage: SpinLock::__new(Stage::Dispatching { dropped: false }),
        })
    }

    /// What a read of a driver in a domain hands back, in memory of the
    /// kernel's, whose code calls this.
    fn copied_data(&self, lent: Option<&(Arc<dyn Memory>, usize)>, filled: &[u8]) -> Option<Data> {
        let len = self.bytes as usize;
        match lent {
            Some((memory, offset)) => match memory.lease() {
                Some(lease) => Data::lent(lease, *offset, len).ok(),
                None => {
                    let mut bytes = rust_alloc::vec![0; len];
                    memory.read(*offset, &mut bytes);
                    Some(Data::from(bytes))
                }
            },
            None => (!filled.is_empty()).then(|| Data::from(filled.to_vec())),
        }
    }

    /// The same of a driver in the kernel proper: nothing is copied.
    fn own_data(&self, lent: Option<(Arc<dyn Memory>, usize)>, filled: Vec<u8>) -> Option<Data> {
        match lent {
            Some((memory, offset)) => Data::lent(memory, offset, self.bytes as usize).ok(),
            None => (!filled.is_empty()).then(|| Data::from(filled)),
        }
    }

    /// End the request with `result`, once: give its tag back and its
    /// data to the submitter.
    pub(crate) fn finish(&self, result: Result) {
        {
            let mut stage = self.stage.lock();
            if *stage == Stage::Ended {
                return;
            }
            *stage = Stage::Ended;
        }
        // The tag first: the block layer counts on one being free when a
        // request has ended.
        self.tags.put(self.tag);
        let result = result.map_err(crate::scsi::to_errno);
        // Before the submitter hears of it: the device must not reach the
        // program's memory any more when that has it back.
        let mapping = self.mapping.lock().take();
        let in_place = mapping.is_some();
        drop(mapping);
        let lent = self.lent.lock().take();
        let mut filled = core::mem::take(&mut *self.filled.lock());
        if self.span.is_some()
            && !in_place
            && self.op == ReqOp::Read
            && lent.is_none()
            && filled.is_empty()
        {
            // The driver put nothing anywhere: zeros, as for any read.
            filled = rust_alloc::vec![0; self.bytes as usize];
        }
        if is_isolated() {
            #[cfg(target_os = "none")]
            if result.is_err() {
                crate::isolation::domains::device_failed();
            }
            // In one go: data that was handed to a driver that fails before
            // it passes it on would be lost.
            outside(|| {
                let data = result.map(|()| self.copied_data(lent.as_ref(), &filled));
                self.ticket.clone().complete(data);
            });
        } else {
            let data = result.map(|()| self.own_data(lent, filled));
            self.ticket.clone().complete(data);
        }
    }

    /// `queue_rq` returned: the request is the driver's now, or, if its
    /// last reference went meanwhile without an end, failed. Returns
    /// whether it is still in flight.
    pub(crate) fn dispatched(&self) -> bool {
        let dropped = {
            let mut stage = self.stage.lock();
            match *stage {
                Stage::Dispatching { dropped: false } => {
                    *stage = Stage::Issued;
                    return true;
                }
                Stage::Dispatching { dropped: true } => true,
                Stage::Issued | Stage::Ended => false,
            }
        };
        if dropped {
            self.finish(Err(EIO));
        }
        false
    }

    /// `queue_rq` gave the request back to be tried again, as a new one:
    /// whether it can be (the driver did not end it, or keep it).
    pub(crate) fn requeue(&self) -> bool {
        {
            let mut stage = self.stage.lock();
            if *stage != (Stage::Dispatching { dropped: true }) {
                return false;
            }
            *stage = Stage::Ended;
        }
        self.tags.put(self.tag);
        true
    }

    /// The last reference to the request went.
    fn released(&self) {
        let issued = {
            let mut stage = self.stage.lock();
            match *stage {
                Stage::Dispatching { .. } => {
                    *stage = Stage::Dispatching { dropped: true };
                    false
                }
                Stage::Issued => true,
                Stage::Ended => false,
            }
        };
        if issued {
            // Never ended: the submitter would wait for ever.
            self.finish(Err(EIO));
        }
    }
}

/// The driver's references share this; when the last goes, the request
/// is released.
struct Handle(Arc<Shared>);

impl Drop for Handle {
    fn drop(&mut self) {
        self.0.released();
    }
}

/// A block request, in flight between the block layer and driver `T`.
pub struct Request<T: Operations> {
    handle: Arc<Handle>,
    _p: PhantomData<fn() -> T>,
}

impl<T: Operations> Clone for Request<T> {
    fn clone(&self) -> Request<T> {
        Request {
            handle: self.handle.clone(),
            _p: PhantomData,
        }
    }
}

impl<T: Operations> AlwaysRefCounted for Request<T> {}

impl<T: Operations> Request<T> {
    /// The first reference to the request `shared` describes.
    pub(crate) fn new(shared: Arc<Shared>) -> ARef<Request<T>> {
        ARef::from_owned(Request {
            handle: Arc::new(Handle(shared)),
            _p: PhantomData,
        })
    }

    fn shared(&self) -> &Shared {
        &self.handle.0
    }

    /// End `this` with `result` if it is the last reference.
    fn try_end(this: ARef<Self>, result: Result) -> core::result::Result<(), ARef<Self>> {
        if Arc::strong_count(&this.handle) != 1 {
            return Err(this);
        }
        this.shared().finish(result);
        Ok(())
    }

    /// Tell the block layer the request has completed without errors
    /// (`blk_mq_end_request` with `BLK_STS_OK`). Gives `this` back if it is
    /// not the only reference to the request.
    pub fn end_ok(this: ARef<Self>) -> core::result::Result<(), ARef<Self>> {
        Self::try_end(this, Ok(()))
    }

    /// Tell the block layer the request has completed with `result`
    /// (`blk_mq_end_request`); as [`end_ok`](Request::end_ok) otherwise.
    pub fn end(this: ARef<Self>, result: Result) -> core::result::Result<(), ARef<Self>> {
        Self::try_end(this, result)
    }

    /// Finish the request through [`Operations::complete`]
    /// (`blk_mq_complete_request`). Linux may run it on another CPU, from
    /// a soft interrupt; Kestrel runs it at once.
    pub fn complete(this: ARef<Self>) {
        T::complete(this);
    }

    /// What the request asks for (`req_op`).
    pub fn op(&self) -> ReqOp {
        self.shared().op
    }

    /// Its first sector (`blk_rq_pos`), in 512-byte sectors.
    pub fn sector(&self) -> u64 {
        self.shared().sector
    }

    /// How many sectors it covers (`blk_rq_sectors`); 0 for a flush.
    pub fn sectors(&self) -> u32 {
        self.shared().bytes >> crate::block::SECTOR_SHIFT
    }

    /// How many bytes it moves (`blk_rq_bytes`), or covers for a discard
    /// or write-zeroes request.
    pub fn bytes(&self) -> u32 {
        self.shared().bytes
    }

    /// Whether a write-zeroes request must keep the space allocated
    /// (`cmd_flags & REQ_NOUNMAP`).
    pub fn nounmap(&self) -> bool {
        self.shared().nounmap
    }

    /// How many ranges a discard or write-zeroes request has
    /// (`blk_rq_nr_discard_segments`): one, as Kestrel's block layer
    /// does not merge them.
    pub fn nr_discard_segments(&self) -> u16 {
        1
    }

    /// Its tag (`rq->tag`): no other request in flight on its hardware
    /// queue has it.
    pub fn tag(&self) -> u32 {
        self.shared().tag
    }

    /// The hardware queue it is on (`rq->mq_hctx->queue_num`).
    pub fn hw_queue(&self) -> u32 {
        self.shared().hw_queue
    }

    /// Run `action` on the data of a write, [`bytes`](Request::bytes)
    /// long. `EIO` if the request has none, or has ended.
    pub fn with_data<R>(&self, action: impl FnOnce(&[u8]) -> R) -> Result<R> {
        if let (ReqOp::Write, Some(span)) = (self.op(), &self.shared().span) {
            let mut bytes = rust_alloc::vec![0; self.bytes() as usize];
            span.try_with(|span| span.read(0, &mut bytes)).ok_or(EIO)?;
            return Ok(action(&bytes));
        }
        let write = self.shared().write.as_ref().ok_or(EIO)?;
        write.try_with(|data| action(data)).ok_or(EIO)
    }

    /// Map the request's data for `dma`'s device where it is, in a
    /// program's memory, if it is there (what `blk_rq_map_sg` and
    /// `dma_map_sg` do in Linux; Kestrel's IOMMU makes one range of it).
    /// The mapping ends with the request. `None` if the data has to be
    /// copied: it is not in place ([`GenDiskBuilder::max_mapped_size`]
    /// says who gets such requests), or cannot be mapped now.
    ///
    /// [`GenDiskBuilder::max_mapped_size`]: super::GenDiskBuilder::max_mapped_size
    pub fn map_data(&self, dma: &DmaDevice) -> Option<Mapped> {
        let shared = self.shared();
        let read = self.op() == ReqOp::Read;
        let mapping = shared
            .span
            .as_ref()?
            .try_with(|span| SpanMapping::new(dma, span, read))?
            .ok()?;
        let mapped = mapping.mapped();
        *shared.mapping.lock() = Some(mapping);
        Some(mapped)
    }

    /// Have `action` fill the data of a read, [`bytes`](Request::bytes)
    /// long. `action` runs under a spin lock.
    pub fn fill_data<R>(&self, action: impl FnOnce(&mut [u8]) -> R) -> R {
        let mut filled = self.shared().filled.lock();
        if filled.is_empty() {
            filled.resize(self.bytes() as usize, 0);
        }
        action(&mut filled)
    }

    /// Hand a read's data back in `memory` from `offset` on, instead of
    /// in a buffer that is filled: what the device read into a DMA buffer
    /// goes to the submitter without a copy, and `memory` with it, until
    /// the submitter lets go; or, from a driver in a domain, a lease of it
    /// ([`Memory::lease`]). Kestrel's alone; Linux's reads
    /// land in the submitter's pages to begin with. `EINVAL` unless the
    /// request is a read and `memory` holds all of its data there.
    pub fn lend_data(&self, memory: Arc<dyn Memory>, offset: usize) -> Result {
        let end = offset.checked_add(self.bytes() as usize);
        if self.op() != ReqOp::Read || end.is_none_or(|end| end > memory.len()) {
            return Err(EINVAL);
        }
        *self.shared().lent.lock() = Some((memory, offset));
        Ok(())
    }
}
