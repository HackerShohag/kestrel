// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `poll` and `ppoll`: wait until one of several files can be read or
//! written.
//!
//! Every file that can make a program wait calls [`notify`] or
//! [`notify_on`] when its readiness changes; a poll re-checks its files
//! then.
//!
//! A file that can make a program wait has a key ([`File::wait_key`]), and
//! a wait on such files is woken only by changes announced under their
//! keys, and by plain [`notify`]. So a file that changes for every packet
//! or byte announces under its key, and one that changes rarely may leave
//! it at `notify`. Waits on anything else (an epoll instance in a poll, a
//! condition that is not about files) are woken by every change.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;

use kestrel_core::sync::SpinLock;
use kestrel_core::task::{self, Task};
use kestrel_core::time;
use kestrel_sync::WaitQueue;
use kestrel_vfs::{Errno, Result};

use crate::family;
use crate::file::{File, FileTable};

/// A new wait key. Odd: sockets have even ones (`kestrel_net`). A pipe's is
/// its address, which one of these could equal after a very long time; then
/// somebody is woken for nothing, which is all that can happen.
pub fn new_key() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(1);
    NEXT.fetch_add(2, Ordering::Relaxed)
}

/// Waits that see every change.
static CHANGED: WaitQueue = WaitQueue::new();

/// Waits on keyed files: the tasks to wake for each key, each with the
/// number of times it is there (a poll may name a file twice).
static KEYED: SpinLock<BTreeMap<usize, Vec<Arc<Task>>>> = SpinLock::new(BTreeMap::new());

/// A file's readiness changed (or something any wait may be waiting for):
/// every wait looks again.
pub fn notify() {
    let tasks: Vec<Arc<Task>> = KEYED.lock().values().flatten().cloned().collect();
    for waiting in tasks {
        waiting.unpark();
    }
    CHANGED.wake_all();
}

/// The readiness of the file with wait key `key` changed: the waits on it
/// look again, and the waits that see every change.
pub fn notify_on(key: usize) {
    if key == 0 {
        return notify();
    }
    let tasks: Vec<Arc<Task>> = KEYED.lock().get(&key).cloned().unwrap_or_default();
    for waiting in tasks {
        waiting.unpark();
    }
    CHANGED.wake_all();
}

/// Wait until `condition` holds, re-checking it whenever a file's
/// readiness changes; give up after `timeout` if there is one.
pub fn wait_for_change(timeout: Option<Duration>, condition: impl FnMut() -> bool) {
    wait_on(&[0], timeout, condition);
}

/// [`wait_for_change`] for a condition about the files with wait keys
/// `keys` only: woken by changes of those files (and by plain
/// [`notify`]). A key of 0, or none at all, means every change counts.
pub fn wait_on(keys: &[usize], timeout: Option<Duration>, mut condition: impl FnMut() -> bool) {
    if keys.is_empty() || keys.contains(&0) {
        let mut check = || condition().then_some(());
        match timeout {
            None => CHANGED.wait_until(check),
            Some(timeout) => {
                let _ = CHANGED.wait_until_timeout(timeout, &mut check);
            }
        }
        return;
    }
    let me = Task::current();
    // Registered before the first look: a change between the look and
    // the park unparks the task, and the park then returns at once.
    {
        let mut keyed = KEYED.lock();
        for &key in keys {
            keyed.entry(key).or_default().push(me.clone());
        }
    }
    let end = timeout.map(|timeout| time::now().saturating_add(timeout));
    while !condition() {
        match end {
            None => task::park(),
            Some(end) => {
                let now = time::now();
                if now >= end {
                    break;
                }
                kestrel_sched::park_timeout(end - now);
            }
        }
    }
    let mut keyed = KEYED.lock();
    for &key in keys {
        if let Some(tasks) = keyed.get_mut(&key) {
            if let Some(at) = tasks.iter().position(|task| Arc::ptr_eq(task, &me)) {
                tasks.swap_remove(at);
            }
            if tasks.is_empty() {
                keyed.remove(&key);
            }
        }
    }
}

pub const POLLIN: u16 = 0x1;
pub const POLLPRI: u16 = 0x2;
pub const POLLOUT: u16 = 0x4;
pub const POLLERR: u16 = 0x8;
pub const POLLHUP: u16 = 0x10;
pub const POLLNVAL: u16 = 0x20;
/// The same as `POLLIN` and `POLLOUT` for the files there are so far.
const POLLRDNORM: u16 = 0x40;
const POLLWRNORM: u16 = 0x100;

/// One `struct pollfd`: what is asked of a descriptor, and what was found.
#[derive(Clone, Copy, Debug)]
pub struct PollFd {
    pub fd: i32,
    pub events: u16,
    pub revents: u16,
}

impl PollFd {
    pub const SIZE: usize = 8;

    pub fn from_bytes(bytes: &[u8]) -> PollFd {
        PollFd {
            fd: i32::from_le_bytes(bytes[..4].try_into().expect("4 bytes")),
            events: u16::from_le_bytes([bytes[4], bytes[5]]),
            revents: 0,
        }
    }

    pub fn to_bytes(self) -> [u8; Self::SIZE] {
        let mut out = [0; Self::SIZE];
        out[..4].copy_from_slice(&self.fd.to_le_bytes());
        out[4..6].copy_from_slice(&self.events.to_le_bytes());
        out[6..].copy_from_slice(&self.revents.to_le_bytes());
        out
    }
}

/// What `file` reports for `events`.
fn check(file: &dyn File, events: u16) -> u16 {
    let ready = file.readiness();
    let mut found = 0;
    if ready.readable {
        found |= events & (POLLIN | POLLRDNORM);
    }
    if ready.writable {
        found |= events & (POLLOUT | POLLWRNORM);
    }
    if ready.hangup {
        found |= POLLHUP;
    }
    found
}

/// Fill in `fds`' results, waiting up to `timeout` (for ever if `None`)
/// until one has something. How many have; `EINTR` if a signal came first.
pub fn poll(files: &FileTable, fds: &mut [PollFd], timeout: Option<Duration>) -> Result<usize> {
    let files = files.lock().clone();
    // The files are looked up once, as Linux does: closing one meanwhile
    // does not change what this poll waits for.
    let opened: Vec<Option<Arc<dyn File>>> = fds
        .iter()
        .map(|entry| {
            (entry.fd >= 0)
                .then(|| files.get(entry.fd as u64).ok())
                .flatten()
        })
        .collect();
    let mut scan = || {
        let mut count = 0;
        for (entry, file) in fds.iter_mut().zip(&opened) {
            entry.revents = match file {
                _ if entry.fd < 0 => 0,
                None => POLLNVAL,
                Some(file) => check(file.as_ref(), entry.events),
            };
            if entry.revents != 0 {
                count += 1;
            }
        }
        if count > 0 {
            return Some(Ok(count));
        }
        if family::interrupted() {
            return Some(Err(Errno::EINTR));
        }
        None
    };
    // A file that becomes ready by itself (a timer) says when; the wait
    // ends then too, and looks again.
    let deadline = opened
        .iter()
        .flatten()
        .filter_map(|file| file.deadline())
        .min();
    // What to wait on: every open file's key (a descriptor that is not
    // open has its answer already).
    let keys: Vec<usize> = opened
        .iter()
        .flatten()
        .map(|file| file.wait_key())
        .collect();
    let end = timeout.map(|timeout| time::now().saturating_add(timeout));
    loop {
        if let Some(result) = scan() {
            return result;
        }
        let now = time::now();
        if end.is_some_and(|end| now >= end) {
            return Ok(0);
        }
        let wake = [end, deadline.filter(|&deadline| deadline > now)]
            .into_iter()
            .flatten()
            .min();
        let mut found = None;
        wait_on(&keys, wake.map(|wake| wake - now), || {
            found = scan();
            found.is_some()
        });
        if let Some(result) = found {
            return result;
        }
    }
}
