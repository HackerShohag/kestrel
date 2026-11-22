// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Read-copy-update: readers that never wait, writers that replace.
//!
//! An [`Rcu<T>`] holds a value that many readers look at and that is
//! occasionally replaced as a whole. A reader takes an [`RcuGuard`] and
//! gets a plain reference: no lock, no shared write, nothing that makes
//! readers on different CPUs slow each other down. A writer publishes a new
//! value and frees the old one only when no reader can still be using it.
//!
//! "No reader can still be using it" is decided per CPU. A reader holds a
//! preemption guard, so from the moment it reads the pointer until it drops
//! its guard it stays on its CPU, is not switched out and cannot block.
//! Each CPU counts the moments at which it was seen with no such guard
//! held: every context switch, every pass through the idle task, every
//! interrupt that found the running task outside a guard. Once every CPU's
//! count has moved past the value it had after the new pointer was
//! published, every reader that could have seen the old pointer is done.
//! That wait is a grace period ([`synchronize`]).
//!
//! A writer that must not block hands what is to happen after a grace
//! period to [`call_rcu`]: a task of the core takes all callbacks queued
//! so far, waits one grace period for all of them and runs them.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ptr;
use core::sync::atomic::{AtomicPtr, AtomicU64, Ordering};

use crate::cpu;
use crate::sync::{Once, SpinLock};
use crate::task::{self, PreemptGuard, Task};

/// A read-side critical section. References obtained from [`Rcu::read`]
/// live at most as long as the guard they were read under.
///
/// The holder is not preempted and must not block; see [`PreemptGuard`].
pub struct RcuGuard {
    _preempt: PreemptGuard,
}

impl RcuGuard {
    /// Enter a read-side critical section.
    pub fn new() -> Self {
        Self {
            _preempt: PreemptGuard::new(),
        }
    }
}

impl Default for RcuGuard {
    fn default() -> Self {
        Self::new()
    }
}

/// Wait until every reader that was inside a critical section when this
/// function was called has left it.
///
/// Blocks the calling task (by yielding), so it must not be called from
/// interrupt context or inside a critical section; the latter would wait
/// for itself and is a fatal error.
pub fn synchronize() {
    assert!(
        !PreemptGuard::held(),
        "synchronize called inside a read-side critical section"
    );
    let cpus = cpu::count();
    let mut seen = [0u64; cpu::MAX_CPUS];
    for (index, slot) in seen.iter_mut().enumerate().take(cpus) {
        *slot = cpu::get(index).map_or(0, |cpu| cpu.quiescent.load(Ordering::SeqCst));
    }
    // The caller is outside every critical section (asserted above), so
    // the CPU it is on right now is quiescent. Without this a caller alone
    // on its CPU would wait for a switch or an interrupt that never comes.
    task::note_quiescent();
    let behind = |index: usize| {
        cpu::get(index).is_some_and(|cpu| {
            cpu.online.load(Ordering::Acquire)
                && cpu.quiescent.load(Ordering::SeqCst) == seen[index]
        })
    };
    let mut round = 0u32;
    loop {
        let mut waiting = false;
        for index in (0..cpus).filter(|&index| behind(index)) {
            waiting = true;
            // A CPU that is halted, or that runs one task without ever
            // switching, counts only when it takes an interrupt.
            if round.is_multiple_of(64) {
                cpu::kick(index);
            }
        }
        if !waiting {
            return;
        }
        round = round.wrapping_add(1);
        // The caller's own CPU counts by switching, if there is anything
        // to switch to, and otherwise by the interrupts it takes.
        task::yield_now();
        core::hint::spin_loop();
    }
}

/// What is to run after a grace period.
type Callback = Box<dyn FnOnce() + Send>;

/// Callbacks queued and not yet taken by the task that runs them.
static QUEUED: SpinLock<Vec<Callback>> = SpinLock::new(Vec::new());

/// The task that runs callbacks, once started.
static WORKER: Once<Option<Arc<Task>>> = Once::new();

/// Callbacks run since boot.
static DONE: AtomicU64 = AtomicU64::new(0);

/// Run `callback` once every reader that is inside a critical section
/// now has left it, without waiting for that here: on a task of the
/// core, after a grace period it shares with every other callback queued
/// meanwhile. The callback must not block for long, since the others
/// wait for it. May be called inside a critical section and with spin
/// locks held.
///
/// Returns `false`, and drops the callback unrun, if the task cannot be
/// started (out of memory).
pub fn call_rcu(callback: impl FnOnce() + Send + 'static) -> bool {
    queue(Box::new(callback)).is_ok()
}

/// [`call_rcu`], giving the callback back if it cannot be queued.
fn queue(callback: Callback) -> Result<(), Callback> {
    let worker = WORKER.call_once(|| Task::spawn("rcu callbacks", Box::new(()), run_callbacks));
    let Some(worker) = worker else {
        return Err(callback);
    };
    QUEUED.lock().push(callback);
    worker.unpark();
    Ok(())
}

/// How many callbacks have run since boot.
pub fn callbacks_done() -> u64 {
    DONE.load(Ordering::Acquire)
}

fn run_callbacks() {
    loop {
        let batch = core::mem::take(&mut *QUEUED.lock());
        if batch.is_empty() {
            task::park();
            continue;
        }
        // Readers that could see what these callbacks free were inside a
        // critical section when the callbacks were queued, so before now.
        synchronize();
        let count = batch.len() as u64;
        for callback in batch {
            callback();
        }
        DONE.fetch_add(count, Ordering::Release);
    }
}

/// A value that is read without locking and replaced as a whole.
pub struct Rcu<T> {
    /// Always points at a live `Box<T>` allocation.
    value: AtomicPtr<T>,
}

// SAFETY: readers on any CPU get `&T` (needs `T: Sync`), and a value
// created on one CPU may be dropped on another (needs `T: Send`).
unsafe impl<T: Send + Sync> Sync for Rcu<T> {}
// SAFETY: as above.
unsafe impl<T: Send + Sync> Send for Rcu<T> {}

impl<T> Rcu<T> {
    /// Create a cell holding `value`.
    pub fn new(value: T) -> Self {
        Self {
            value: AtomicPtr::new(Box::into_raw(Box::new(value))),
        }
    }

    /// The current value. The reference is valid for as long as `guard`
    /// lives, even if the value is replaced meanwhile.
    pub fn read<'guard>(&'guard self, _guard: &'guard RcuGuard) -> &'guard T {
        let value = self.value.load(Ordering::SeqCst);
        // SAFETY: the pointer came from `Box::into_raw` and the box is
        // freed only by `replace`, after a grace period that started after
        // this pointer was unpublished, or by `drop`, which needs exclusive
        // access. A grace period cannot end while `_guard` lives: the
        // guard's holder stays on its CPU, and that CPU's quiescent count
        // does not move while a guard is held on it.
        unsafe { &*value }
    }
}

impl<T: Send + Sync> Rcu<T> {
    /// Publish `value` and free the previous value once no reader can
    /// still hold a reference to it. Blocks for a grace period.
    pub fn replace(&self, value: T) {
        let new = Box::into_raw(Box::new(value));
        let old = self.value.swap(new, Ordering::SeqCst);
        // Readers that start from here on see `new`. Those that may hold
        // `old` are inside a critical section right now.
        synchronize();
        // SAFETY: `old` came from `Box::into_raw`, was unpublished by the
        // swap, so exactly this call owns it, and the grace period has
        // ended every critical section that could have read it.
        drop(unsafe { Box::from_raw(old) });
    }
}

impl<T: Send + Sync + 'static> Rcu<T> {
    /// Publish `value` without waiting: the previous value is freed after
    /// a grace period, by [`call_rcu`]. If no callback can be queued (out
    /// of memory), waits for the grace period here as `replace` does.
    pub fn replace_deferred(&self, value: T) {
        let new = Box::into_raw(Box::new(value));
        let old = self.value.swap(new, Ordering::SeqCst);
        /// The unpublished value, as something that may move to another
        /// CPU.
        struct Old<T>(*mut T);
        // SAFETY: the pointer is the only owner of a `T`, which is `Send`.
        unsafe impl<T: Send> Send for Old<T> {}
        let old = Old(old);
        let free = move || {
            let old = old;
            // SAFETY: `old.0` came from `Box::into_raw` and was
            // unpublished by the swap, so this closure owns it; it runs
            // after a grace period that began after the swap.
            drop(unsafe { Box::from_raw(old.0) });
        };
        if let Err(free) = queue(Box::new(free)) {
            synchronize();
            free();
        }
    }
}

impl<T> Drop for Rcu<T> {
    fn drop(&mut self) {
        let value = *self.value.get_mut();
        // SAFETY: `&mut self` means no reader exists (their references
        // borrow the cell), and the pointer is the live box.
        drop(unsafe { Box::from_raw(value) });
        *self.value.get_mut() = ptr::null_mut();
    }
}
