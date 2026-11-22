// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Resource limits: `getrlimit`, `setrlimit` and `prlimit64`.
//!
//! Every process has the sixteen limits of Linux, inherited by `fork` and
//! kept by `execve`. Kestrel applies `RLIMIT_NOFILE` (the descriptor
//! table), `RLIMIT_FSIZE` (writes and truncation: `SIGXFSZ` and `EFBIG`)
//! and `RLIMIT_STACK` (the stack a program starts with is never larger);
//! the rest are kept and reported. `RLIMIT_CORE` starts at 0: no core
//! files are written.

use kestrel_vfs::{Errno, Result};

pub const RLIMIT_CPU: usize = 0;
pub const RLIMIT_FSIZE: usize = 1;
pub const RLIMIT_STACK: usize = 3;
pub const RLIMIT_CORE: usize = 4;
pub const RLIMIT_NOFILE: usize = 7;
pub const RLIMIT_MEMLOCK: usize = 8;
pub const RLIMIT_SIGPENDING: usize = 11;
pub const RLIMIT_MSGQUEUE: usize = 12;
pub const COUNT: usize = 16;

/// "No limit".
pub const INFINITY: u64 = u64::MAX;

/// One limit: what is applied, and how high it may be raised.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Limit {
    pub soft: u64,
    pub hard: u64,
}

impl Limit {
    pub const fn new(soft: u64, hard: u64) -> Limit {
        Limit { soft, hard }
    }

    /// `struct rlimit` (two 64-bit words).
    pub fn to_bytes(self) -> [u8; 16] {
        let mut out = [0; 16];
        out[..8].copy_from_slice(&self.soft.to_le_bytes());
        out[8..].copy_from_slice(&self.hard.to_le_bytes());
        out
    }

    pub fn from_bytes(bytes: &[u8; 16]) -> Limit {
        Limit {
            soft: u64::from_le_bytes(bytes[..8].try_into().expect("8 bytes")),
            hard: u64::from_le_bytes(bytes[8..].try_into().expect("8 bytes")),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Limits([Limit; COUNT]);

impl Limits {
    /// What a process starts with: Linux's defaults, with the stack and
    /// descriptor numbers Kestrel has.
    pub fn new(stack: u64, files: u64) -> Limits {
        let mut limits = [Limit::new(INFINITY, INFINITY); COUNT];
        limits[RLIMIT_STACK] = Limit::new(stack, INFINITY);
        limits[RLIMIT_CORE] = Limit::new(0, INFINITY);
        limits[RLIMIT_NOFILE] = Limit::new(files, files);
        limits[RLIMIT_MEMLOCK] = Limit::new(8 << 20, 8 << 20);
        limits[RLIMIT_MSGQUEUE] = Limit::new(819_200, 819_200);
        // RLIMIT_NICE and RLIMIT_RTPRIO.
        limits[13] = Limit::new(0, 0);
        limits[14] = Limit::new(0, 0);
        Limits(limits)
    }

    pub fn get(&self, resource: usize) -> Result<Limit> {
        self.0.get(resource).copied().ok_or(Errno::EINVAL)
    }

    /// Change limit `resource`, as a process with `privileged` (the right
    /// to raise hard limits) may. `RLIMIT_NOFILE` cannot go past
    /// `files_max`, the most descriptors there can be.
    pub fn set(
        &mut self,
        resource: usize,
        new: Limit,
        privileged: bool,
        files_max: u64,
    ) -> Result<()> {
        let old = self.get(resource)?;
        if new.soft > new.hard {
            return Err(Errno::EINVAL);
        }
        if new.hard > old.hard && !privileged {
            return Err(Errno::EPERM);
        }
        if resource == RLIMIT_NOFILE && new.hard > files_max {
            return Err(Errno::EPERM);
        }
        self.0[resource] = new;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_linuxs() {
        let limits = Limits::new(8 << 20, 1024);
        assert_eq!(
            limits.get(RLIMIT_STACK).unwrap(),
            Limit::new(8 << 20, INFINITY)
        );
        assert_eq!(limits.get(RLIMIT_CORE).unwrap().soft, 0);
        assert_eq!(limits.get(RLIMIT_NOFILE).unwrap(), Limit::new(1024, 1024));
        assert_eq!(limits.get(RLIMIT_FSIZE).unwrap().soft, INFINITY);
        assert_eq!(limits.get(COUNT), Err(Errno::EINVAL));
    }

    #[test]
    fn changes_follow_the_rules() {
        let mut limits = Limits::new(8 << 20, 1024);
        // Soft above hard.
        assert_eq!(
            limits.set(RLIMIT_FSIZE, Limit::new(10, 5), true, 1024),
            Err(Errno::EINVAL)
        );
        // Lowering is free; raising the hard limit back needs privilege.
        limits
            .set(RLIMIT_FSIZE, Limit::new(16 << 20, 32 << 20), false, 1024)
            .unwrap();
        assert_eq!(
            limits.set(RLIMIT_FSIZE, Limit::new(16 << 20, INFINITY), false, 1024),
            Err(Errno::EPERM)
        );
        limits
            .set(RLIMIT_FSIZE, Limit::new(16 << 20, INFINITY), true, 1024)
            .unwrap();
        // Descriptors stop at what the table holds.
        assert_eq!(
            limits.set(RLIMIT_NOFILE, Limit::new(10, 2048), true, 1024),
            Err(Errno::EPERM)
        );
        limits
            .set(RLIMIT_NOFILE, Limit::new(10, 1024), false, 1024)
            .unwrap();
        assert_eq!(limits.get(RLIMIT_NOFILE).unwrap().soft, 10);
        let bytes = Limit::new(1, 2).to_bytes();
        assert_eq!(Limit::from_bytes(&bytes), Limit::new(1, 2));
    }
}
