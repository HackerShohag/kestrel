// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Locks that block the calling task instead of spinning.
//!
//! These are for critical sections that may be long or may themselves
//! block. They must not be taken from interrupt context or while a spin
//! lock is held, because waiting means switching to another task.
//!
//! Waiting is built on `park`/`unpark`, which may wake a task spuriously, so
//! every wait re-checks its condition. A waiter that got the lock without
//! being woken (or gave up) removes its queue entry; otherwise a later
//! wake-up would be spent on a task that is not waiting.

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::ops::{Deref, DerefMut};

use super::SpinLock;
use super::lockdep::{self, LockClass};
use crate::task::{self, Task};

type Waiters = VecDeque<Arc<Task>>;

fn remove_waiter(waiters: &mut Waiters, task: &Arc<Task>) {
    waiters.retain(|waiter| !Arc::ptr_eq(waiter, task));
}

/// Wake every task in `waiters`. Call after releasing the state lock.
fn wake_all(waiters: Waiters) {
    for waiter in waiters {
        waiter.unpark();
    }
}

struct MutexState {
    locked: bool,
    waiters: Waiters,
}

/// A mutual-exclusion lock that blocks waiting tasks.
pub struct Mutex<T: ?Sized> {
    state: SpinLock<MutexState>,
    /// Where the mutex was created, for the lock-order checker.
    class: LockClass,
    value: UnsafeCell<T>,
}

/// The internal state lock of every mutex. Built in a function of its own
/// so that all of them share one lock class, distinct from the class of
/// the mutex they belong to.
const fn mutex_state() -> SpinLock<MutexState> {
    SpinLock::new(MutexState {
        locked: false,
        waiters: VecDeque::new(),
    })
}

// SAFETY: the lock gives access to `T` to one task at a time, so sharing
// the lock needs no more than `T: Send`.
unsafe impl<T: ?Sized + Send> Send for Mutex<T> {}
// SAFETY: as above.
unsafe impl<T: ?Sized + Send> Sync for Mutex<T> {}

impl<T> Mutex<T> {
    /// Create an unlocked mutex.
    #[track_caller]
    pub const fn new(value: T) -> Self {
        Self {
            state: mutex_state(),
            class: LockClass::new(),
            value: UnsafeCell::new(value),
        }
    }

    /// Consume the mutex and return the value.
    pub fn into_inner(self) -> T {
        self.value.into_inner()
    }
}

impl<T: ?Sized> Mutex<T> {
    /// Acquire the mutex, blocking the calling task until it is free.
    pub fn lock(&self) -> MutexGuard<'_, T> {
        let mut me: Option<Arc<Task>> = None;
        loop {
            {
                let mut state = self.state.lock();
                if let Some(me) = &me {
                    remove_waiter(&mut state.waiters, me);
                }
                if !state.locked {
                    state.locked = true;
                    drop(state);
                    lockdep::blocking_acquired(&self.class, true);
                    return MutexGuard {
                        mutex: self,
                        _not_send: PhantomData,
                    };
                }
                let me = me.get_or_insert_with(Task::current);
                state.waiters.push_back(me.clone());
            }
            task::park();
        }
    }

    /// Acquire the mutex only if it is free right now.
    pub fn try_lock(&self) -> Option<MutexGuard<'_, T>> {
        let mut state = self.state.lock();
        if state.locked {
            return None;
        }
        state.locked = true;
        drop(state);
        lockdep::blocking_acquired(&self.class, false);
        Some(MutexGuard {
            mutex: self,
            _not_send: PhantomData,
        })
    }

    /// Access the value through an exclusive reference, without locking.
    pub fn get_mut(&mut self) -> &mut T {
        self.value.get_mut()
    }
}

/// Exclusive access to the value of a [`Mutex`]. Dropping it releases the
/// mutex.
pub struct MutexGuard<'a, T: ?Sized> {
    mutex: &'a Mutex<T>,
    _not_send: PhantomData<*mut ()>,
}

// SAFETY: sharing a guard only shares `&T`.
unsafe impl<T: ?Sized + Sync> Sync for MutexGuard<'_, T> {}

impl<'a, T: ?Sized> MutexGuard<'a, T> {
    /// The mutex this guard belongs to. Condition variables use it to take
    /// the mutex again after waiting.
    pub fn mutex(guard: &Self) -> &'a Mutex<T> {
        guard.mutex
    }
}

impl<T: ?Sized> Deref for MutexGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: the guard proves the mutex is held by its owner.
        unsafe { &*self.mutex.value.get() }
    }
}

impl<T: ?Sized> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the guard proves the mutex is held, and it is borrowed
        // mutably.
        unsafe { &mut *self.mutex.value.get() }
    }
}

impl<T: ?Sized> Drop for MutexGuard<'_, T> {
    fn drop(&mut self) {
        lockdep::blocking_released(&self.mutex.class);
        let next = {
            let mut state = self.mutex.state.lock();
            state.locked = false;
            state.waiters.pop_front()
        };
        if let Some(next) = next {
            next.unpark();
        }
    }
}

struct RwState {
    readers: usize,
    writer: bool,
    /// Writers that want the lock; while there are any, new readers wait,
    /// so that a stream of readers cannot starve a writer.
    writers_waiting: usize,
    waiters: Waiters,
}

/// A lock that admits either any number of readers or one writer, and
/// blocks waiting tasks.
pub struct RwLock<T: ?Sized> {
    state: SpinLock<RwState>,
    /// Where the lock was created, for the lock-order checker.
    class: LockClass,
    value: UnsafeCell<T>,
}

/// The internal state lock of every read-write lock; see `mutex_state`.
const fn rw_state() -> SpinLock<RwState> {
    SpinLock::new(RwState {
        readers: 0,
        writer: false,
        writers_waiting: 0,
        waiters: VecDeque::new(),
    })
}

// SAFETY: a writer gets `&mut T` (needs `T: Send`), readers on several CPUs
// share `&T` (needs `T: Sync`).
unsafe impl<T: ?Sized + Send> Send for RwLock<T> {}
// SAFETY: as above.
unsafe impl<T: ?Sized + Send + Sync> Sync for RwLock<T> {}

impl<T> RwLock<T> {
    /// Create an unlocked lock.
    #[track_caller]
    pub const fn new(value: T) -> Self {
        Self {
            state: rw_state(),
            class: LockClass::new(),
            value: UnsafeCell::new(value),
        }
    }

    /// Consume the lock and return the value.
    pub fn into_inner(self) -> T {
        self.value.into_inner()
    }
}

impl<T: ?Sized> RwLock<T> {
    /// Acquire shared access, blocking while a writer holds or wants the
    /// lock.
    pub fn read(&self) -> RwLockReadGuard<'_, T> {
        let mut me: Option<Arc<Task>> = None;
        loop {
            {
                let mut state = self.state.lock();
                if let Some(me) = &me {
                    remove_waiter(&mut state.waiters, me);
                }
                if !state.writer && state.writers_waiting == 0 {
                    state.readers += 1;
                    drop(state);
                    lockdep::blocking_acquired(&self.class, true);
                    return RwLockReadGuard {
                        lock: self,
                        _not_send: PhantomData,
                    };
                }
                let me = me.get_or_insert_with(Task::current);
                state.waiters.push_back(me.clone());
            }
            task::park();
        }
    }

    /// Acquire exclusive access, blocking until all readers and any writer
    /// are gone.
    pub fn write(&self) -> RwLockWriteGuard<'_, T> {
        let me = Task::current();
        self.state.lock().writers_waiting += 1;
        loop {
            {
                let mut state = self.state.lock();
                remove_waiter(&mut state.waiters, &me);
                if !state.writer && state.readers == 0 {
                    state.writer = true;
                    state.writers_waiting -= 1;
                    drop(state);
                    lockdep::blocking_acquired(&self.class, true);
                    return RwLockWriteGuard {
                        lock: self,
                        _not_send: PhantomData,
                    };
                }
                state.waiters.push_back(me.clone());
            }
            task::park();
        }
    }

    /// Access the value through an exclusive reference, without locking.
    pub fn get_mut(&mut self) -> &mut T {
        self.value.get_mut()
    }
}

/// Shared access to the value of an [`RwLock`].
pub struct RwLockReadGuard<'a, T: ?Sized> {
    lock: &'a RwLock<T>,
    _not_send: PhantomData<*mut ()>,
}

// SAFETY: sharing a guard only shares `&T`.
unsafe impl<T: ?Sized + Sync> Sync for RwLockReadGuard<'_, T> {}

impl<T: ?Sized> Deref for RwLockReadGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: the guard counts as a reader, so no writer exists.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T: ?Sized> Drop for RwLockReadGuard<'_, T> {
    fn drop(&mut self) {
        lockdep::blocking_released(&self.lock.class);
        let waiters = {
            let mut state = self.lock.state.lock();
            state.readers -= 1;
            if state.readers == 0 {
                core::mem::take(&mut state.waiters)
            } else {
                VecDeque::new()
            }
        };
        wake_all(waiters);
    }
}

/// Exclusive access to the value of an [`RwLock`].
pub struct RwLockWriteGuard<'a, T: ?Sized> {
    lock: &'a RwLock<T>,
    _not_send: PhantomData<*mut ()>,
}

// SAFETY: sharing a guard only shares `&T`.
unsafe impl<T: ?Sized + Sync> Sync for RwLockWriteGuard<'_, T> {}

impl<T: ?Sized> Deref for RwLockWriteGuard<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: the guard is the writer; nobody else has access.
        unsafe { &*self.lock.value.get() }
    }
}

impl<T: ?Sized> DerefMut for RwLockWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        // SAFETY: the guard is the writer and is borrowed mutably.
        unsafe { &mut *self.lock.value.get() }
    }
}

impl<T: ?Sized> Drop for RwLockWriteGuard<'_, T> {
    fn drop(&mut self) {
        lockdep::blocking_released(&self.lock.class);
        let waiters = {
            let mut state = self.lock.state.lock();
            state.writer = false;
            core::mem::take(&mut state.waiters)
        };
        wake_all(waiters);
    }
}
