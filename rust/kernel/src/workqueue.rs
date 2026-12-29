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
//! (`disable_work_sync`) and let run again (`enable_work`).
//! [`Work::schedule_after`] queues it later, as a `struct delayed_work`;
//! one task keeps the times of all of them. Linux's Rust
//! `Work<T, ID>` with `impl_has_work!` is not here yet.
//!
//! An item of a driver in a domain runs in the domain; the queue and its
//! task are the kernel's.
//!
//! On the host there are no tasks: an item runs at once, on the caller,
//! and one that was to run later when the test calls [`run_due_work`].

use kestrel_core::exchange::Loaned;
use rust_alloc::boxed::Box;
use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use core::time::Duration;

use crate::alloc::{AllocError, Flags};
use crate::isolation::{Held, Life, Visit, lend, outside};
use crate::sync::{SpinLock, WaitQueue};
use crate::time::Delta;

/// An item of a queue.
type Item = Box<dyn FnOnce() + Send>;

/// A work queue (Linux's `struct workqueue_struct`): one task that runs
/// one item after the other.
pub struct Queue {
    /// Its task's name.
    #[cfg(target_os = "none")]
    name: &'static str,
    /// Items stay until the test asks for them.
    #[cfg(not(target_os = "none"))]
    held: Option<SpinLock<Vec<Item>>>,
    #[cfg(target_os = "none")]
    items: SpinLock<rust_alloc::collections::VecDeque<Item>>,
    #[cfg(target_os = "none")]
    more: WaitQueue,
    /// Whether its task runs.
    #[cfg(target_os = "none")]
    started: core::sync::atomic::AtomicBool,
}

static SYSTEM: Queue = Queue::make("kworker", false);

/// The system work queue (Linux's `system_wq`).
pub fn system() -> &'static Queue {
    &SYSTEM
}

impl Queue {
    /// Run `func` on the queue (Linux's `Queue::try_spawn`).
    pub fn try_spawn<T: 'static + Send + FnOnce()>(
        &'static self,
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

    /// A queue with a task of its own (`alloc_workqueue`), for a `static`.
    ///
    /// The system queue is not for items that wait for something an item of
    /// that queue may be needed for: they would wait for ever.
    pub const fn new(name: &'static str) -> Queue {
        Queue::make(name, true)
    }

    /// `hold`: on the host, items wait for the test.
    const fn make(name: &'static str, hold: bool) -> Queue {
        let _ = (name, hold);
        Queue {
            #[cfg(target_os = "none")]
            name,
            #[cfg(not(target_os = "none"))]
            held: if hold {
                Some(SpinLock::__new(Vec::new()))
            } else {
                None
            },
            #[cfg(target_os = "none")]
            items: SpinLock::__new(rust_alloc::collections::VecDeque::new()),
            #[cfg(target_os = "none")]
            more: WaitQueue::new(),
            #[cfg(target_os = "none")]
            started: core::sync::atomic::AtomicBool::new(false),
        }
    }

    /// On the host: run what was queued, on the caller. How many items that
    /// were.
    #[cfg(not(target_os = "none"))]
    pub fn run_held(&self) -> usize {
        let mut count = 0;
        while let Some(held) = &self.held {
            let items = core::mem::take(&mut *held.lock());
            if items.is_empty() {
                break;
            }
            count += items.len();
            items.into_iter().for_each(|item| item());
        }
        count
    }

    #[cfg(target_os = "none")]
    pub(crate) fn push(&'static self, item: Item) -> Result<(), AllocError> {
        use core::sync::atomic::Ordering;
        if !self.started.swap(true, Ordering::AcqRel)
            && kestrel_sched::spawn(self.name, || self.run()).is_none()
        {
            self.started.store(false, Ordering::Release);
            return Err(AllocError);
        }
        self.items.lock().push_back(item);
        self.more.wake_all();
        Ok(())
    }

    #[cfg(not(target_os = "none"))]
    pub(crate) fn push(&'static self, item: Item) -> Result<(), AllocError> {
        match &self.held {
            Some(held) => held.lock().push(item),
            None => item(),
        }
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
    /// Counts the times it was queued, so that an item left over from a
    /// time that was cancelled does nothing.
    turn: u64,
}

/// An item that is to be queued at a time.
struct Timed {
    at: Duration,
    item: Item,
}

static TIMED: SpinLock<Vec<Timed>> = SpinLock::__new(Vec::new());
static TIMED_CHANGED: WaitQueue = WaitQueue::new();

/// Queue the items whose time has come. When the next one is due.
pub fn run_due_work() -> Option<Duration> {
    let now = crate::time::now();
    let due: Vec<Timed> = {
        let mut timed = TIMED.lock();
        let (due, later) = core::mem::take(&mut *timed)
            .into_iter()
            .partition(|entry| entry.at <= now);
        *timed = later;
        due
    };
    for entry in due {
        if system().push(entry.item).is_err() {
            crate::pr_err!("workqueue: no memory for delayed work\n");
        }
    }
    TIMED.lock().iter().map(|entry| entry.at).min()
}

/// Have `item` queued at `at`.
fn push_at(at: Duration, item: Item) -> Result<(), AllocError> {
    #[cfg(target_os = "none")]
    {
        use core::sync::atomic::{AtomicBool, Ordering};
        static STARTED: AtomicBool = AtomicBool::new(false);
        if !STARTED.swap(true, Ordering::AcqRel)
            && kestrel_sched::spawn("kworker-timer", keep_times).is_none()
        {
            STARTED.store(false, Ordering::Release);
            return Err(AllocError);
        }
    }
    TIMED.lock().push(Timed { at, item });
    TIMED_CHANGED.wake_all();
    Ok(())
}

/// The task that queues timed items.
#[cfg(target_os = "none")]
fn keep_times() {
    loop {
        let next = run_due_work();
        let earlier = || {
            let first = TIMED.lock().iter().map(|entry| entry.at).min();
            first
                .is_some_and(|first| next.is_none_or(|next| first < next))
                .then_some(())
        };
        match next {
            Some(at) => {
                let wait = at.saturating_sub(crate::time::now()).as_nanos() as i64;
                let _ =
                    TIMED_CHANGED.wait_until_timeout(crate::time::Delta::from_nanos(wait), earlier);
            }
            None => TIMED_CHANGED.wait_until(earlier),
        }
    }
}

struct WorkInner {
    func: Box<dyn Fn() + Send + Sync>,
    state: SpinLock<WorkState>,
    idle: WaitQueue,
}

impl WorkInner {
    /// Run it, if the time it was queued as `turn` still stands.
    fn run(&self, turn: u64) {
        {
            let mut state = self.state.lock();
            // Cancelled meanwhile.
            if !state.pending || state.turn != turn {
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
        self.queue(system(), None)
    }

    /// The same on `queue` (`queue_work`).
    pub fn schedule_on(&self, queue: &'static Queue) -> bool {
        self.queue(queue, None)
    }

    /// Have it run once `delay` has passed (`schedule_delayed_work`): false
    /// if it is queued already, for whatever time, or disabled.
    pub fn schedule_after(&self, delay: Delta) -> bool {
        self.queue(system(), Some(crate::time::now() + delay.as_duration()))
    }

    /// Have it run once `delay` has passed from now, even if it is queued
    /// for another time (`mod_delayed_work`): whether it was. Nothing if it
    /// is disabled. Callable from an interrupt callback.
    pub fn reschedule_after(&self, delay: Delta) -> bool {
        // An item that is queued already finds that its turn is over.
        let pending = core::mem::replace(&mut self.inner.state.lock().pending, false);
        self.schedule_after(delay);
        pending
    }

    fn queue(&self, queue: &'static Queue, at: Option<Duration>) -> bool {
        let Some(lent) = &self.lent else {
            return false;
        };
        let turn = {
            let mut state = self.inner.state.lock();
            if state.pending || state.disabled > 0 {
                return false;
            }
            state.pending = true;
            state.turn += 1;
            state.turn
        };
        let work = Visit::to(lent);
        let queued = outside(|| {
            let item = Box::new(move || {
                work.visit(move |inner| inner.run(turn));
            });
            match at {
                Some(at) => push_at(at, item),
                None => queue.push(item),
            }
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
    fn a_queue_of_its_own_runs_items_in_order() {
        static QUEUE: Queue = Queue::new("test");
        let seen = Arc::new(SpinLock::__new(Vec::new()));
        let works: Vec<Work> = (0..3)
            .map(|number| {
                let seen = seen.clone();
                Work::new(move || seen.lock().push(number))
            })
            .collect();
        for work in works.iter().rev() {
            assert!(work.schedule_on(&QUEUE));
            assert!(!work.schedule_on(&QUEUE), "it is queued already");
        }
        assert!(works[1].disable());
        assert!(seen.lock().is_empty());
        assert_eq!(QUEUE.run_held(), 3);
        // The one taken back did not run.
        assert_eq!(*seen.lock(), [2, 0]);
        assert_eq!(QUEUE.run_held(), 0);
    }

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

    #[test]
    fn delayed_work_runs_when_its_time_has_come() {
        use crate::time::delay::fsleep;
        let runs = Arc::new(AtomicU32::new(0));
        let counted = runs.clone();
        let work = Work::new(move || {
            counted.fetch_add(1, Ordering::Relaxed);
        });
        let after = |millis| {
            fsleep(Delta::from_millis(millis));
            run_due_work();
            runs.load(Ordering::Relaxed)
        };
        assert!(work.schedule_after(Delta::from_millis(100)));
        // Queued already.
        assert!(!work.schedule_after(Delta::from_millis(1)));
        assert!(!work.schedule());
        assert_eq!(after(99), 0);
        assert_eq!(after(1), 1);
        assert_eq!(after(500), 1);

        // Cancelled and queued again: the first time does not count.
        assert!(work.schedule_after(Delta::from_millis(100)));
        assert!(work.disable_sync());
        assert!(!work.schedule_after(Delta::from_millis(1)));
        assert!(work.enable());
        assert!(work.schedule_after(Delta::from_millis(300)));
        assert_eq!(after(200), 1);
        assert_eq!(after(100), 2);

        // Moved, to a later time and to an earlier one: it runs once.
        assert!(!work.reschedule_after(Delta::from_millis(100)));
        assert!(work.reschedule_after(Delta::from_millis(300)));
        assert_eq!(after(200), 2);
        assert_eq!(after(100), 3);
        assert!(work.schedule_after(Delta::from_millis(300)));
        assert!(work.reschedule_after(Delta::from_millis(100)));
        assert_eq!(after(100), 4);
        assert_eq!(after(500), 4);

        // Not while it is disabled.
        assert!(work.schedule_after(Delta::from_millis(100)));
        assert!(work.disable());
        assert!(!work.reschedule_after(Delta::from_millis(100)));
        assert_eq!(after(500), 4);
        assert!(work.enable());
    }
}
