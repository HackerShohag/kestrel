// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Work queues: functions run later, on a kernel task, where they may
//! sleep (Linux's `kernel::workqueue`).
//!
//! [`system`] is the system queue, and [`Queue::try_spawn`] runs a closure
//! on it, as in Linux's Rust API. Kestrel's system queue is one kernel
//! task that runs the items in the order they came (Linux has a pool of
//! workers per CPU), started with the first item.
//!
//! [`Work`] is C's `struct work_struct` for drivers translated from C:
//! one function, queued at most once at a time (`schedule_work` says
//! false when it already is), which can be held back and waited for
//! (`disable_work_sync`) and let run again (`enable_work`). Linux's Rust
//! `Work<T, ID>` with `impl_has_work!` is not here yet.
//!
//! An item of a driver in a domain runs in the domain; the queue and its
//! task are the kernel's.
//!
//! On the host there are no tasks: an item runs at once, on the caller.

use kestrel_core::exchange::Loaned;
use rust_alloc::boxed::Box;
use rust_alloc::sync::Arc;

use crate::alloc::{AllocError, Flags};
use crate::isolation::{Held, Life, Visit, lend, outside};
use crate::sync::{SpinLock, WaitQueue};

/// An item of a queue.
type Item = Box<dyn FnOnce() + Send>;

/// A work queue (Linux's `struct workqueue_struct`).
pub struct Queue {
    #[cfg(target_os = "none")]
    items: SpinLock<rust_alloc::collections::VecDeque<Item>>,
    #[cfg(target_os = "none")]
    more: WaitQueue,
    /// Whether its task runs.
    #[cfg(target_os = "none")]
    started: core::sync::atomic::AtomicBool,
}

static SYSTEM: Queue = Queue {
    #[cfg(target_os = "none")]
    items: SpinLock::__new(rust_alloc::collections::VecDeque::new()),
    #[cfg(target_os = "none")]
    more: WaitQueue::new(),
    #[cfg(target_os = "none")]
    started: core::sync::atomic::AtomicBool::new(false),
};

/// The system work queue (Linux's `system_wq`).
pub fn system() -> &'static Queue {
    &SYSTEM
}

impl Queue {
    /// Run `func` on the queue (Linux's `Queue::try_spawn`).
    pub fn try_spawn<T: 'static + Send + FnOnce()>(
        &self,
        _flags: Flags,
        func: T,
    ) -> Result<(), AllocError> {
        match Life::current() {
            None => self.push(Box::new(func)),
            life => {
                let func = Held::new(func, life);
                outside(|| {
                    self.push(Box::new(move || {
                        func.enter(|func| func());
                    }))
                })
            }
        }
    }

    #[cfg(target_os = "none")]
    fn push(&self, item: Item) -> Result<(), AllocError> {
        use core::sync::atomic::Ordering;
        if !self.started.swap(true, Ordering::AcqRel) {
            // Only the system queue exists, so its task can name it.
            if kestrel_sched::spawn("kworker", || SYSTEM.run()).is_none() {
                self.started.store(false, Ordering::Release);
                return Err(AllocError);
            }
        }
        self.items.lock().push_back(item);
        self.more.wake_all();
        Ok(())
    }

    #[cfg(not(target_os = "none"))]
    fn push(&self, item: Item) -> Result<(), AllocError> {
        item();
        Ok(())
    }

    /// The queue's task: one item after the other.
    #[cfg(target_os = "none")]
    fn run(&self) {
        loop {
            let item = self.more.wait_until(|| self.items.lock().pop_front());
            item();
        }
    }
}

/// Where a [`Work`] is.
#[derive(Default)]
struct WorkState {
    /// Queued, and not yet started.
    pending: bool,
    running: bool,
    /// Times it was disabled and not yet enabled again.
    disabled: u32,
}

struct WorkInner {
    func: Box<dyn Fn() + Send + Sync>,
    state: SpinLock<WorkState>,
    idle: WaitQueue,
}

impl WorkInner {
    fn run(&self) {
        {
            let mut state = self.state.lock();
            // Cancelled meanwhile, or run by an earlier item.
            if !state.pending {
                return;
            }
            state.pending = false;
            state.running = true;
        }
        (self.func)();
        self.state.lock().running = false;
        self.idle.wake_all();
    }
}

/// A function run on the system queue when scheduled (C's `struct
/// work_struct` after `INIT_WORK`). The function must not hold the work
/// itself: the driver keeps it, and stops it with [`Work::disable_sync`]
/// before what the function uses goes.
pub struct Work {
    inner: Arc<WorkInner>,
    /// What the queue runs it through; `None` if there was no memory, and
    /// it never runs then.
    lent: Option<Loaned<Arc<WorkInner>>>,
}

impl Work {
    /// Work that runs `func` (`INIT_WORK`).
    pub fn new(func: impl Fn() + Send + Sync + 'static) -> Work {
        let inner = Arc::new(WorkInner {
            func: Box::new(func),
            state: SpinLock::__new(WorkState::default()),
            idle: WaitQueue::new(),
        });
        Work {
            lent: lend(inner.clone()).ok(),
            inner,
        }
    }

    /// Have it run (`schedule_work`): false if it is queued already, or
    /// disabled. Callable from an interrupt callback.
    pub fn schedule(&self) -> bool {
        let Some(lent) = &self.lent else {
            return false;
        };
        {
            let mut state = self.inner.state.lock();
            if state.pending || state.disabled > 0 {
                return false;
            }
            state.pending = true;
        }
        let work = Visit::to(lent);
        let queued = outside(|| {
            system().push(Box::new(move || {
                work.visit(|inner| inner.run());
            }))
        });
        if queued.is_err() {
            self.inner.state.lock().pending = false;
            return false;
        }
        true
    }

    /// Hold it back (`disable_work`): it is no longer queued, and is not
    /// queued again until enabled as often. Whether it was queued.
    pub fn disable(&self) -> bool {
        let mut state = self.inner.state.lock();
        state.disabled += 1;
        core::mem::replace(&mut state.pending, false)
    }

    /// [`Work::disable`], then wait until it is not running
    /// (`disable_work_sync`). Not from the work's own function.
    pub fn disable_sync(&self) -> bool {
        let pending = self.disable();
        self.inner
            .idle
            .wait_until(|| (!self.inner.state.lock().running).then_some(()));
        pending
    }

    /// Undo a [`Work::disable`] (`enable_work`): whether it may be queued
    /// again now.
    pub fn enable(&self) -> bool {
        let mut state = self.inner.state.lock();
        state.disabled = state.disabled.saturating_sub(1);
        state.disabled == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn work_runs_when_scheduled_and_not_while_disabled() {
        let runs = Arc::new(AtomicU32::new(0));
        let counted = runs.clone();
        let work = Work::new(move || {
            counted.fetch_add(1, Ordering::Relaxed);
        });
        assert!(work.schedule());
        assert_eq!(runs.load(Ordering::Relaxed), 1);
        assert!(!work.disable_sync());
        assert!(!work.schedule());
        assert!(!work.disable());
        assert!(!work.enable());
        assert!(!work.schedule());
        assert!(work.enable());
        assert!(work.schedule());
        assert_eq!(runs.load(Ordering::Relaxed), 2);
        let ran = Arc::new(AtomicU32::new(0));
        let seen = ran.clone();
        assert!(
            system()
                .try_spawn(crate::alloc::flags::GFP_KERNEL, move || {
                    seen.fetch_add(1, Ordering::Relaxed);
                })
                .is_ok()
        );
        assert_eq!(ran.load(Ordering::Relaxed), 1);
    }
}
