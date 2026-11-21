// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Blocking synchronisation for kernel tasks, in safe Rust.
//!
//! The trusted core provides the two locks that need an unsafe cell
//! ([`Mutex`] and [`RwLock`], re-exported here) and the `park`/`unpark`
//! mechanism. Everything else is built on those: wait queues, condition
//! variables and counting semaphores.
//!
//! All of these may block, so none of them may be used from interrupt
//! context or while a spin lock is held.
//!
//! Wake-ups can be spurious, as with `park`. Every wait in this crate takes
//! or re-checks a condition for that reason.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod channel;

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;

pub use kestrel_core::sync::{
    Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard, SpinLock,
};
use kestrel_core::task::{self, Task};
use kestrel_core::time;

/// A queue of tasks waiting for some condition to become true.
///
/// Waking is free of locks when nobody waits, so a hot path can call
/// [`wake_one`](WaitQueue::wake_one) unconditionally.
pub struct WaitQueue {
    waiters: SpinLock<VecDeque<Arc<Task>>>,
    /// Number of entries in `waiters`, readable without the lock.
    waiting: AtomicUsize,
}

impl WaitQueue {
    /// Create an empty queue.
    pub const fn new() -> Self {
        Self {
            waiters: SpinLock::new(VecDeque::new()),
            waiting: AtomicUsize::new(0),
        }
    }

    fn remove(&self, task: &Arc<Task>) {
        let mut waiters = self.waiters.lock();
        waiters.retain(|waiter| !Arc::ptr_eq(waiter, task));
        self.waiting.store(waiters.len(), Ordering::SeqCst);
    }

    /// Put `task` at the back of the queue, once.
    fn insert(&self, task: &Arc<Task>) {
        let mut waiters = self.waiters.lock();
        waiters.retain(|waiter| !Arc::ptr_eq(waiter, task));
        waiters.push_back(task.clone());
        self.waiting.store(waiters.len(), Ordering::SeqCst);
    }

    /// Whether nobody waits, decided without taking the lock.
    ///
    /// A waiter announces itself in `waiting` and then checks its
    /// condition; a waker changes the condition and then looks at
    /// `waiting`. For one of the two to always see the other, the waker's
    /// look has to be a full memory barrier: a plain load could run while
    /// the waker's own change is still in its store buffer, invisible to
    /// the waiter. A locked read-modify-write is such a barrier.
    fn nobody_waits(&self) -> bool {
        self.waiting.fetch_add(0, Ordering::SeqCst) == 0
    }

    /// Block the calling task until `condition` returns `Some`, and return
    /// that value. `condition` is checked before waiting and again after
    /// every wake-up; whoever makes it true must call [`wake_one`] or
    /// [`wake_all`] afterwards.
    ///
    /// [`wake_one`]: WaitQueue::wake_one
    /// [`wake_all`]: WaitQueue::wake_all
    pub fn wait_until<R>(&self, mut condition: impl FnMut() -> Option<R>) -> R {
        if let Some(result) = condition() {
            return result;
        }
        let me = Task::current();
        loop {
            // Queue first, check second: a wake-up between the two finds
            // the task in the queue and leaves a token for `park`.
            self.insert(&me);
            if let Some(result) = condition() {
                // Not waiting after all: a later wake-up must not be spent
                // on this task.
                self.remove(&me);
                return result;
            }
            task::park();
        }
    }

    /// Like [`wait_until`](WaitQueue::wait_until), but gives up after
    /// `timeout` and returns `None`.
    pub fn wait_until_timeout<R>(
        &self,
        timeout: Duration,
        mut condition: impl FnMut() -> Option<R>,
    ) -> Option<R> {
        if let Some(result) = condition() {
            return Some(result);
        }
        let deadline = time::now().saturating_add(timeout);
        let me = Task::current();
        loop {
            self.insert(&me);
            if let Some(result) = condition() {
                self.remove(&me);
                return Some(result);
            }
            let remaining = deadline.saturating_sub(time::now());
            if remaining.is_zero() {
                self.remove(&me);
                return None;
            }
            kestrel_sched::park_timeout(remaining);
        }
    }

    /// Wake the task that has waited longest. Returns whether there was one.
    pub fn wake_one(&self) -> bool {
        if self.nobody_waits() {
            return false;
        }
        let waiter = {
            let mut waiters = self.waiters.lock();
            let waiter = waiters.pop_front();
            self.waiting.store(waiters.len(), Ordering::SeqCst);
            waiter
        };
        match waiter {
            Some(waiter) => {
                waiter.unpark();
                true
            }
            None => false,
        }
    }

    /// Wake every waiting task. Returns how many there were.
    pub fn wake_all(&self) -> usize {
        if self.nobody_waits() {
            return 0;
        }
        let waiters = {
            let mut waiters = self.waiters.lock();
            self.waiting.store(0, Ordering::SeqCst);
            core::mem::take(&mut *waiters)
        };
        let count = waiters.len();
        for waiter in waiters {
            waiter.unpark();
        }
        count
    }
}

impl Default for WaitQueue {
    fn default() -> Self {
        Self::new()
    }
}

/// A condition variable for use with [`Mutex`].
pub struct Condvar {
    waiters: SpinLock<VecDeque<Arc<Task>>>,
}

impl Condvar {
    /// Create a condition variable with no waiters.
    pub const fn new() -> Self {
        Self {
            waiters: SpinLock::new(VecDeque::new()),
        }
    }

    fn remove(&self, task: &Arc<Task>) {
        self.waiters
            .lock()
            .retain(|waiter| !Arc::ptr_eq(waiter, task));
    }

    /// Release the mutex, block until notified, and take the mutex again.
    ///
    /// May return without a notification; call it in a loop that checks
    /// the condition, or use [`wait_while`](Condvar::wait_while).
    pub fn wait<'a, T: ?Sized>(&self, guard: MutexGuard<'a, T>) -> MutexGuard<'a, T> {
        let mutex = MutexGuard::mutex(&guard);
        let me = Task::current();
        // Queued before the mutex is released: a notification sent after
        // the release finds the task and leaves a token for `park`.
        self.waiters.lock().push_back(me.clone());
        drop(guard);
        task::park();
        self.remove(&me);
        mutex.lock()
    }

    /// Wait until `condition` no longer holds for the protected value.
    pub fn wait_while<'a, T: ?Sized>(
        &self,
        mut guard: MutexGuard<'a, T>,
        mut condition: impl FnMut(&mut T) -> bool,
    ) -> MutexGuard<'a, T> {
        while condition(&mut guard) {
            guard = self.wait(guard);
        }
        guard
    }

    /// Like [`wait`](Condvar::wait), but returns after `timeout` at the
    /// latest. The flag is `true` if the time ran out.
    pub fn wait_timeout<'a, T: ?Sized>(
        &self,
        guard: MutexGuard<'a, T>,
        timeout: Duration,
    ) -> (MutexGuard<'a, T>, bool) {
        let mutex = MutexGuard::mutex(&guard);
        let me = Task::current();
        self.waiters.lock().push_back(me.clone());
        drop(guard);
        let woken = kestrel_sched::park_timeout(timeout);
        self.remove(&me);
        (mutex.lock(), !woken)
    }

    /// Wake one waiting task, if any.
    pub fn notify_one(&self) {
        let waiter = self.waiters.lock().pop_front();
        if let Some(waiter) = waiter {
            waiter.unpark();
        }
    }

    /// Wake every waiting task.
    pub fn notify_all(&self) {
        let waiters = core::mem::take(&mut *self.waiters.lock());
        for waiter in waiters {
            waiter.unpark();
        }
    }
}

impl Default for Condvar {
    fn default() -> Self {
        Self::new()
    }
}

/// A counting semaphore.
pub struct Semaphore {
    permits: SpinLock<usize>,
    queue: WaitQueue,
}

impl Semaphore {
    /// Create a semaphore with `permits` permits available.
    pub const fn new(permits: usize) -> Self {
        Self {
            permits: SpinLock::new(permits),
            queue: WaitQueue::new(),
        }
    }

    fn take(&self) -> Option<()> {
        let mut permits = self.permits.lock();
        (*permits > 0).then(|| *permits -= 1)
    }

    /// Take a permit, blocking until one is available.
    pub fn acquire(&self) {
        self.queue.wait_until(|| self.take());
    }

    /// Take a permit if one is available right now.
    pub fn try_acquire(&self) -> bool {
        self.take().is_some()
    }

    /// Take a permit, giving up after `timeout`. Returns whether a permit
    /// was taken.
    pub fn acquire_timeout(&self, timeout: Duration) -> bool {
        self.queue
            .wait_until_timeout(timeout, || self.take())
            .is_some()
    }

    /// Give a permit back and wake one waiter.
    pub fn release(&self) {
        *self.permits.lock() += 1;
        self.queue.wake_one();
    }

    /// Permits available right now.
    pub fn available(&self) -> usize {
        *self.permits.lock()
    }
}
