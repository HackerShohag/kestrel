// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! What a block driver implements, as Linux's `blk_mq_ops`.

use crate::block::mq::Request;
use crate::error::Result;
use crate::sync::aref::ARef;
use crate::types::ForeignOwnable;

type ForeignBorrowed<'a, T> = <T as ForeignOwnable>::Borrowed<'a>;

/// A block driver's operations. Implement it with `#[vtable]`.
#[macros::vtable]
pub trait Operations: Sized {
    /// The data of each disk's queue, given to [`queue_rq`] and
    /// [`commit_rqs`] (Linux's `queuedata`).
    ///
    /// [`queue_rq`]: Operations::queue_rq
    /// [`commit_rqs`]: Operations::commit_rqs
    type QueueData: ForeignOwnable + Sync;

    /// Start `rq`. With `is_last` false more requests follow at once, and
    /// the driver may wait for [`commit_rqs`](Operations::commit_rqs)
    /// before it tells the device. An error ends the request with it, but
    /// `ENOMEM`, `EBUSY` and `EAGAIN`, which give it back to be tried
    /// again; either way the driver must not keep `rq`.
    fn queue_rq(
        queue_data: ForeignBorrowed<'_, Self::QueueData>,
        rq: ARef<Request<Self>>,
        is_last: bool,
    ) -> Result;

    /// Tell the device about the requests queued so far.
    fn commit_rqs(queue_data: ForeignBorrowed<'_, Self::QueueData>);

    /// Finish a request that [`Request::complete`] handed back.
    fn complete(rq: ARef<Request<Self>>);

    /// Look for completed requests, on queues that are polled. Kestrel
    /// has no polled queues, so this is never called.
    fn poll() -> bool {
        false
    }
}
