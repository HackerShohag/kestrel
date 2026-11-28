// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! File leases (`fcntl(F_SETLEASE)`), and breaking them.
//!
//! A lease belongs to an open file description. A read lease conflicts
//! with an open for writing and with a truncation; a write lease with any
//! open. Whoever does a conflicting `open` or `truncate` breaks it: the
//! holder gets a signal (`SIGIO`, or what `F_SETSIG` chose), and the call
//! waits until the holder has lowered the lease far enough (`F_SETLEASE`
//! with `F_UNLCK`, or `F_RDLCK` when only a reader came) or closed the
//! file. A holder that does nothing has its lease lowered after
//! [`BREAK_TIME`]. With `O_NONBLOCK` the call starts the break and fails
//! with `EWOULDBLOCK`. While a lease is being broken, `F_GETLEASE` says
//! what it has to become, as on Linux.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;

use kestrel_core::sync::SpinLock;
use kestrel_core::time;
use kestrel_sync::WaitQueue;
use kestrel_vfs::{Errno, Inode, Result};

use crate::family;
use crate::signal::SIGIO;

/// How long a holder has to give way (`/proc/sys/fs/lease-break-time`).
pub const BREAK_TIME: Duration = Duration::from_secs(45);

#[derive(Clone, Copy)]
struct Lease {
    /// The open file description's address.
    description: usize,
    write: bool,
    /// The process told when it is broken, and with which signal (0:
    /// `SIGIO`).
    holder: u32,
    signal: u8,
    /// Being broken: what it has to become (`None`: nothing, `Some(false)`:
    /// a read lease) and by when.
    breaking: Option<(Option<bool>, Duration)>,
}

/// Leases by inode (its address: every holder's description keeps the
/// inode alive, so the address stays its own while a lease exists).
static LEASES: SpinLock<BTreeMap<usize, Vec<Lease>>> = SpinLock::new(BTreeMap::new());
/// Leases there are, so that closing a file looks at the table only when
/// there is one.
static COUNT: AtomicUsize = AtomicUsize::new(0);
/// Woken when a lease is lowered or goes; `CHANGES` counts those times.
static CHANGED: WaitQueue = WaitQueue::new();
static CHANGES: AtomicU64 = AtomicU64::new(0);

fn changed() {
    CHANGES.fetch_add(1, Ordering::Release);
    CHANGED.wake_all();
}

fn key(inode: &Arc<dyn Inode>) -> usize {
    Arc::as_ptr(inode) as *const u8 as usize
}

/// The lease `description` has on `inode`, as `F_GETLEASE` says it: while
/// it is being broken, what it has to become.
pub fn get(inode: &Arc<dyn Inode>, description: usize) -> Option<bool> {
    let table = LEASES.lock();
    let lease = table
        .get(&key(inode))?
        .iter()
        .find(|lease| lease.description == description)?;
    match lease.breaking {
        Some((target, _)) => target,
        None => Some(lease.write),
    }
}

/// `F_SETLEASE`: give `description` a read or write lease on `inode`, or
/// take it away (`None`). Whether the file's opens allow the lease is the
/// caller's to check. During a break the lease can only be lowered to
/// what the breaker leaves, or further: `EAGAIN` otherwise.
pub fn set(
    inode: &Arc<dyn Inode>,
    description: usize,
    lease: Option<bool>,
    holder: u32,
    signal: u8,
) -> Result<()> {
    let mut table = LEASES.lock();
    let list = table.entry(key(inode)).or_default();
    let existing = list.iter().position(|old| old.description == description);
    let mut changed = false;
    match (existing, lease) {
        (Some(index), None) => {
            list.remove(index);
            COUNT.fetch_sub(1, Ordering::Relaxed);
            changed = true;
        }
        (Some(index), Some(write)) => {
            let old = &mut list[index];
            if let Some((target, _)) = old.breaking {
                if target.is_none() || write {
                    return Err(Errno::EAGAIN);
                }
                old.breaking = None;
                changed = true;
            }
            *old = Lease {
                write,
                holder,
                signal,
                ..*old
            };
        }
        (None, Some(write)) => {
            list.push(Lease {
                description,
                write,
                holder,
                signal,
                breaking: None,
            });
            COUNT.fetch_add(1, Ordering::Relaxed);
        }
        (None, None) => {}
    }
    if list.is_empty() {
        table.remove(&key(inode));
    }
    drop(table);
    if changed {
        self::changed();
    }
    Ok(())
}

/// The open file description at `description` is closed: its leases go.
pub fn release(description: usize) {
    if COUNT.load(Ordering::Relaxed) == 0 {
        return;
    }
    let mut removed = 0;
    LEASES.lock().retain(|_, list| {
        let before = list.len();
        list.retain(|lease| lease.description != description);
        removed += before - list.len();
        !list.is_empty()
    });
    if removed > 0 {
        COUNT.fetch_sub(removed, Ordering::Relaxed);
        changed();
    }
}

/// Whether the leases on the inode at `key` conflict with an open (or a
/// truncation, `write`) by `opener` (a description, or 0): after lowering
/// the ones whose time to give way is over, and starting a break of the
/// others, whose holders are returned to be told.
fn conflicts(key: usize, opener: usize, write: bool) -> (bool, Vec<(u32, u8)>) {
    let mut table = LEASES.lock();
    let Some(list) = table.get_mut(&key) else {
        return (false, Vec::new());
    };
    let now = time::now();
    let before = list.len();
    list.retain_mut(|lease| match lease.breaking {
        Some((target, deadline)) if now >= deadline => {
            lease.breaking = None;
            match target {
                Some(write) => {
                    lease.write = write;
                    true
                }
                None => false,
            }
        }
        _ => true,
    });
    let expired = before - list.len();
    let mut tell = Vec::new();
    let mut conflict = false;
    for lease in list
        .iter_mut()
        .filter(|lease| lease.description != opener && (lease.write || write))
    {
        conflict = true;
        if lease.breaking.is_none() {
            let target = (!write && lease.write).then_some(false);
            lease.breaking = Some((target, now + BREAK_TIME));
            tell.push((lease.holder, lease.signal));
        }
    }
    if list.is_empty() {
        table.remove(&key);
    }
    drop(table);
    if expired > 0 {
        COUNT.fetch_sub(expired, Ordering::Relaxed);
    }
    (conflict, tell)
}

/// An `open` of `inode` (writing if `write`) or a truncation (`write`) by
/// `opener` (the description doing it, or 0): break the leases it
/// conflicts with and wait until they are out of the way, or fail with
/// `EWOULDBLOCK` at once if `nonblocking`, or with `EINTR` on a signal.
pub fn break_for(
    inode: &Arc<dyn Inode>,
    opener: usize,
    write: bool,
    nonblocking: bool,
) -> Result<()> {
    if COUNT.load(Ordering::Relaxed) == 0 {
        return Ok(());
    }
    let key = key(inode);
    loop {
        let seen = CHANGES.load(Ordering::Acquire);
        let (conflict, tell) = conflicts(key, opener, write);
        for (holder, signal) in tell {
            if let Some(process) = family::find(holder) {
                process.send(if signal == 0 { SIGIO } else { signal });
            }
        }
        if !conflict {
            return Ok(());
        }
        if nonblocking {
            return Err(Errno::EAGAIN);
        }
        if family::interrupted() {
            return Err(Errno::EINTR);
        }
        // Woken by a holder that gives way; at the latest when the time
        // to give way is over, the next round lowers the lease.
        let _ = CHANGED.wait_until_timeout(Duration::from_millis(100), || {
            (CHANGES.load(Ordering::Acquire) != seen || family::interrupted()).then_some(())
        });
    }
}
