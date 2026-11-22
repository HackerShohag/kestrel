// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Who may do what to a file: the classic Unix permission bits, as Linux
//! applies them.
//!
//! A caller's [`Credentials`] are the identity file systems see (Linux's
//! file-system user and group, and the supplementary groups) and whether
//! it is privileged (root's `CAP_DAC_OVERRIDE`, `CAP_FOWNER`, `CAP_CHOWN`).

use alloc::vec::Vec;

use crate::errno::{Errno, Result};
use crate::inode::{FileType, Metadata};

/// Access asked for: read, write, execute (or, on a directory, search).
pub const READ: u8 = 4;
pub const WRITE: u8 = 2;
pub const EXECUTE: u8 = 1;

pub const SET_UID: u16 = 0o4000;
pub const SET_GID: u16 = 0o2000;
pub const STICKY: u16 = 0o1000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Credentials {
    pub uid: u32,
    pub gid: u32,
    pub groups: Vec<u32>,
    pub privileged: bool,
    /// The process's root directory (`chroot`): where absolute paths
    /// start and `..` stops. `None` is the file system's root.
    pub root: Option<Root>,
}

/// A root directory, the same as another if it is the same directory.
#[derive(Clone)]
pub struct Root(pub alloc::sync::Arc<crate::vfs::Location>);

impl PartialEq for Root {
    fn eq(&self, other: &Root) -> bool {
        self.0.is(&other.0)
    }
}

impl Eq for Root {}

impl core::fmt::Debug for Root {
    fn fmt(&self, out: &mut core::fmt::Formatter) -> core::fmt::Result {
        write!(out, "Root")
    }
}

/// The kernel itself, and every process until it changes its identity.
pub const ROOT: Credentials = Credentials {
    uid: 0,
    gid: 0,
    groups: Vec::new(),
    privileged: true,
    root: None,
};

impl Credentials {
    /// Whether the caller is in group `gid`.
    pub fn in_group(&self, gid: u32) -> bool {
        self.gid == gid || self.groups.contains(&gid)
    }

    /// Whether the caller owns a file, or may act as if it did.
    pub fn owns(&self, metadata: &Metadata) -> bool {
        self.privileged || self.uid == metadata.uid
    }

    /// `want` (a mix of [`READ`], [`WRITE`], [`EXECUTE`]) on `metadata`:
    /// `EACCES` if not allowed. Privilege allows reading and writing
    /// anything, and executing what has some execute bit (searching any
    /// directory).
    pub fn check(&self, metadata: &Metadata, want: u8) -> Result<()> {
        if self.privileged {
            let executable =
                metadata.kind == FileType::Directory || metadata.permissions & 0o111 != 0;
            return if want & EXECUTE == 0 || executable {
                Ok(())
            } else {
                Err(Errno::EACCES)
            };
        }
        let bits = if self.uid == metadata.uid {
            metadata.permissions >> 6
        } else if self.in_group(metadata.gid) {
            metadata.permissions >> 3
        } else {
            metadata.permissions
        } as u8
            & 7;
        if bits & want == want {
            Ok(())
        } else {
            Err(Errno::EACCES)
        }
    }

    /// Whether the entry `child` may be removed from (or renamed away
    /// from) `directory`: writing and searching the directory, and in a
    /// sticky directory owning the entry or the directory.
    pub fn may_remove(&self, directory: &Metadata, child: &Metadata) -> Result<()> {
        self.check(directory, WRITE | EXECUTE)?;
        if directory.permissions & STICKY != 0
            && !self.privileged
            && self.uid != directory.uid
            && self.uid != child.uid
        {
            return Err(Errno::EPERM);
        }
        Ok(())
    }

    /// The owner of a node this caller makes in `directory`, and whether
    /// a new directory there is set-group-ID: a set-group-ID directory
    /// gives its group to what is made in it.
    pub fn new_owner(&self, directory: &Metadata) -> (u32, u32, bool) {
        if directory.permissions & SET_GID != 0 {
            (self.uid, directory.gid, true)
        } else {
            (self.uid, self.gid, false)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inode::Times;

    fn node(kind: FileType, permissions: u16, uid: u32, gid: u32) -> Metadata {
        Metadata {
            device: 1,
            inode: 2,
            kind,
            permissions,
            links: 1,
            uid,
            gid,
            size: 0,
            rdev: (0, 0),
            times: Times::default(),
        }
    }

    fn user(uid: u32, gid: u32, groups: &[u32]) -> Credentials {
        Credentials {
            uid,
            gid,
            groups: groups.to_vec(),
            privileged: false,
            root: None,
        }
    }

    #[test]
    fn owner_group_other() {
        let file = node(FileType::Regular, 0o640, 100, 10);
        assert_eq!(user(100, 1, &[]).check(&file, READ | WRITE), Ok(()));
        assert_eq!(user(100, 1, &[]).check(&file, EXECUTE), Err(Errno::EACCES));
        assert_eq!(user(200, 10, &[]).check(&file, READ), Ok(()));
        assert_eq!(user(200, 1, &[10]).check(&file, READ), Ok(()));
        assert_eq!(user(200, 1, &[10]).check(&file, WRITE), Err(Errno::EACCES));
        assert_eq!(user(300, 30, &[]).check(&file, READ), Err(Errno::EACCES));
        // The owner's bits decide for the owner, even when "other" allows
        // more.
        let odd = node(FileType::Regular, 0o007, 100, 10);
        assert_eq!(user(100, 1, &[]).check(&odd, READ), Err(Errno::EACCES));
    }

    #[test]
    fn privilege_reads_and_writes_but_executes_only_executables() {
        let data = node(FileType::Regular, 0o000, 100, 10);
        assert_eq!(ROOT.check(&data, READ | WRITE), Ok(()));
        assert_eq!(ROOT.check(&data, EXECUTE), Err(Errno::EACCES));
        let program = node(FileType::Regular, 0o001, 100, 10);
        assert_eq!(ROOT.check(&program, EXECUTE), Ok(()));
        let directory = node(FileType::Directory, 0o000, 100, 10);
        assert_eq!(ROOT.check(&directory, EXECUTE), Ok(()));
    }

    #[test]
    fn sticky_directories_keep_others_files() {
        let tmp = node(FileType::Directory, 0o1777, 0, 0);
        let mine = node(FileType::Regular, 0o600, 100, 10);
        assert_eq!(user(100, 10, &[]).may_remove(&tmp, &mine), Ok(()));
        assert_eq!(
            user(200, 10, &[]).may_remove(&tmp, &mine),
            Err(Errno::EPERM)
        );
        assert_eq!(ROOT.may_remove(&tmp, &mine), Ok(()));
        let closed = node(FileType::Directory, 0o755, 0, 0);
        assert_eq!(
            user(100, 10, &[]).may_remove(&closed, &mine),
            Err(Errno::EACCES)
        );
    }

    #[test]
    fn set_group_id_directories_pass_their_group_on() {
        let shared = node(FileType::Directory, 0o2775, 0, 50);
        assert_eq!(user(100, 10, &[]).new_owner(&shared), (100, 50, true));
        let plain = node(FileType::Directory, 0o775, 0, 50);
        assert_eq!(user(100, 10, &[]).new_owner(&plain), (100, 10, false));
    }
}
