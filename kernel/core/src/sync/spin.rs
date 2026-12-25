// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Spin lock that masks interrupts while held.
//!
//! One that lives in a domain's heap (`mm::DomainHeap`) masks only
//! preemption. The reason is recovery: a panic with interrupts masked is
//! fatal, because the section it cuts short may belong to the kernel. A lock
//! in a domain's heap guards that domain's data and nothing else, and both
//! go when the domain does, so a call may be abandoned in the middle of
//! such a section: the lock stays taken, and nobody sees the data again.

use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::mem::ManuallyDrop;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, Ordering};

use super::irq::{self, IrqState};

/// A spin lock for short critical sections.
///
/// Interrupts are disabled on the local CPU for as long as the guard lives, so
/// the lock may be taken from interrupt handlers without self-deadlock. The
/// exception is a lock in a domain's heap: it disables preemption only, and
/// must not be taken by interrupt handlers (domains have none: their
/// interrupts are handled by tasks).
pub struct SpinLock<T: ?Sized> {
    locked: AtomicBool,
    /// Where the lock was created, for the lock-order checker.
    #[cfg(target_os = "none")]
    class: super::lockdep::LockClass,
    value: UnsafeCell<T>,
}

// SAFETY: the lock hands out access to `T` from one thread at a time, so
// sharing the lock needs no more than `T: Send`.
unsafe impl<T: ?Sized + Send> Send for SpinLock<T> {}
// SAFETY: as above.
unsafe impl<T: ?Sized + Send> Sync for SpinLock<T> {}

impl<T> SpinLock<T> {
    /// Create an unlocked lock.
    #[track_caller]
    pub const fn new(value: T) -> Self {
        Self {
            locked: AtomicBool::new(false),
            #[cfg(target_os = "none")]
            class: super::lockdep::LockClass::new(),
            value: UnsafeCell::new(value),
        }
    }

    /// Consume the lock and return the value.
    pub fn into_inner(self) -> T {
        self.value.into_inner()
    }
}

/// What keeps the holder of a lock on its CPU.
enum Hold {
    /// Interrupts are masked; how they were before.
    Interrupts(IrqState),
    /// Preemption is off: the lock is in a domain's heap.
    #[cfg(target_os = "none")]
    Preemption(#[allow(dead_code)] crate::task::SectionGuard),
}

impl<T: ?Sized> SpinLock<T> {
    /// Whether the lock is in a domain's heap.
    #[cfg(target_os = "none")]
    fn in_domain(&self) -> bool {
        crate::mm::domain_heap::contains(core::ptr::from_ref(&self.locked).cast_mut().cast())
    }

    fn guard(&self, hold: Hold) -> SpinLockGuard<'_, T> {
        #[cfg(target_os = "none")]
        super::lockdep::spin_acquired(&self.class);
        SpinLockGuard {
            lock: self,
            hold: ManuallyDrop::new(hold),
            _not_send: PhantomData,
        }
    }

    fn take(&self) -> bool {
        self.locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }

    /// Acquire a lock in a domain's heap. While it is taken this spins with
    /// preemption on: the holder may have been abandoned, and then the only
    /// way out is that this call is stopped as well.
    #[cfg(target_os = "none")]
    fn lock_in_domain(&self) -> SpinLockGuard<'_, T> {
        loop {
            let section = crate::task::SectionGuard::new();
            if self.take() {
                return self.guard(Hold::Preemption(section));
            }
            drop(section);
            while self.locked.load(Ordering::Relaxed) {
                // The caller may have interrupts masked for its own reasons.
                crate::mm::vm::serve_flush_while_spinning();
                core::hint::spin_loop();
            }
        }
    }

    /// Acquire the lock, spinning until it is free.
    pub fn lock(&self) -> SpinLockGuard<'_, T> {
        #[cfg(target_os = "none")]
        if self.in_domain() {
            return self.lock_in_domain();
        }
        let irq = irq::disable_save();
        while self
            .locked
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            while self.locked.load(Ordering::Relaxed) {
                // The holder may be waiting for this CPU to flush its
                // translation cache, and interrupts are masked here.
                #[cfg(target_os = "none")]
                crate::mm::vm::serve_flush_while_spinning();
                core::hint::spin_loop();
            }
        }
        self.guard(Hold::Interrupts(irq))
    }

    /// Acquire the lock only if it is free right now.
    pub fn try_lock(&self) -> Option<SpinLockGuard<'_, T>> {
        #[cfg(target_os = "none")]
        if self.in_domain() {
            let section = crate::task::SectionGuard::new();
            return self.take().then(|| self.guard(Hold::Preemption(section)));
        }
        let irq = irq::disable_save();
        if self.take() {
            Some(self.guard(Hold::Interrupts(irq)))
        } else {
            irq::restore(irq);
            None
        }
    }

    /// Access the value through an exclusive reference, without locking.
    pub fn get_mut(&mut self) -> &mut T {
        self.value.get_mut()
    }
}

/// Exclusive access to the value of a [`SpinLock`]. Dropping it releases the
/// lock and restores the interrupt (or preemption) state.
pub struct SpinLockGuard<'a, T: ?Sized> {
    lock: &'a SpinLock<T>,
    hold: ManuallyDrop<Hold>,
    // The saved interrupt state belongs to the CPU that took the lock.
    _not_send: PhantomData<*mut ()>,
}

// SAFETY: sharing a guard only shares `&T`.
unsafe impl<T: ?Sized + Sync> Sync for SpinLockGuard<'_, T> {}

impl<T: ?Sized> Deref for SpinLockGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: the guard proves the lock is held.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T: ?Sized> DerefMut for SpinLockGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the guard proves the lock is held, and it is borrowed mutably.
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T: ?Sized> Drop for SpinLockGuard<'_, T> {
    fn drop(&mut self) {
        #[cfg(target_os = "none")]
        super::lockdep::spin_released(&self.lock.class);
        self.lock.locked.store(false, Ordering::Release);
        // SAFETY: the guard is being dropped, so this is the only time the
        // hold is taken out.
        match unsafe { ManuallyDrop::take(&mut self.hold) } {
            Hold::Interrupts(irq) => irq::restore(irq),
            #[cfg(target_os = "none")]
            Hold::Preemption(section) => drop(section),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn exclusive_under_contention() {
        let lock = Arc::new(SpinLock::new(0u64));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let lock = lock.clone();
                std::thread::spawn(move || {
                    for _ in 0..10_000 {
                        *lock.lock() += 1;
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(*lock.lock(), 40_000);
    }

    #[test]
    fn try_lock_fails_while_held() {
        let lock = SpinLock::new(());
        let guard = lock.lock();
        assert!(lock.try_lock().is_none());
        drop(guard);
        assert!(lock.try_lock().is_some());
    }
}
