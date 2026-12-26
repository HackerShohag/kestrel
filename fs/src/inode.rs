// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! What a file system provides: inodes.

use alloc::string::String;
use alloc::sync::Arc;

use crate::errno::{Errno, Result};

/// What an inode is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FileType {
    Regular,
    Directory,
    Symlink,
    CharDevice,
    BlockDevice,
    Fifo,
    Socket,
}

impl FileType {
    /// The type bits of a mode, as in `st_mode`.
    pub fn mode_bits(self) -> u32 {
        match self {
            FileType::Fifo => 0o010000,
            FileType::CharDevice => 0o020000,
            FileType::Directory => 0o040000,
            FileType::BlockDevice => 0o060000,
            FileType::Regular => 0o100000,
            FileType::Symlink => 0o120000,
            FileType::Socket => 0o140000,
        }
    }

    /// The type a mode's type bits name.
    pub fn from_mode(mode: u32) -> Option<FileType> {
        Some(match mode & 0o170000 {
            0o010000 => FileType::Fifo,
            0o020000 => FileType::CharDevice,
            0o040000 => FileType::Directory,
            0o060000 => FileType::BlockDevice,
            0o100000 => FileType::Regular,
            0o120000 => FileType::Symlink,
            0o140000 => FileType::Socket,
            _ => return None,
        })
    }

    /// The type as `getdents64` reports it (`DT_*`).
    pub fn dirent_type(self) -> u8 {
        match self {
            FileType::Fifo => 1,
            FileType::CharDevice => 2,
            FileType::Directory => 4,
            FileType::BlockDevice => 6,
            FileType::Regular => 8,
            FileType::Symlink => 10,
            FileType::Socket => 12,
        }
    }
}

/// What `stat` reports.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Metadata {
    /// Which file system: the `st_dev` of the inode.
    pub device: u64,
    pub inode: u64,
    pub kind: FileType,
    /// Permission bits, without the type.
    pub permissions: u16,
    pub links: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    /// For a device file: the device it stands for, major and minor.
    pub rdev: (u32, u32),
    pub times: Times,
}

/// When an inode was last read, written, and changed (its contents or
/// its attributes), as time since the Unix epoch.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Times {
    pub accessed: core::time::Duration,
    pub modified: core::time::Duration,
    pub changed: core::time::Duration,
}

impl Times {
    /// All three now: a new inode.
    pub fn now() -> Times {
        let now = clock();
        Times {
            accessed: now,
            modified: now,
            changed: now,
        }
    }

    /// The contents changed now.
    pub fn touch(&mut self) {
        let now = clock();
        self.modified = now;
        self.changed = now;
    }
}

/// What `chmod`, `chown` and `utimensat` change: the fields that are set.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Change {
    pub permissions: Option<u16>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub accessed: Option<core::time::Duration>,
    pub modified: Option<core::time::Duration>,
}

impl Change {
    /// Apply to an inode's attributes. Any change moves `changed` on.
    pub fn apply(&self, permissions: &mut u16, uid: &mut u32, gid: &mut u32, times: &mut Times) {
        if let Some(bits) = self.permissions {
            *permissions = bits & 0o7777;
        }
        if let Some(owner) = self.uid {
            *uid = owner;
        }
        if let Some(group) = self.gid {
            *gid = group;
        }
        if let Some(time) = self.accessed {
            times.accessed = time;
        }
        if let Some(time) = self.modified {
            times.modified = time;
        }
        times.changed = clock();
    }
}

/// What `statfs` reports of a file system.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct FsStats {
    /// The magic number of its type, as Linux's `statfs` gives it.
    pub kind: u64,
    pub block_size: u64,
    pub blocks: u64,
    pub free_blocks: u64,
    pub files: u64,
    pub free_files: u64,
    pub name_max: u64,
}

static CLOCK: kestrel_core::sync::SpinLock<fn() -> core::time::Duration> =
    kestrel_core::sync::SpinLock::new(|| core::time::Duration::ZERO);

/// Where file systems read the time from: the wall clock, which the
/// kernel sets at boot. Until then every time is the epoch.
pub fn set_clock(clock: fn() -> core::time::Duration) {
    *CLOCK.lock() = clock;
}

/// The time, for timestamps.
pub fn clock() -> core::time::Duration {
    let read = *CLOCK.lock();
    read()
}

/// One entry of a directory.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DirEntry {
    pub name: String,
    pub inode: u64,
    pub kind: FileType,
}

/// `FS_IMMUTABLE_FL`: nothing about the inode may change, nor may it be
/// written, removed, renamed or linked to; in a directory nothing may be
/// added or removed.
pub const FS_IMMUTABLE_FL: u32 = 0x10;
/// `FS_APPEND_FL`: the file may only grow at its end, and the inode is
/// otherwise as immutable; in a directory entries may be added, not
/// removed.
pub const FS_APPEND_FL: u32 = 0x20;
/// The attribute flags (`chattr`) Kestrel's file systems keep and honour.
pub const ATTRIBUTE_FLAGS: u32 = FS_IMMUTABLE_FL | FS_APPEND_FL;

/// `EPERM` if attribute flags `flags` keep the inode as it is: what an
/// immutable or append-only inode refuses (its attributes, truncation,
/// its removal and renaming, links to it).
pub fn fixed_by(flags: u32) -> Result<()> {
    if flags & ATTRIBUTE_FLAGS != 0 {
        Err(Errno::EPERM)
    } else {
        Ok(())
    }
}

/// `EPERM` if attribute flags `flags` refuse `change`: any change of an
/// immutable inode; of an append-only one, its mode or owners (its times
/// may be set to now, which callers check, as Linux does).
pub fn change_allowed(flags: u32, change: &Change) -> Result<()> {
    let owners = change.permissions.is_some() || change.uid.is_some() || change.gid.is_some();
    if flags & FS_IMMUTABLE_FL != 0 || (flags & FS_APPEND_FL != 0 && owners) {
        Err(Errno::EPERM)
    } else {
        Ok(())
    }
}

/// `EPERM` if attribute flags `flags` refuse a write at `offset` of a
/// file `size` long: none to an immutable file, none but at the end to an
/// append-only one.
pub fn write_allowed(flags: u32, offset: u64, size: u64) -> Result<()> {
    if flags & FS_IMMUTABLE_FL != 0 || (flags & FS_APPEND_FL != 0 && offset < size) {
        Err(Errno::EPERM)
    } else {
        Ok(())
    }
}

/// A file, directory, link or device node of some file system. Every
/// operation has a default that fails the way Linux does for an inode of
/// the wrong kind, so a file system implements what applies.
pub trait Inode: Send + Sync {
    fn metadata(&self) -> Metadata;

    fn kind(&self) -> FileType {
        self.metadata().kind
    }

    /// Read at `offset` into `buffer`; 0 at the end.
    fn read_at(&self, _offset: u64, _buffer: &mut [u8]) -> Result<usize> {
        Err(self.not_a_file())
    }

    /// Write `data` at `offset`, growing the file if needed.
    fn write_at(&self, _offset: u64, _data: &[u8]) -> Result<usize> {
        Err(self.not_a_file())
    }

    /// Make the file `len` bytes long.
    fn truncate(&self, _len: u64) -> Result<()> {
        Err(self.not_a_file())
    }

    /// The entry `name` of a directory. Never `.` or `..`, which the VFS
    /// handles.
    fn lookup(&self, _name: &str) -> Result<Arc<dyn Inode>> {
        Err(Errno::ENOTDIR)
    }

    /// Make a new entry `name` in a directory: a file, a directory, a FIFO
    /// or a device node (`rdev`).
    fn create(
        &self,
        _name: &str,
        _kind: FileType,
        _permissions: u16,
        _rdev: (u32, u32),
    ) -> Result<Arc<dyn Inode>> {
        Err(Errno::ENOTDIR)
    }

    /// Make a symbolic link `name` that points at `target`.
    fn symlink(&self, _name: &str, _target: &str) -> Result<Arc<dyn Inode>> {
        Err(Errno::ENOTDIR)
    }

    /// In a directory whose links stand for a relation between objects
    /// (configfs): make a link `name` to what `target` finds. `None` in all
    /// others, where a link is a text ([`symlink`](Inode::symlink)).
    fn symlink_object(
        &self,
        _name: &str,
        _target: &dyn Fn() -> Result<Arc<dyn Inode>>,
    ) -> Option<Result<Arc<dyn Inode>>> {
        None
    }

    /// Give `inode`, which must be of the same file system, a new name.
    fn link(&self, _name: &str, _inode: &Arc<dyn Inode>) -> Result<()> {
        Err(Errno::ENOTDIR)
    }

    /// Remove the name `name`; with `directory`, only an empty directory,
    /// otherwise anything but a directory.
    fn unlink(&self, _name: &str, _directory: bool) -> Result<()> {
        Err(Errno::ENOTDIR)
    }

    /// The `index`th entry, `.` and `..` first; `None` past the end.
    fn read_dir(&self, _index: usize) -> Result<Option<DirEntry>> {
        Err(Errno::ENOTDIR)
    }

    /// Where a symbolic link points.
    fn read_link(&self) -> Result<String> {
        Err(Errno::EINVAL)
    }

    /// Lets a caller find out whether two handles are the same inode, and
    /// a file system get its own type back.
    /// `chmod`, `chown`, `utimensat`.
    fn set_attributes(&self, _change: &Change) -> Result<()> {
        Err(Errno::EPERM)
    }

    /// `statfs`: how big the file system is and how full.
    fn statfs(&self) -> Result<FsStats> {
        Err(Errno::ENOSYS)
    }

    /// Move entry `name` of this directory to `new_name` in `directory`,
    /// a directory of the same file system, replacing what is there the
    /// way `rename` does. The VFS has checked that a directory is not
    /// moved into itself.
    fn rename(&self, _name: &str, _directory: &Arc<dyn Inode>, _new_name: &str) -> Result<()> {
        Err(Errno::EXDEV)
    }

    /// Swap entry `name` of this directory and entry `other` of
    /// `directory`, a directory of the same file system (`renameat2`'s
    /// `RENAME_EXCHANGE`). Both have to exist. The VFS has checked that
    /// neither is moved into itself. A file system that cannot says
    /// `EINVAL`, as on Linux.
    fn exchange(&self, _name: &str, _directory: &Arc<dyn Inode>, _other: &str) -> Result<()> {
        Err(Errno::EINVAL)
    }

    /// Whether `fallocate` works on this file system: some, as Linux's
    /// ext2, do not have it at all (`EOPNOTSUPP`).
    /// The attribute flags (`FS_IOC_GETFLAGS`); `None` for a file system
    /// that keeps none (`ENOTTY`).
    fn attribute_flags(&self) -> Option<u32> {
        None
    }

    /// Set the attribute flags (`FS_IOC_SETFLAGS`): `ENOTTY` for a file
    /// system that keeps none, `EOPNOTSUPP` for flags it does not honour
    /// (anything outside [`ATTRIBUTE_FLAGS`]). Who may is the caller's to
    /// check.
    fn set_attribute_flags(&self, _flags: u32) -> Result<()> {
        Err(Errno::ENOTTY)
    }

    fn can_allocate(&self) -> bool {
        true
    }

    /// Make what was written to this file system durable: `fsync`, `sync`.
    /// File systems in memory have nothing to do.
    fn sync(&self) -> Result<()> {
        Ok(())
    }

    fn as_any(&self) -> &dyn core::any::Any;

    #[doc(hidden)]
    fn not_a_file(&self) -> Errno {
        if self.kind() == FileType::Directory {
            Errno::EISDIR
        } else {
            Errno::EINVAL
        }
    }
}
