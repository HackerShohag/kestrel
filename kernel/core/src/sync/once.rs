// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! A cell that is written once and read many times.

use core::cell::UnsafeCell;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicU8, Ordering};

const EMPTY: u8 = 0;
const RUNNING: u8 = 1;
const READY: u8 = 2;

/// A value initialised at most once, usable in a `static`.
pub struct Once<T> {
    state: AtomicU8,
    value: UnsafeCell<MaybeUninit<T>>,
}

// SAFETY: the value is written by exactly one caller before `READY` is
// published and is only read through shared references afterwards.
unsafe impl<T: Send + Sync> Sync for Once<T> {}
// SAFETY: moving the cell moves the value.
unsafe impl<T: Send> Send for Once<T> {}

impl<T> Once<T> {
    /// Create an empty cell.
    pub const fn new() -> Self {
        Self {
            state: AtomicU8::new(EMPTY),
            value: UnsafeCell::new(MaybeUninit::uninit()),
        }
    }

    /// Initialise the cell with `init` if it is empty, then return the value.
    /// Concurrent callers wait for the one that runs `init`.
    pub fn call_once(&self, init: impl FnOnce() -> T) -> &T {
        let mut init = Some(init);
        loop {
            match self
                .state
                .compare_exchange(EMPTY, RUNNING, Ordering::Acquire, Ordering::Acquire)
            {
                Ok(_) => {
                    let value = (init.take().expect("init runs once"))();
                    // SAFETY: the `RUNNING` state gives this caller exclusive
                    // access to the slot, and nobody reads it before `READY`.
                    unsafe { (*self.value.get()).write(value) };
                    self.state.store(READY, Ordering::Release);
                    break;
                }
                Err(READY) => break,
                Err(_) => core::hint::spin_loop(),
            }
        }
        // SAFETY: the state is `READY`, so the slot holds a value.
        unsafe { (*self.value.get()).assume_init_ref() }
    }

    /// The value, if the cell has been initialised.
    pub fn get(&self) -> Option<&T> {
        if self.state.load(Ordering::Acquire) == READY {
            // SAFETY: `READY` is only stored after the slot was written.
            Some(unsafe { (*self.value.get()).assume_init_ref() })
        } else {
            None
        }
    }
}

impl<T> Default for Once<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> Drop for Once<T> {
    fn drop(&mut self) {
        if *self.state.get_mut() == READY {
            // SAFETY: `READY` means the slot holds a value that nothing else
            // can reach while we have `&mut self`.
            unsafe { self.value.get_mut().assume_init_drop() };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initialises_once() {
        let cell = Once::new();
        assert!(cell.get().is_none());
        assert_eq!(*cell.call_once(|| 7), 7);
        assert_eq!(*cell.call_once(|| 9), 7);
        assert_eq!(cell.get(), Some(&7));
    }
}
