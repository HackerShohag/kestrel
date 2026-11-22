// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Record locks: `fcntl`'s `F_GETLK`, `F_SETLK` and `F_SETLKW`, and their
//! open file description forms (`F_OFD_*`).
//!
//! A lock is a byte range of a file, read (shared) or write (exclusive),
//! owned by a process (POSIX locks) or by an open file description (OFD
//! locks). Locks of one owner never conflict with each other: setting a
//! range replaces what the owner had there, splitting locks as needed.
//! A process's locks on a file go when it closes any descriptor of that
//! file and when it ends; a description's when the description goes.
//! A wait for a lock that would close a cycle of owners waiting on each
//! other fails with `EDEADLK`.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use kestrel_core::sync::SpinLock;
use kestrel_sync::WaitQueue;
use kestrel_vfs::{Errno, Result};

use crate::family;

/// A file, by its file system and inode.
pub type FileKey = (u64, u64);

/// Who holds a lock.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Owner {
    Process(u32),
    /// An open file description, by where it is in memory.
    Description(usize),
}

/// One lock: `start..end` (`end` `u64::MAX` for "to the end, wherever that
/// is").
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Lock {
    pub owner: Owner,
    pub start: u64,
    pub end: u64,
    pub write: bool,
}

impl Lock {
    fn overlaps(&self, start: u64, end: u64) -> bool {
        self.start < end && start < self.end
    }
}

struct Table {
    files: BTreeMap<FileKey, Vec<Lock>>,
    /// Who each waiting owner waits for, to find deadlocks.
    waiting: BTreeMap<Owner, Owner>,
}

static LOCKS: SpinLock<Table> = SpinLock::new(Table {
    files: BTreeMap::new(),
    waiting: BTreeMap::new(),
});
static CHANGED: WaitQueue = WaitQueue::new();

/// A lock of another owner that `owner` taking `start..end` (for writing
/// with `write`) would conflict with.
fn find_conflict(
    table: &Table,
    file: FileKey,
    owner: Owner,
    start: u64,
    end: u64,
    write: bool,
) -> Option<Lock> {
    // The one that starts first, as Linux's sorted lists give it.
    table
        .files
        .get(&file)?
        .iter()
        .copied()
        .filter(|lock| lock.owner != owner && lock.overlaps(start, end) && (write || lock.write))
        .min_by_key(|lock| lock.start)
}

/// `F_GETLK`: what stands in the way, if anything.
pub fn conflict(file: FileKey, owner: Owner, start: u64, end: u64, write: bool) -> Option<Lock> {
    find_conflict(&LOCKS.lock(), file, owner, start, end, write)
}

/// Replace what `owner` holds in `start..end` with `lock` (`None`: unlock).
fn apply(
    table: &mut Table,
    file: FileKey,
    owner: Owner,
    start: u64,
    end: u64,
    write: Option<bool>,
) {
    let locks = table.files.entry(file).or_default();
    let mut kept = Vec::with_capacity(locks.len() + 2);
    for lock in locks.drain(..) {
        if lock.owner != owner || !lock.overlaps(start, end) {
            kept.push(lock);
            continue;
        }
        // The parts outside the range stay.
        if lock.start < start {
            kept.push(Lock { end: start, ..lock });
        }
        if lock.end > end {
            kept.push(Lock { start: end, ..lock });
        }
    }
    if let Some(write) = write {
        kept.push(Lock {
            owner,
            start,
            end,
            write,
        });
    }
    if kept.is_empty() {
        table.files.remove(&file);
    } else {
        *locks = kept;
    }
}

/// Whether `owner` waiting for `holder` closes a cycle.
fn deadlocks(table: &Table, owner: Owner, holder: Owner) -> bool {
    let mut at = holder;
    for _ in 0..1024 {
        if at == owner {
            return true;
        }
        match table.waiting.get(&at) {
            Some(&next) => at = next,
            None => return false,
        }
    }
    false
}

/// `F_SETLK` (`wait` false) and `F_SETLKW`: lock (`Some(write)`) or unlock
/// (`None`) `start..end`.
pub fn set(
    file: FileKey,
    owner: Owner,
    start: u64,
    end: u64,
    write: Option<bool>,
    wait: bool,
) -> Result<()> {
    loop {
        {
            let mut table = LOCKS.lock();
            let blocker =
                write.and_then(|write| find_conflict(&table, file, owner, start, end, write));
            match blocker {
                None => {
                    table.waiting.remove(&owner);
                    apply(&mut table, file, owner, start, end, write);
                    drop(table);
                    CHANGED.wake_all();
                    return Ok(());
                }
                Some(_) if !wait => return Err(Errno::EAGAIN),
                Some(blocker) => {
                    if deadlocks(&table, owner, blocker.owner) {
                        table.waiting.remove(&owner);
                        return Err(Errno::EDEADLK);
                    }
                    table.waiting.insert(owner, blocker.owner);
                }
            }
        }
        if family::interrupted() {
            LOCKS.lock().waiting.remove(&owner);
            return Err(Errno::EINTR);
        }
        CHANGED.wait_until(|| {
            let table = LOCKS.lock();
            let free = write.is_none_or(|write| {
                find_conflict(&table, file, owner, start, end, write).is_none()
            });
            (free || family::interrupted()).then_some(())
        });
    }
}

/// `owner` lets go of everything it holds on `file`, or (with `None`) on
/// every file.
pub fn release(owner: Owner, file: Option<FileKey>) {
    {
        let mut table = LOCKS.lock();
        let files: Vec<FileKey> = match file {
            Some(file) => alloc::vec![file],
            None => table.files.keys().copied().collect(),
        };
        for file in files {
            apply(&mut table, file, owner, 0, u64::MAX, None);
        }
        table.waiting.remove(&owner);
    }
    CHANGED.wake_all();
}
