// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `futex`: waiting on a word of a process's memory, what threads build
//! their locks, condition variables and `pthread_join` on.
//!
//! A waiter is keyed by its process's memory and the word's address, so
//! the threads of a process meet and other processes do not. A wait reads
//! the word and queues itself under the table's lock, and a wake takes
//! that lock too: a wake between a waiter's check and its sleep cannot be
//! lost.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;

use kestrel_core::sync::{Mutex, SpinLock};
use kestrel_core::task::{self, Task};
use kestrel_core::time;
use kestrel_vfs::{Errno, Result};

use crate::family;
use crate::process::Group;

/// The process (its memory, by address) and the word's address; or, for a
/// word in shared memory, `SHARED` and where the word is in physical
/// memory, so that every process that maps it meets there.
type Key = (usize, u64);

const SHARED: usize = usize::MAX;

struct Waiter {
    task: Arc<Task>,
    woken: AtomicBool,
    bitset: u32,
    /// Where it waits now: a requeue moves it.
    key: SpinLock<Key>,
}

/// A sleeping lock: a wait reads the word under it, and reading a
/// process's memory takes its (sleeping) lock and may read a file.
static WAITERS: Mutex<BTreeMap<Key, VecDeque<Arc<Waiter>>>> = Mutex::new(BTreeMap::new());

fn key(group: &Group, address: u64) -> Key {
    // Private words by the memory they are in, which processes sharing
    // it (CLONE_VM) share.
    let memory = group.memory();
    let frame = memory.lock().shared_frame(address);
    match frame {
        Some(physical) => (SHARED, physical),
        None => (Arc::as_ptr(&memory) as *const u8 as usize, address),
    }
}

fn remove(waiter: &Arc<Waiter>) {
    let mut table = WAITERS.lock();
    let key = *waiter.key.lock();
    if let Some(queue) = table.get_mut(&key) {
        queue.retain(|other| !Arc::ptr_eq(other, waiter));
        if queue.is_empty() {
            table.remove(&key);
        }
    }
}

/// `FUTEX_WAIT`: sleep while the word at `address` is `expected`, until
/// woken (with a bit of `bitset`), a signal, or `deadline` (`time::now`).
pub fn wait(
    group: &Group,
    address: u64,
    expected: u32,
    deadline: Option<Duration>,
    bitset: u32,
) -> Result<()> {
    if !address.is_multiple_of(4) || bitset == 0 {
        return Err(Errno::EINVAL);
    }
    let key = key(group, address);
    let me = Arc::new(Waiter {
        task: Task::current(),
        woken: AtomicBool::new(false),
        bitset,
        key: SpinLock::new(key),
    });
    {
        let mut table = WAITERS.lock();
        let mut word = [0u8; 4];
        group.memory().lock().read(address, &mut word)?;
        if u32::from_le_bytes(word) != expected {
            return Err(Errno::EAGAIN);
        }
        table.entry(key).or_default().push_back(me.clone());
    }
    loop {
        if me.woken.load(Ordering::Acquire) {
            return Ok(());
        }
        if family::interrupted() {
            remove(&me);
            return if me.woken.load(Ordering::Acquire) {
                Ok(())
            } else {
                Err(Errno::EINTR)
            };
        }
        match deadline {
            Some(deadline) => {
                let now = time::now();
                if now >= deadline {
                    remove(&me);
                    return if me.woken.load(Ordering::Acquire) {
                        Ok(())
                    } else {
                        Err(Errno::ETIMEDOUT)
                    };
                }
                kestrel_sched::park_timeout(deadline - now);
            }
            None => task::park(),
        }
    }
}

/// `FUTEX_WAKE`: wake up to `count` waiters on `address` whose bitset
/// meets `bitset`. Returns how many.
pub fn wake(group: &Group, address: u64, count: u32, bitset: u32) -> u32 {
    let key = key(group, address);
    let mut table = WAITERS.lock();
    let Some(queue) = table.get_mut(&key) else {
        return 0;
    };
    let mut woken = 0;
    queue.retain(|waiter| {
        if woken < count && waiter.bitset & bitset != 0 {
            waiter.woken.store(true, Ordering::Release);
            waiter.task.unpark();
            woken += 1;
            false
        } else {
            true
        }
    });
    if queue.is_empty() {
        table.remove(&key);
    }
    woken
}

/// `FUTEX_REQUEUE` and `FUTEX_CMP_REQUEUE` (with `expected`): wake up to
/// `count` waiters on `from`, and move up to `moved` of the rest to `to`.
/// Returns how many were woken, and with `expected` moved too.
pub fn requeue(
    group: &Group,
    from: u64,
    to: u64,
    count: u32,
    moved: u32,
    expected: Option<u32>,
) -> Result<u32> {
    if !from.is_multiple_of(4) || !to.is_multiple_of(4) {
        return Err(Errno::EINVAL);
    }
    let (from_key, to_key) = (key(group, from), key(group, to));
    let mut table = WAITERS.lock();
    if let Some(expected) = expected {
        let mut word = [0u8; 4];
        group.memory().lock().read(from, &mut word)?;
        if u32::from_le_bytes(word) != expected {
            return Err(Errno::EAGAIN);
        }
    }
    let mut queue = table.remove(&from_key).unwrap_or_default();
    let mut woken = 0;
    while woken < count {
        let Some(waiter) = queue.pop_front() else {
            break;
        };
        waiter.woken.store(true, Ordering::Release);
        waiter.task.unpark();
        woken += 1;
    }
    let mut requeued = 0;
    while requeued < moved {
        let Some(waiter) = queue.pop_front() else {
            break;
        };
        *waiter.key.lock() = to_key;
        table.entry(to_key).or_default().push_back(waiter);
        requeued += 1;
    }
    if !queue.is_empty() {
        table.insert(from_key, queue);
    }
    Ok(if expected.is_some() {
        woken + requeued
    } else {
        woken
    })
}
