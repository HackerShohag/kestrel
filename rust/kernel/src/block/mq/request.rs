// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Requests, as Linux's `struct request` behind `kernel::block::mq::Request`.

use core::marker::PhantomData;
use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use kestrel_blk::{Completion, Data, Memory};

use super::Operations;
use super::tag_set::Tags;
use crate::error::Result;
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

/// What lives as long as the block layer has the request: the parts the
/// driver's references share, and what a retry needs.
pub(crate) struct Shared {
    op: ReqOp,
    sector: u64,
    bytes: u32,
    /// `REQ_NOUNMAP`, for a write-zeroes request.
    nounmap: bool,
    hw_queue: u32,
    tag: u32,
    tags: Arc<Tags>,
    data: SpinLock<Vec<u8>>,
    /// A read's data in memory the driver lent, which goes back to the
    /// submitter in place of `data`.
    lent: SpinLock<Option<Data>>,
    done: Completion,
    stage: SpinLock<Stage>,
}

impl Shared {
    #[allow(clippy::too_many_arguments)]
    /// A request of `bytes` bytes, moving `data` (which a discard or
    /// write-zeroes request has none of).
    pub(crate) fn new(
        (op, sector, bytes, nounmap): (ReqOp, u64, u32, bool),
        data: Vec<u8>,
        hw_queue: u32,
        tags: Arc<Tags>,
        tag: u32,
        done: Completion,
    ) -> Arc<Shared> {
        Arc::new(Shared {
            op,
            sector,
            bytes,
            nounmap,
            hw_queue,
            tag,
            tags,
            data: SpinLock::__new(data),
            lent: SpinLock::__new(None),
            done,
            stage: SpinLock::__new(Stage::Dispatching { dropped: false }),
        })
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
        let data = match self.lent.lock().take() {
            Some(lent) => lent,
            None => Data::from(core::mem::take(&mut *self.data.lock())),
        };
        self.tags.put(self.tag);
        self.done
            .complete_data(result.map(|()| data).map_err(crate::scsi::to_errno));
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
            self.finish(Err(crate::error::code::EIO));
        }
        false
    }

    /// `queue_rq` gave the request back to be tried again: whether it
    /// still can be (the driver did not end it, or keep it).
    pub(crate) fn requeue(&self) -> bool {
        let mut stage = self.stage.lock();
        if *stage == (Stage::Dispatching { dropped: true }) {
            *stage = Stage::Dispatching { dropped: false };
            return true;
        }
        false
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
            self.finish(Err(crate::error::code::EIO));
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

    /// Run `action` on the request's data, [`bytes`](Request::bytes)
    /// long: what to write, or where to put what was read. Empty once
    /// the request has ended. `action` runs under a spin lock.
    pub fn with_data<R>(&self, action: impl FnOnce(&mut [u8]) -> R) -> R {
        action(&mut self.shared().data.lock())
    }

    /// Hand a read's data back in `memory` from `offset` on, instead of
    /// in the request's own buffer: what the device read into a DMA
    /// buffer goes to the submitter without a copy, and `memory` with
    /// it, until the submitter lets go. Kestrel's alone; Linux's reads
    /// land in the submitter's pages to begin with. `EINVAL` unless the
    /// request is a read and `memory` holds all of its data there.
    pub fn lend_data(&self, memory: Arc<dyn Memory>, offset: usize) -> Result {
        if self.op() != ReqOp::Read {
            return Err(crate::error::code::EINVAL);
        }
        let data = Data::lent(memory, offset, self.bytes() as usize)
            .map_err(|_| crate::error::code::EINVAL)?;
        *self.shared().lent.lock() = Some(data);
        Ok(())
    }
}
