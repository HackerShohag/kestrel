// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Spin lock that masks interrupts while held.

use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::ops::{Deref, DerefMut};
use core::sync::atomic::{AtomicBool, Ordering};

use super::irq::{self, IrqState};

/// A spin lock for short critical sections.
///
/// Interrupts are disabled on the local CPU for as long as the guard lives, so
/// the lock may be taken from interrupt handlers without self-deadlock.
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

impl<T: ?Sized> SpinLock<T> {
    /// Acquire the lock, spinning until it is free.
    pub fn lock(&self) -> SpinLockGuard<'_, T> {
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
        #[cfg(target_os = "none")]
        super::lockdep::spin_acquired(&self.class);
        SpinLockGuard {
            lock: self,
            irq,
            _not_send: PhantomData,
        }
    }

    /// Acquire the lock only if it is free right now.
    pub fn try_lock(&self) -> Option<SpinLockGuard<'_, T>> {
        let irq = irq::disable_save();
        if self
            .locked
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            #[cfg(target_os = "none")]
            super::lockdep::spin_acquired(&self.class);
            Some(SpinLockGuard {
                lock: self,
                irq,
                _not_send: PhantomData,
            })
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
/// lock and restores the interrupt state.
pub struct SpinLockGuard<'a, T: ?Sized> {
    lock: &'a SpinLock<T>,
    irq: IrqState,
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
        irq::restore(self.irq);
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
