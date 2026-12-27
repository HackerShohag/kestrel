// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Process file descriptors (`pidfd_open`, `clone3`'s `CLONE_PIDFD`): a
//! descriptor that stands for a process, whatever becomes of its number.
//! It can be polled (readable once the process has ended), signalled
//! (`pidfd_send_signal`), waited for (`waitid` with `P_PIDFD`) and asked
//! for a copy of one of the process's descriptors (`pidfd_getfd`).

use alloc::string::String;
use alloc::sync::Arc;

use kestrel_vfs::{FileType, Metadata, Times};

use crate::family::Shared;
use crate::file::{File, Readiness};

pub struct PidFd {
    pub process: Arc<Shared>,
}

impl File for PidFd {
    /// Where the process is. Its end is announced to everybody.
    fn wait_key(&self) -> usize {
        Arc::as_ptr(&self.process) as usize
    }

    fn readiness(&self) -> Readiness {
        Readiness {
            readable: self.process.is_zombie(),
            ..Readiness::default()
        }
    }

    fn metadata(&self) -> Metadata {
        Metadata {
            device: 0,
            inode: self as *const PidFd as usize as u64,
            kind: FileType::Regular,
            permissions: 0o600,
            links: 1,
            uid: 0,
            gid: 0,
            size: 0,
            rdev: (0, 0),
            times: Times::default(),
        }
    }

    fn pidfd(&self) -> Option<&PidFd> {
        Some(self)
    }

    fn describe(&self, _vfs: &kestrel_vfs::Vfs) -> String {
        String::from("anon_inode:[pidfd]")
    }
}
