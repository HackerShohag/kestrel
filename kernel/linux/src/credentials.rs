// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! A process's identity: real, effective, saved and file-system user and
//! group IDs and the supplementary groups, and the `set*id` rules of
//! Linux.
//!
//! Privilege is root's: an effective user ID of 0 may set any ID (Linux's
//! `CAP_SETUID` and `CAP_SETGID`, which root holds while its effective ID
//! is 0), and a file-system user ID of 0 passes file permission checks.
//! Whenever the effective ID changes, the file-system ID follows it.

use alloc::vec::Vec;

use kestrel_vfs::{Credentials, Errno, Result};

/// The most supplementary groups (`NGROUPS_MAX`).
pub const GROUPS_MAX: usize = 65_536;

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Ids {
    pub ruid: u32,
    pub euid: u32,
    pub suid: u32,
    pub fsuid: u32,
    pub rgid: u32,
    pub egid: u32,
    pub sgid: u32,
    pub fsgid: u32,
    pub groups: Vec<u32>,
}

/// `-1` as an ID argument: leave this one as it is.
fn given(id: u32) -> Option<u32> {
    (id != u32::MAX).then_some(id)
}

impl Ids {
    /// Root, as every process starts.
    pub fn root() -> Ids {
        Ids::default()
    }

    fn privileged(&self) -> bool {
        self.euid == 0
    }

    /// What file systems see: the file-system IDs.
    pub fn fs(&self) -> Credentials {
        Credentials {
            uid: self.fsuid,
            gid: self.fsgid,
            groups: self.groups.clone(),
            privileged: self.fsuid == 0,
            root: None,
        }
    }

    /// What `access` and `faccessat` check with: the real IDs.
    pub fn real(&self) -> Credentials {
        Credentials {
            uid: self.ruid,
            gid: self.rgid,
            groups: self.groups.clone(),
            privileged: self.ruid == 0,
            root: None,
        }
    }

    /// `setuid`: all three IDs with privilege; otherwise the effective
    /// one, to the real or saved one.
    pub fn setuid(&mut self, uid: u32) -> Result<()> {
        if self.privileged() {
            (self.ruid, self.euid, self.suid) = (uid, uid, uid);
        } else if uid == self.ruid || uid == self.suid {
            self.euid = uid;
        } else {
            return Err(Errno::EPERM);
        }
        self.fsuid = self.euid;
        Ok(())
    }

    /// `setreuid`: the real ID to the real or effective one, the
    /// effective to any of the three, unless privileged. The saved ID
    /// becomes the new effective one when the real one is set, or the
    /// effective one to something other than the old real one.
    pub fn setreuid(&mut self, real: u32, effective: u32) -> Result<()> {
        let (real, effective) = (given(real), given(effective));
        if !self.privileged()
            && (real.is_some_and(|id| id != self.ruid && id != self.euid)
                || effective
                    .is_some_and(|id| id != self.ruid && id != self.euid && id != self.suid))
        {
            return Err(Errno::EPERM);
        }
        let old_real = self.ruid;
        if let Some(id) = real {
            self.ruid = id;
        }
        if let Some(id) = effective {
            self.euid = id;
        }
        if real.is_some() || effective.is_some_and(|id| id != old_real) {
            self.suid = self.euid;
        }
        self.fsuid = self.euid;
        Ok(())
    }

    /// `setresuid`: each to any of the current three, unless privileged.
    pub fn setresuid(&mut self, real: u32, effective: u32, saved: u32) -> Result<()> {
        let ids = [given(real), given(effective), given(saved)];
        let current = [self.ruid, self.euid, self.suid];
        if !self.privileged() && ids.iter().flatten().any(|id| !current.contains(id)) {
            return Err(Errno::EPERM);
        }
        if let Some(id) = ids[0] {
            self.ruid = id;
        }
        if let Some(id) = ids[1] {
            self.euid = id;
        }
        if let Some(id) = ids[2] {
            self.suid = id;
        }
        self.fsuid = self.euid;
        Ok(())
    }

    /// `setfsuid`: returns the old file-system ID, and sets it if
    /// privileged or to one of the real, effective, saved or current
    /// file-system IDs.
    pub fn setfsuid(&mut self, uid: u32) -> u32 {
        let old = self.fsuid;
        // -1 is no ID: nothing changes, as on Linux.
        if uid != u32::MAX
            && (self.privileged() || [self.ruid, self.euid, self.suid, self.fsuid].contains(&uid))
        {
            self.fsuid = uid;
        }
        old
    }

    pub fn setgid(&mut self, gid: u32) -> Result<()> {
        if self.privileged() {
            (self.rgid, self.egid, self.sgid) = (gid, gid, gid);
        } else if gid == self.rgid || gid == self.sgid {
            self.egid = gid;
        } else {
            return Err(Errno::EPERM);
        }
        self.fsgid = self.egid;
        Ok(())
    }

    pub fn setregid(&mut self, real: u32, effective: u32) -> Result<()> {
        let (real, effective) = (given(real), given(effective));
        if !self.privileged()
            && (real.is_some_and(|id| id != self.rgid && id != self.egid)
                || effective
                    .is_some_and(|id| id != self.rgid && id != self.egid && id != self.sgid))
        {
            return Err(Errno::EPERM);
        }
        let old_real = self.rgid;
        if let Some(id) = real {
            self.rgid = id;
        }
        if let Some(id) = effective {
            self.egid = id;
        }
        if real.is_some() || effective.is_some_and(|id| id != old_real) {
            self.sgid = self.egid;
        }
        self.fsgid = self.egid;
        Ok(())
    }

    pub fn setresgid(&mut self, real: u32, effective: u32, saved: u32) -> Result<()> {
        let ids = [given(real), given(effective), given(saved)];
        let current = [self.rgid, self.egid, self.sgid];
        if !self.privileged() && ids.iter().flatten().any(|id| !current.contains(id)) {
            return Err(Errno::EPERM);
        }
        if let Some(id) = ids[0] {
            self.rgid = id;
        }
        if let Some(id) = ids[1] {
            self.egid = id;
        }
        if let Some(id) = ids[2] {
            self.sgid = id;
        }
        self.fsgid = self.egid;
        Ok(())
    }

    pub fn setfsgid(&mut self, gid: u32) -> u32 {
        let old = self.fsgid;
        if gid != u32::MAX
            && (self.privileged() || [self.rgid, self.egid, self.sgid, self.fsgid].contains(&gid))
        {
            self.fsgid = gid;
        }
        old
    }

    /// `setgroups`: privileged only.
    pub fn setgroups(&mut self, groups: Vec<u32>) -> Result<()> {
        if groups.len() > GROUPS_MAX {
            return Err(Errno::EINVAL);
        }
        if !self.privileged() {
            return Err(Errno::EPERM);
        }
        self.groups = groups;
        Ok(())
    }

    /// `execve` of a program that is set-user-ID (`uid`) or set-group-ID
    /// (`gid`): the effective ID becomes the file's; then the saved ID,
    /// and the file-system one, are the effective one, as on Linux.
    pub fn exec(&mut self, uid: Option<u32>, gid: Option<u32>) {
        if let Some(uid) = uid {
            self.euid = uid;
        }
        if let Some(gid) = gid {
            self.egid = gid;
        }
        self.suid = self.euid;
        self.fsuid = self.euid;
        self.sgid = self.egid;
        self.fsgid = self.egid;
    }

    /// Whether this process may send a signal to one with `target`'s IDs:
    /// privilege, or its real or effective ID is the target's real or
    /// saved one.
    pub fn may_signal(&self, target: &Ids) -> bool {
        self.privileged()
            || [self.ruid, self.euid]
                .iter()
                .any(|id| *id == target.ruid || *id == target.suid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEEP: u32 = u32::MAX;

    #[test]
    fn root_sets_everything_users_only_what_they_had() {
        let mut ids = Ids::root();
        ids.setuid(1000).unwrap();
        assert_eq!(
            (ids.ruid, ids.euid, ids.suid, ids.fsuid),
            (1000, 1000, 1000, 1000)
        );
        // No way back to root, or to anybody else.
        assert_eq!(ids.setuid(0), Err(Errno::EPERM));
        assert_eq!(ids.setuid(2000), Err(Errno::EPERM));
        assert_eq!(ids.setgroups(alloc::vec![1]), Err(Errno::EPERM));
    }

    #[test]
    fn root_can_drop_and_regain_its_effective_id() {
        let mut ids = Ids::root();
        // Real and saved stay 0: the effective ID can come back.
        ids.setresuid(KEEP, 1000, KEEP).unwrap();
        assert_eq!(
            (ids.ruid, ids.euid, ids.suid, ids.fsuid),
            (0, 1000, 0, 1000)
        );
        assert!(!ids.fs().privileged);
        ids.setuid(0).unwrap();
        assert_eq!(ids.euid, 0);
        assert!(ids.fs().privileged);
    }

    #[test]
    fn setreuid_moves_the_saved_id() {
        let mut ids = Ids::root();
        ids.setresuid(1000, 1000, 1000).unwrap();
        // Swapping is refused: 2000 is none of the three.
        assert_eq!(ids.setreuid(KEEP, 2000), Err(Errno::EPERM));
        let mut ids = Ids::root();
        ids.setreuid(1000, 2000).unwrap();
        assert_eq!((ids.ruid, ids.euid, ids.suid), (1000, 2000, 2000));
        // Back to the real ID; the saved one stays.
        ids.setreuid(KEEP, 1000).unwrap();
        assert_eq!((ids.ruid, ids.euid, ids.suid), (1000, 1000, 2000));
        ids.setreuid(KEEP, 2000).unwrap();
        assert_eq!(ids.euid, 2000);
    }

    #[test]
    fn file_system_ids_and_groups() {
        let mut ids = Ids::root();
        assert_eq!(ids.setfsuid(500), 0);
        assert_eq!(ids.fsuid, 500);
        assert_eq!(ids.setfsuid(KEEP), 500);
        assert_eq!(ids.fsuid, 500);
        ids.setgroups(alloc::vec![10, 20]).unwrap();
        ids.setresgid(30, 30, 30).unwrap();
        ids.setuid(1000).unwrap();
        // A user may only pick one of its own IDs.
        assert_eq!(ids.setfsuid(42), 1000);
        assert_eq!(ids.fsuid, 1000);
        let fs = ids.fs();
        assert_eq!(
            (fs.uid, fs.gid, fs.groups.clone()),
            (1000, 30, alloc::vec![10, 20])
        );
        assert!(fs.in_group(20) && !fs.in_group(40));
        assert_eq!(ids.setgid(31), Err(Errno::EPERM));
    }

    #[test]
    fn set_user_id_programs_and_signals() {
        let mut ids = Ids::root();
        ids.setuid(1000).unwrap();
        ids.exec(Some(0), None);
        assert_eq!((ids.ruid, ids.euid, ids.suid), (1000, 0, 0));
        let mut user = Ids::root();
        user.setuid(1000).unwrap();
        let mut other = Ids::root();
        other.setuid(2000).unwrap();
        assert!(user.may_signal(&ids));
        assert!(!user.may_signal(&other));
        assert!(Ids::root().may_signal(&other));
    }
}
