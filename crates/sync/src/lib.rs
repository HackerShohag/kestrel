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

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::time::Duration;

pub use kestrel_core::sync::{
    Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard, SpinLock,
};
use kestrel_core::task::{self, Task};
use kestrel_core::time;

/// A queue of tasks waiting for some condition to become true.
pub struct WaitQueue {
    waiters: SpinLock<VecDeque<Arc<Task>>>,
}

impl WaitQueue {
    /// Create an empty queue.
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
            self.remove(&me);
            self.waiters.lock().push_back(me.clone());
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
        let deadline = time::now() + timeout;
        let me = Task::current();
        loop {
            self.remove(&me);
            self.waiters.lock().push_back(me.clone());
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
        let waiter = self.waiters.lock().pop_front();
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
        let waiters = core::mem::take(&mut *self.waiters.lock());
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
