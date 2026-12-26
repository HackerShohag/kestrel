// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Tag sets, as Linux's `struct blk_mq_tag_set`: the hardware queues of
//! the disks that share them, and the tags that number the requests in
//! flight on each.

use core::marker::PhantomData;
use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use crate::block::mq::Operations;
use crate::error::{Error, code::EINVAL};
use crate::init::PinInit;
use crate::sync::{SpinLock, WaitQueue};

/// The tags of one hardware queue.
pub(crate) struct Tags {
    /// Free tags; the lowest is handed out first.
    free: SpinLock<Vec<u32>>,
    freed: WaitQueue,
}

impl Tags {
    fn new(depth: u32) -> Tags {
        Tags {
            free: SpinLock::__new((0..depth).rev().collect()),
            freed: WaitQueue::new(),
        }
    }

    /// A free tag, waiting for one when the queue is full.
    pub(crate) fn get(&self) -> u32 {
        self.freed.wait_until(|| self.free.lock().pop())
    }

    /// Give `tag` back.
    pub(crate) fn put(&self, tag: u32) {
        self.free.lock().push(tag);
        self.freed.wake_all();
    }

    /// How many tags are free, for tests.
    #[cfg(test)]
    pub(crate) fn available(&self) -> usize {
        self.free.lock().len()
    }
}

/// The hardware queues and tags of the disks of driver `T`.
pub struct TagSet<T: Operations> {
    queues: Vec<Arc<Tags>>,
    depth: u32,
    _p: PhantomData<fn() -> T>,
}

impl<T: Operations> TagSet<T> {
    /// `nr_hw_queues` hardware queues with `num_tags` tags each. Kestrel
    /// has one map of CPUs to queues, so `num_maps` must be 1 (Linux's
    /// further maps are for polled and read queues).
    pub fn new(nr_hw_queues: u32, num_tags: u32, num_maps: u32) -> impl PinInit<Self, Error> {
        if nr_hw_queues == 0 || num_tags == 0 || num_maps != 1 {
            return Err(EINVAL);
        }
        Ok(TagSet {
            queues: (0..nr_hw_queues)
                .map(|_| Arc::new(Tags::new(num_tags)))
                .collect(),
            depth: num_tags,
            _p: PhantomData,
        })
    }

    /// The number of hardware queues.
    pub(crate) fn hw_queues(&self) -> usize {
        self.queues.len()
    }

    /// How many requests a queue holds.
    pub(crate) fn depth(&self) -> usize {
        self.depth as usize
    }

    /// The tags of hardware queue `index`.
    pub(crate) fn tags(&self, index: usize) -> &Arc<Tags> {
        &self.queues[index]
    }
}
