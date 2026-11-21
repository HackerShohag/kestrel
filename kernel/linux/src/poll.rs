// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `poll` and `ppoll`: wait until one of several files can be read or
//! written.
//!
//! Every file that can make a program wait (pipes, the terminal) calls
//! [`notify`] when its readiness changes; a poll re-checks its files then.
//! One queue for all of them is simple and wakes pollers more often than
//! needed; `epoll` (milestone 4.9) will want waits per file.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::time::Duration;

use kestrel_core::sync::SpinLock;
use kestrel_core::time;
use kestrel_sync::WaitQueue;
use kestrel_vfs::{Errno, Result};

use crate::family;
use crate::file::{File, Files};

static CHANGED: WaitQueue = WaitQueue::new();

/// A file's readiness changed.
pub fn notify() {
    CHANGED.wake_all();
}

/// Wait until `condition` holds, re-checking it whenever a file's
/// readiness changes; give up after `timeout` if there is one.
pub fn wait_for_change(timeout: Option<Duration>, mut condition: impl FnMut() -> bool) {
    let mut check = || condition().then_some(());
    match timeout {
        None => CHANGED.wait_until(check),
        Some(timeout) => {
            let _ = CHANGED.wait_until_timeout(timeout, &mut check);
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
pub fn poll(
    files: &SpinLock<Files>,
    fds: &mut [PollFd],
    timeout: Option<Duration>,
) -> Result<usize> {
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
        let found = match wake {
            None => Some(CHANGED.wait_until(&mut scan)),
            Some(wake) => CHANGED.wait_until_timeout(wake - now, &mut scan),
        };
        if let Some(result) = found {
            return result;
        }
    }
}
