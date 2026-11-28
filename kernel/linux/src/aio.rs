// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Linux's asynchronous I/O (`io_setup`, `io_submit`, `io_getevents`,
//! `io_pgetevents`, `io_cancel`, `io_destroy`): the bookkeeping.
//!
//! A context is named by the address of a zeroed page the process gets
//! mapped, as on Linux, where it is a ring that libaio reads events from:
//! here it holds no ring (its magic number is not there), so libaio asks
//! the kernel. Requests are carried out when they are submitted, as
//! Linux does for most files, and their completions wait in the context
//! for `io_getevents`. Nothing is ever in flight, so `io_cancel` finds
//! nothing to cancel. Contexts are the process's: not inherited by a
//! child, gone at `execve` and exit.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};

use kestrel_core::sync::SpinLock;
use kestrel_sync::WaitQueue;
use kestrel_vfs::{Errno, Result};

/// `/proc/sys/fs/aio-max-nr`: events all contexts may ask for together.
pub const MAX_EVENTS: usize = 65536;
/// Events asked for so far (`/proc/sys/fs/aio-nr`).
static EVENTS: AtomicUsize = AtomicUsize::new(0);

pub fn events_in_use() -> usize {
    EVENTS.load(Ordering::Relaxed)
}

/// `struct io_event`: the request's `aio_data`, the `struct iocb`'s
/// address, the result and a second one.
pub const EVENT_SIZE: usize = 32;

pub fn event(data: u64, iocb: u64, result: i64) -> [u8; EVENT_SIZE] {
    let mut event = [0u8; EVENT_SIZE];
    event[..8].copy_from_slice(&data.to_le_bytes());
    event[8..16].copy_from_slice(&iocb.to_le_bytes());
    event[16..24].copy_from_slice(&result.to_le_bytes());
    event
}

/// One context.
pub struct Context {
    /// The page that names it, and its length.
    pub base: u64,
    pub len: u64,
    asked: usize,
    /// The most completions it keeps before `io_submit` says `EAGAIN`.
    capacity: usize,
    done: SpinLock<VecDeque<[u8; EVENT_SIZE]>>,
    pub ready: WaitQueue,
}

impl Context {
    /// Room for one more completion, as `io_submit` takes a request.
    pub fn has_room(&self) -> bool {
        self.done.lock().len() < self.capacity
    }

    pub fn complete(&self, event: [u8; EVENT_SIZE]) {
        self.done.lock().push_back(event);
        self.ready.wake_all();
    }

    pub fn completed(&self) -> usize {
        self.done.lock().len()
    }

    /// Up to `most` completions, oldest first.
    pub fn take(&self, most: usize) -> alloc::vec::Vec<[u8; EVENT_SIZE]> {
        let mut done = self.done.lock();
        let count = most.min(done.len());
        done.drain(..count).collect()
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        EVENTS.fetch_sub(self.asked, Ordering::Relaxed);
    }
}

/// A process's contexts, by name.
pub struct Contexts(SpinLock<BTreeMap<u64, Arc<Context>>>);

impl Default for Contexts {
    fn default() -> Contexts {
        Contexts(SpinLock::new(BTreeMap::new()))
    }
}

impl Contexts {
    /// Check `nr_events` for a new context: `EINVAL` for none or more than
    /// Linux takes at all, `EAGAIN` past what is left of the limit. Takes
    /// the events from the limit; [`Contexts::add`] gives them to the
    /// context, which gives them back when it goes.
    pub fn reserve(nr_events: u32) -> Result<usize> {
        let asked = nr_events as usize;
        if asked == 0 || asked > 0x1000_0000 / EVENT_SIZE {
            return Err(Errno::EINVAL);
        }
        let mut used = EVENTS.load(Ordering::Relaxed);
        loop {
            if used + asked > MAX_EVENTS {
                return Err(Errno::EAGAIN);
            }
            match EVENTS.compare_exchange_weak(
                used,
                used + asked,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Ok(asked),
                Err(now) => used = now,
            }
        }
    }

    /// Give back events reserved for a context that was not made.
    pub fn unreserve(asked: usize) {
        EVENTS.fetch_sub(asked, Ordering::Relaxed);
    }

    /// The context named by the page at `base`, `len` long, for `asked`
    /// reserved events.
    pub fn add(&self, base: u64, len: u64, asked: usize) -> Arc<Context> {
        let context = Arc::new(Context {
            base,
            len,
            asked,
            // Linux keeps more than asked for, too.
            capacity: (asked * 2).max(32),
            done: SpinLock::new(VecDeque::new()),
            ready: WaitQueue::new(),
        });
        self.0.lock().insert(base, context.clone());
        context
    }

    /// `EINVAL` for a name that is no context of the process.
    pub fn get(&self, id: u64) -> Result<Arc<Context>> {
        self.0.lock().get(&id).cloned().ok_or(Errno::EINVAL)
    }

    pub fn remove(&self, id: u64) -> Result<Arc<Context>> {
        let context = self.0.lock().remove(&id).ok_or(Errno::EINVAL)?;
        // Whoever waits on it ends.
        context.ready.wake_all();
        Ok(context)
    }

    /// `execve`: every context goes.
    pub fn clear(&self) -> alloc::vec::Vec<Arc<Context>> {
        core::mem::take(&mut *self.0.lock()).into_values().collect()
    }
}
