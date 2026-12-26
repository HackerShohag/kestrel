// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Paths, mounts and open files.
//!
//! A [`Location`] is an inode together with the location it was reached
//! from. That is all `..` needs, also across a mount: the root of a
//! mounted file system was reached from the directory the mount point is
//! in. There is no cache of names; every lookup asks the file system.
//!
//! Every operation has a form that takes the caller's [`Credentials`]
//! (`resolve_as`, `open_as`...) and checks permissions as Linux does:
//! searching each directory on the way, reading or writing what is
//! opened, writing the directory an entry is made in or removed from
//! (with the sticky bit's rule). New nodes belong to the caller, or take
//! the group of a set-group-ID directory. The forms without `_as` act as
//! the kernel itself, with every right.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use kestrel_core::sync::{Mutex, SpinLock};

use crate::errno::{Errno, Result};
use crate::inode::{Change, DirEntry, FileType, Inode, Metadata};
use crate::permission::{Credentials, EXECUTE, READ, ROOT, Root, SET_GID, WRITE};

/// How many symbolic links one resolution may follow.
pub const SYMLINK_MAX: usize = 40;
/// The longest path.
pub const PATH_MAX: usize = 4096;

/// An inode, and how it was reached.
pub struct Location {
    inode: Arc<dyn Inode>,
    parent: Option<Arc<Location>>,
}

impl Location {
    pub fn inode(&self) -> &Arc<dyn Inode> {
        &self.inode
    }

    /// Whether this is the same directory (or file) as `other`.
    pub fn is(&self, other: &Location) -> bool {
        Arc::ptr_eq(&self.inode, &other.inode)
    }

    /// The location this one was reached from; the root is its own.
    pub fn parent(self: &Arc<Self>) -> Arc<Location> {
        self.parent.clone().unwrap_or_else(|| self.clone())
    }

    fn identity(&self) -> (u64, u64) {
        let metadata = self.inode.metadata();
        (metadata.device, metadata.inode)
    }
}

/// A mount: the (device, inode) of the directory it covers, the root of
/// what is mounted there, where, and whether it is read-only.
/// A mount: the directory it covers (file system and inode), the root of
/// what is mounted, where (a path), and its flags (`MOUNT_*`).
type Mount = ((u64, u64), Arc<dyn Inode>, String, u32);

/// Mount flags, Linux's `MS_*` bits. Nothing on a read-only mount may
/// change (`EROFS`); the others are for the system calls to act on, but
/// `MOUNT_NO_SYMFOLLOW`, which path lookup does.
pub const MOUNT_READ_ONLY: u32 = 1;
pub const MOUNT_NO_SUID: u32 = 2;
pub const MOUNT_NO_DEV: u32 = 4;
pub const MOUNT_NO_EXEC: u32 = 8;
pub const MOUNT_NO_SYMFOLLOW: u32 = 0x100;

/// The file system tree: a root and what is mounted where.
pub struct Vfs {
    root: Arc<Location>,
    /// Mount points by (device, inode), and the root mounted there.
    mounts: Mutex<Vec<Mount>>,
    /// Mounts `MNT_EXPIRE` marked, by the file system of their root, and
    /// not entered since.
    expiring: SpinLock<Vec<u64>>,
}

/// Open file descriptions, by the file system of their file: a file
/// system with any is busy and cannot be unmounted but lazily.
static OPEN_ON: SpinLock<BTreeMap<u64, usize>> = SpinLock::new(BTreeMap::new());

/// How `umount2` takes a mount off.
#[derive(Clone, Copy, Default, Debug)]
pub struct Unmount {
    /// `MNT_DETACH`: even if busy; what is open keeps working.
    pub detach: bool,
    /// `MNT_EXPIRE`: the first call marks the mount (`EAGAIN`); a second,
    /// with nothing entering it between, takes it off.
    pub expire: bool,
    /// `UMOUNT_NOFOLLOW`: a symbolic link at `path` is not followed.
    pub no_follow: bool,
}

/// How a file is opened: the parts of `open`'s flags the VFS acts on. The
/// Linux ABI translates its architecture's `O_*` bits into this.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct OpenOptions {
    pub read: bool,
    pub write: bool,
    pub append: bool,
    pub create: bool,
    pub exclusive: bool,
    pub truncate: bool,
    pub directory: bool,
    pub no_follow: bool,
    /// `O_PATH`: a place in the tree only, neither read nor written; with
    /// `no_follow` it may be the link itself.
    pub path: bool,
    /// Permission bits for a file `create` makes.
    pub permissions: u16,
}

impl Vfs {
    /// A tree whose root is the root directory `root` of some file system.
    pub fn new(root: Arc<dyn Inode>) -> Vfs {
        Vfs {
            root: Arc::new(Location {
                inode: root,
                parent: None,
            }),
            mounts: Mutex::new(Vec::new()),
            expiring: SpinLock::new(Vec::new()),
        }
    }

    pub fn root(&self) -> Arc<Location> {
        self.root.clone()
    }

    /// Another view of the same tree, with a copy of the mounts: what a new
    /// mount namespace sees. Mounting and unmounting in one leave the other
    /// as it was; the file systems themselves are shared.
    pub fn copy(&self) -> Vfs {
        Vfs {
            root: self.root.clone(),
            mounts: Mutex::new(self.mounts.lock().clone()),
            expiring: SpinLock::new(Vec::new()),
        }
    }

    /// Mount the file system whose root directory is `root` on the
    /// directory at `path`.
    pub fn mount(&self, start: &Arc<Location>, path: &str, root: Arc<dyn Inode>) -> Result<()> {
        self.mount_with(start, path, root, false)
    }

    /// [`mount`](Vfs::mount), read-only if `read_only`: then nothing on it
    /// may change (`EROFS`).
    pub fn mount_with(
        &self,
        start: &Arc<Location>,
        path: &str,
        root: Arc<dyn Inode>,
        read_only: bool,
    ) -> Result<()> {
        let flags = if read_only { MOUNT_READ_ONLY } else { 0 };
        self.mount_flags(start, path, root, flags)
    }

    /// [`mount`](Vfs::mount) with `flags` (`MOUNT_*`).
    pub fn mount_flags(
        &self,
        start: &Arc<Location>,
        path: &str,
        root: Arc<dyn Inode>,
        flags: u32,
    ) -> Result<()> {
        let point = self.resolve_as(&ROOT, start, path, true)?;
        if point.inode.kind() != FileType::Directory || root.kind() != FileType::Directory {
            return Err(Errno::ENOTDIR);
        }
        // `point` is what is visible there, so a second mount stacks on
        // the first, as in Linux.
        let at = self.path_of(&point)?;
        self.mounts.lock().push((point.identity(), root, at, flags));
        Ok(())
    }

    /// Take away the mount whose root `path` shows (the last of mounts
    /// stacked there). `EINVAL` if it shows no mounted root, `EBUSY` while
    /// something is mounted inside it.
    pub fn unmount_as(&self, creds: &Credentials, start: &Arc<Location>, path: &str) -> Result<()> {
        self.unmount_with(creds, start, path, Unmount::default())
    }

    /// `umount2`: take off the mount whose root `path` shows, as `how`
    /// says. `EBUSY` while a file on it is open (unless detaching) or
    /// something is mounted on it; `EINVAL` if `path` is no mount's root.
    pub fn unmount_with(
        &self,
        creds: &Credentials,
        start: &Arc<Location>,
        path: &str,
        how: Unmount,
    ) -> Result<()> {
        // What was marked before this call's own lookup, which enters the
        // mount and so would clear the mark.
        let marked = self.expiring.lock().clone();
        let location = self.resolve_as(creds, start, path, !how.no_follow)?;
        if location.inode.kind() == FileType::Symlink {
            return Err(Errno::EINVAL);
        }
        let identity = location.identity();
        let mut mounts = self.mounts.lock();
        // Not the root of a mount: EINVAL, before anything else.
        let index = mounts
            .iter()
            .rposition(|(_, root, _, _)| {
                let metadata = root.metadata();
                (metadata.device, metadata.inode) == identity
            })
            .ok_or(Errno::EINVAL)?;
        let device = identity.0;
        if how.expire && !marked.contains(&device) {
            drop(mounts);
            self.expiring.lock().push(device);
            return Err(Errno::EAGAIN);
        }
        let busy = OPEN_ON.lock().get(&device).is_some_and(|&count| count > 0);
        if (!how.detach && busy)
            || mounts
                .iter()
                .enumerate()
                .any(|(other, ((at, _), _, _, _))| other != index && *at == device)
        {
            return Err(Errno::EBUSY);
        }
        mounts.remove(index);
        drop(mounts);
        self.expiring.lock().retain(|&device| device != identity.0);
        Ok(())
    }

    /// Make the mount whose root `path` shows read-only or writable
    /// (`mount` with `MS_REMOUNT`). `EINVAL` if it shows no mounted root.
    pub fn set_read_only(&self, start: &Arc<Location>, path: &str, read_only: bool) -> Result<()> {
        let flags = if read_only { MOUNT_READ_ONLY } else { 0 };
        self.set_flags(start, path, flags)
    }

    /// Give the mount whose root `path` shows `flags` (`MOUNT_*`), as
    /// `mount` with `MS_REMOUNT` does.
    pub fn set_flags(&self, start: &Arc<Location>, path: &str, flags: u32) -> Result<()> {
        let identity = self.resolve(start, path, true)?.identity();
        let mut mounts = self.mounts.lock();
        let mount = mounts
            .iter_mut()
            .rev()
            .find(|(_, root, _, _)| {
                let metadata = root.metadata();
                (metadata.device, metadata.inode) == identity
            })
            .ok_or(Errno::EINVAL)?;
        mount.3 = flags;
        Ok(())
    }

    /// The flags of the mount whose root `path` shows (the last of mounts
    /// stacked there); `EINVAL` if it shows no mounted root.
    pub fn flags_at(&self, start: &Arc<Location>, path: &str) -> Result<u32> {
        let identity = self.resolve(start, path, true)?.identity();
        self.mounts
            .lock()
            .iter()
            .rev()
            .find(|(_, root, _, _)| {
                let metadata = root.metadata();
                (metadata.device, metadata.inode) == identity
            })
            .map(|mount| mount.3)
            .ok_or(Errno::EINVAL)
    }

    /// The flags of the mounts of the file system with `device`.
    pub fn flags_of(&self, device: u64) -> u32 {
        self.mounts
            .lock()
            .iter()
            .filter(|(_, root, _, _)| root.metadata().device == device)
            .fold(0, |flags, mount| flags | mount.3)
    }

    /// Whether the file system with `device` is mounted read-only.
    pub fn is_read_only(&self, device: u64) -> bool {
        self.flags_of(device) & MOUNT_READ_ONLY != 0
    }

    /// `EROFS` if what is on `device` may not change.
    fn writable(&self, device: u64) -> Result<()> {
        if self.is_read_only(device) {
            Err(Errno::EROFS)
        } else {
            Ok(())
        }
    }

    /// Every mount: where, and the root of what is mounted there. The root
    /// file system first, as `/`.
    pub fn mounts(&self) -> Vec<(String, Arc<dyn Inode>)> {
        let mut list = alloc::vec![(String::from("/"), self.root.inode.clone())];
        list.extend(
            self.mounts
                .lock()
                .iter()
                .map(|(_, root, at, _)| (at.clone(), root.clone())),
        );
        list
    }

    /// `sync`: make every mounted file system durable. All are tried; the
    /// first error is returned.
    pub fn sync_all(&self) -> Result<()> {
        let mut roots: Vec<Arc<dyn Inode>> = alloc::vec![self.root.inode.clone()];
        roots.extend(
            self.mounts
                .lock()
                .iter()
                .map(|(_, root, _, _)| root.clone()),
        );
        let mut result = Ok(());
        for root in &roots {
            // Every file system is synced, even after one has failed.
            let synced = root.sync();
            if result.is_ok() {
                result = synced;
            }
        }
        result
    }

    /// What is mounted on `inode` (the last of mounts stacked on top of
    /// each other), or `inode` itself.
    ///
    /// Mounts are crossed in the order they were made, each at most once:
    /// a mount stacked on another covers that one's root, which a later
    /// mount found; and a directory bind-mounted on itself (as programs
    /// and LTP do to make a mount point) leads to itself only once.
    fn crossed(&self, mut inode: Arc<dyn Inode>) -> Arc<dyn Inode> {
        let mounts = self.mounts.lock();
        let mut from = 0;
        while inode.kind() == FileType::Directory {
            let metadata = inode.metadata();
            let identity = (metadata.device, metadata.inode);
            match mounts[from..]
                .iter()
                .position(|(at, _, _, _)| *at == identity)
            {
                Some(offset) => {
                    inode = mounts[from + offset].1.clone();
                    from += offset + 1;
                    // Entered: no longer unused (MNT_EXPIRE).
                    let device = inode.metadata().device;
                    self.expiring.lock().retain(|&marked| marked != device);
                }
                None => break,
            }
        }
        inode
    }

    /// Where `path` leads from `start` (relative paths) or the root. With
    /// `follow`, a symbolic link at the end is followed too.
    pub fn resolve(
        &self,
        start: &Arc<Location>,
        path: &str,
        follow: bool,
    ) -> Result<Arc<Location>> {
        self.resolve_as(&ROOT, start, path, follow)
    }

    /// [`resolve`](Vfs::resolve), searching each directory as `creds`.
    pub fn resolve_as(
        &self,
        creds: &Credentials,
        start: &Arc<Location>,
        path: &str,
        follow: bool,
    ) -> Result<Arc<Location>> {
        let mut links = 0;
        self.walk(creds, start, path, follow, &mut links)
    }

    fn walk(
        &self,
        creds: &Credentials,
        start: &Arc<Location>,
        path: &str,
        follow: bool,
        links: &mut usize,
    ) -> Result<Arc<Location>> {
        if path.is_empty() {
            return Err(Errno::ENOENT);
        }
        if path.len() > PATH_MAX {
            return Err(Errno::ENAMETOOLONG);
        }
        let root = creds.root.as_ref().map_or(&self.root, |root| &root.0);
        let mut here = if path.starts_with('/') {
            root.clone()
        } else {
            start.clone()
        };
        let components: Vec<&str> = path.split('/').filter(|part| !part.is_empty()).collect();
        // A trailing slash asks for a directory, and follows a link to one.
        let trailing_slash = path.ends_with('/');
        for (index, &name) in components.iter().enumerate() {
            let last = index + 1 == components.len();
            if here.inode.kind() != FileType::Directory {
                return Err(Errno::ENOTDIR);
            }
            // Going through a directory, `.` and `..` too, takes search
            // permission on it.
            creds.check(&here.inode.metadata(), EXECUTE)?;
            match name {
                "." => continue,
                // Not above the root.
                ".." if Arc::ptr_eq(&here.inode, &root.inode) => continue,
                ".." => {
                    here = here.parent();
                    continue;
                }
                _ => {}
            }
            if name.len() > crate::ramfs::NAME_MAX {
                return Err(Errno::ENAMETOOLONG);
            }
            let inode = self.crossed(here.inode.lookup(name)?);
            if inode.kind() == FileType::Symlink && (!last || follow || trailing_slash) {
                // A mount that follows no symbolic links (nosymfollow).
                if self.flags_of(inode.metadata().device) & MOUNT_NO_SYMFOLLOW != 0 {
                    return Err(Errno::ELOOP);
                }
                *links += 1;
                if *links > SYMLINK_MAX {
                    return Err(Errno::ELOOP);
                }
                let target = inode.read_link()?;
                here = self.walk(creds, &here, &target, true, links)?;
                continue;
            }
            here = Arc::new(Location {
                inode,
                parent: Some(here),
            });
        }
        if trailing_slash && here.inode.kind() != FileType::Directory {
            return Err(Errno::ENOTDIR);
        }
        Ok(here)
    }

    /// The directory `path` names an entry of, and the entry's name. A
    /// path that ends in `.` or `..` names no entry: `EINVAL` (callers that
    /// make something report `EEXIST` instead, as Linux does).
    pub fn resolve_parent<'a>(
        &self,
        start: &Arc<Location>,
        path: &'a str,
    ) -> Result<(Arc<Location>, &'a str)> {
        self.resolve_parent_as(&ROOT, start, path)
    }

    /// [`resolve_parent`](Vfs::resolve_parent) as `creds`.
    pub fn resolve_parent_as<'a>(
        &self,
        creds: &Credentials,
        start: &Arc<Location>,
        path: &'a str,
    ) -> Result<(Arc<Location>, &'a str)> {
        if path.len() > PATH_MAX {
            return Err(Errno::ENAMETOOLONG);
        }
        let trimmed = path.trim_end_matches('/');
        if trimmed.is_empty() {
            // The root itself.
            return Err(if path.is_empty() {
                Errno::ENOENT
            } else {
                Errno::EEXIST
            });
        }
        let (directory, name) = match trimmed.rfind('/') {
            Some(at) => (&trimmed[..at], &trimmed[at + 1..]),
            None => ("", trimmed),
        };
        let directory = match directory {
            "" if trimmed.starts_with('/') => creds
                .root
                .as_ref()
                .map_or(&self.root, |root| &root.0)
                .clone(),
            "" => start.clone(),
            directory => self.resolve_as(creds, start, directory, true)?,
        };
        if directory.inode.kind() != FileType::Directory {
            return Err(Errno::ENOTDIR);
        }
        // The entry is looked up in it.
        creds.check(&directory.inode.metadata(), EXECUTE)?;
        if name == "." || name == ".." {
            return Err(Errno::EINVAL);
        }
        if name.len() > crate::ramfs::NAME_MAX {
            return Err(Errno::ENAMETOOLONG);
        }
        Ok((directory, name))
    }

    /// Open (and with `create`, make) the file at `path`.
    pub fn open(
        &self,
        start: &Arc<Location>,
        path: &str,
        options: OpenOptions,
    ) -> Result<OpenFile> {
        self.open_as(&ROOT, start, path, options)
    }

    /// [`open`](Vfs::open) as `creds`: the file has to allow what is asked
    /// (`O_PATH` asks nothing); a file made now is opened whatever its
    /// mode says, as on Linux.
    pub fn open_as(
        &self,
        creds: &Credentials,
        start: &Arc<Location>,
        path: &str,
        options: OpenOptions,
    ) -> Result<OpenFile> {
        let mut made = false;
        let location = match self.resolve_as(creds, start, path, !options.no_follow) {
            Ok(_) if options.create && options.exclusive => return Err(Errno::EEXIST),
            Ok(location) => location,
            Err(Errno::ENOENT) if options.create => {
                let (directory, name) = self.resolve_parent_as(creds, start, path)?;
                let inode = self.make_in(
                    creds,
                    &directory,
                    name,
                    FileType::Regular,
                    options.permissions,
                    (0, 0),
                )?;
                made = true;
                Arc::new(Location {
                    inode,
                    parent: Some(directory),
                })
            }
            Err(error) => return Err(error),
        };
        self.open_found(creds, location, made, options)
    }

    /// Open `location`, found already (`open_by_handle_at`), as `open_as`
    /// would: the same permission and kind checks.
    pub fn open_location(
        &self,
        creds: &Credentials,
        location: Arc<Location>,
        options: OpenOptions,
    ) -> Result<OpenFile> {
        self.open_found(creds, location, false, options)
    }

    fn open_found(
        &self,
        creds: &Credentials,
        location: Arc<Location>,
        made: bool,
        options: OpenOptions,
    ) -> Result<OpenFile> {
        if !made && !options.path {
            let metadata = location.inode.metadata();
            let writes = options.write || options.truncate;
            // A read-only file system answers before permissions do.
            if writes
                && metadata.kind != FileType::CharDevice
                && metadata.kind != FileType::BlockDevice
            {
                self.writable(metadata.device)?;
            }
            // An immutable file is not opened to write, an append-only one
            // only to append (EPERM, before permissions, as on Linux).
            let flags = location.inode.attribute_flags().unwrap_or(0);
            if writes
                && (flags & crate::inode::FS_IMMUTABLE_FL != 0
                    || (flags & crate::inode::FS_APPEND_FL != 0
                        && (!options.append || options.truncate)))
            {
                return Err(Errno::EPERM);
            }
            let want = if options.read { READ } else { 0 } | if writes { WRITE } else { 0 };
            creds.check(&metadata, want)?;
        }
        let kind = location.inode.kind();
        if options.no_follow && kind == FileType::Symlink && !options.path {
            return Err(Errno::ELOOP);
        }
        if options.directory && kind != FileType::Directory {
            return Err(Errno::ENOTDIR);
        }
        // A directory is not written to, and not "created" either.
        if kind == FileType::Directory && (options.write || options.create) {
            return Err(Errno::EISDIR);
        }
        if options.truncate && options.write && kind == FileType::Regular {
            location.inode.truncate(0)?;
        }
        // Asked before the count is locked: a file system may sleep to
        // answer.
        let device = location.inode.metadata().device;
        *OPEN_ON.lock().entry(device).or_default() += 1;
        Ok(OpenFile {
            location,
            options,
            device,
            offset: Mutex::new(0),
        })
    }

    /// Make a directory, regular file, FIFO, socket or device node at
    /// `path`.
    pub fn make_node(
        &self,
        start: &Arc<Location>,
        path: &str,
        kind: FileType,
        permissions: u16,
        rdev: (u32, u32),
    ) -> Result<Arc<dyn Inode>> {
        self.make_node_as(&ROOT, start, path, kind, permissions, rdev)
    }

    /// [`make_node`](Vfs::make_node) as `creds`.
    pub fn make_node_as(
        &self,
        creds: &Credentials,
        start: &Arc<Location>,
        path: &str,
        kind: FileType,
        permissions: u16,
        rdev: (u32, u32),
    ) -> Result<Arc<dyn Inode>> {
        let (directory, name) = self
            .resolve_parent_as(creds, start, path)
            .map_err(|error| match error {
                Errno::EINVAL => Errno::EEXIST,
                other => other,
            })?;
        self.make_in(creds, &directory, name, kind, permissions, rdev)
    }

    /// Make `name` in `directory` as `creds`: writing the directory, and
    /// owned by the caller (the directory's group if it is set-group-ID,
    /// which a new directory inherits too).
    fn make_in(
        &self,
        creds: &Credentials,
        directory: &Arc<Location>,
        name: &str,
        kind: FileType,
        permissions: u16,
        rdev: (u32, u32),
    ) -> Result<Arc<dyn Inode>> {
        let parent = directory.inode.metadata();
        self.writable(parent.device)?;
        creds.check(&parent, WRITE | EXECUTE)?;
        let (uid, gid, set_gid) = creds.new_owner(&parent);
        let permissions = if set_gid && kind == FileType::Directory {
            permissions | SET_GID
        } else {
            permissions
        };
        let inode = directory.inode.create(name, kind, permissions, rdev)?;
        Self::own(&inode, uid, gid)?;
        Ok(inode)
    }

    /// Give a node just made its owner, unless that is root's, which every
    /// node starts with.
    fn own(inode: &Arc<dyn Inode>, uid: u32, gid: u32) -> Result<()> {
        if (uid, gid) == (0, 0) {
            return Ok(());
        }
        inode.set_attributes(&Change {
            uid: Some(uid),
            gid: Some(gid),
            ..Change::default()
        })
    }

    /// Make a symbolic link at `path` that points at `target`.
    pub fn symlink(&self, start: &Arc<Location>, target: &str, path: &str) -> Result<()> {
        self.symlink_as(&ROOT, start, start, target, path)
    }

    /// [`symlink`](Vfs::symlink) as `creds`. Where a link's target has to
    /// exist, it is looked up from `cwd`.
    pub fn symlink_as(
        &self,
        creds: &Credentials,
        cwd: &Arc<Location>,
        start: &Arc<Location>,
        target: &str,
        path: &str,
    ) -> Result<()> {
        let (directory, name) = self.resolve_parent_as(creds, start, path)?;
        let parent = directory.inode.metadata();
        self.writable(parent.device)?;
        creds.check(&parent, WRITE | EXECUTE)?;
        let find = || {
            self.resolve_as(creds, cwd, target, true)
                .map(|found| found.inode.clone())
        };
        let object = directory.inode.symlink_object(name, &find);
        if let Some(linked) = object {
            return linked.map(|_| ());
        }
        let inode = directory.inode.symlink(name, target)?;
        let (uid, gid, _) = creds.new_owner(&parent);
        Self::own(&inode, uid, gid)
    }

    /// Give the file at `existing` the new name `path`.
    pub fn link(&self, start: &Arc<Location>, existing: &str, path: &str) -> Result<()> {
        self.link_as(&ROOT, start, existing, start, path, false)
    }

    /// `linkat` as `creds`: `existing` (from `from`, following a link at
    /// its end with `follow`) gets the name `path` (from `to`).
    pub fn link_as(
        &self,
        creds: &Credentials,
        from: &Arc<Location>,
        existing: &str,
        to: &Arc<Location>,
        path: &str,
        follow: bool,
    ) -> Result<()> {
        let target = self.resolve_as(creds, from, existing, follow)?;
        let (directory, name) = self.resolve_parent_as(creds, to, path)?;
        let parent = directory.inode.metadata();
        self.writable(parent.device)?;
        creds.check(&parent, WRITE | EXECUTE)?;
        directory.inode.link(name, &target.inode)
    }

    /// `rename`: move `old` to `new` on the same file system, replacing
    /// what `new` names (a file by a file, an empty directory by a
    /// directory).
    pub fn rename(
        &self,
        old_start: &Arc<Location>,
        old: &str,
        new_start: &Arc<Location>,
        new: &str,
    ) -> Result<()> {
        self.rename_as(&ROOT, old_start, old, new_start, new)
    }

    /// [`rename`](Vfs::rename) as `creds`: removing the old name (and a
    /// name it replaces) and making the new one have to be allowed, and a
    /// directory that moves to another parent has to be writable itself.
    pub fn rename_as(
        &self,
        creds: &Credentials,
        old_start: &Arc<Location>,
        old: &str,
        new_start: &Arc<Location>,
        new: &str,
    ) -> Result<()> {
        let (from, name) = self.resolve_parent_as(creds, old_start, old)?;
        let (to, new_name) = self.resolve_parent_as(creds, new_start, new)?;
        let source = from.inode.lookup(name)?.metadata();
        self.writable(source.device)?;
        creds.may_remove(&from.inode.metadata(), &source)?;
        let target_directory = to.inode.metadata();
        match to.inode.lookup(new_name) {
            Ok(replaced) => creds.may_remove(&target_directory, &replaced.metadata())?,
            Err(_) => creds.check(&target_directory, WRITE | EXECUTE)?,
        }
        if source.kind == FileType::Directory && from.identity() != to.identity() {
            creds.check(&source, WRITE)?;
        }
        if from.inode.metadata().device != to.inode.metadata().device {
            return Err(Errno::EXDEV);
        }
        let identity = (source.device, source.inode);
        if self
            .mounts
            .lock()
            .iter()
            .any(|(at, _, _, _)| *at == identity)
        {
            return Err(Errno::EBUSY);
        }
        if source.kind == FileType::Directory {
            // Not into itself: nothing on the way to the new place is it.
            let mut here = Some(to.clone());
            while let Some(location) = here {
                if location.identity() == identity {
                    return Err(Errno::EINVAL);
                }
                here = location.parent.clone();
            }
        }
        from.inode.rename(name, &to.inode, new_name)
    }

    /// Swap what `old` and `new` name (`renameat2`'s `RENAME_EXCHANGE`),
    /// as `creds`: both names have to exist, both be removable, both on
    /// one file system; a directory may not end up inside itself.
    pub fn exchange_as(
        &self,
        creds: &Credentials,
        old_start: &Arc<Location>,
        old: &str,
        new_start: &Arc<Location>,
        new: &str,
    ) -> Result<()> {
        let (from, name) = self.resolve_parent_as(creds, old_start, old)?;
        let (to, other) = self.resolve_parent_as(creds, new_start, new)?;
        let first = from.inode.lookup(name)?.metadata();
        let second = to.inode.lookup(other)?.metadata();
        self.writable(first.device)?;
        creds.may_remove(&from.inode.metadata(), &first)?;
        creds.may_remove(&to.inode.metadata(), &second)?;
        if from.inode.metadata().device != to.inode.metadata().device {
            return Err(Errno::EXDEV);
        }
        let busy = |identity: (u64, u64)| {
            self.mounts
                .lock()
                .iter()
                .any(|(at, _, _, _)| *at == identity)
        };
        if busy((first.device, first.inode)) || busy((second.device, second.inode)) {
            return Err(Errno::EBUSY);
        }
        // Neither directory into itself: the other's new place is not
        // below it.
        for (moving, into) in [(&first, &to), (&second, &from)] {
            if moving.kind != FileType::Directory {
                continue;
            }
            let mut here = Some((*into).clone());
            while let Some(location) = here {
                if location.identity() == (moving.device, moving.inode) {
                    return Err(Errno::EINVAL);
                }
                here = location.parent.clone();
            }
        }
        from.inode.exchange(name, &to.inode, other)
    }

    /// Remove the name `path`; with `directory`, an empty directory.
    pub fn unlink(&self, start: &Arc<Location>, path: &str, directory: bool) -> Result<()> {
        self.unlink_as(&ROOT, start, path, directory)
    }

    /// [`unlink`](Vfs::unlink) as `creds`.
    pub fn unlink_as(
        &self,
        creds: &Credentials,
        start: &Arc<Location>,
        path: &str,
        directory: bool,
    ) -> Result<()> {
        let (parent, name) = self.resolve_parent_as(creds, start, path)?;
        let child = parent.inode.lookup(name)?.metadata();
        self.writable(parent.inode.metadata().device)?;
        creds.may_remove(&parent.inode.metadata(), &child)?;
        if directory {
            // The directory itself, not what may be mounted on it.
            let metadata = parent.inode.lookup(name)?.metadata();
            let identity = (metadata.device, metadata.inode);
            if self
                .mounts
                .lock()
                .iter()
                .any(|(at, _, _, _)| *at == identity)
            {
                return Err(Errno::EBUSY);
            }
        }
        parent.inode.unlink(name, directory)
    }

    /// What `stat` (with `follow`) or `lstat` reports for `path`.
    pub fn stat(&self, start: &Arc<Location>, path: &str, follow: bool) -> Result<Metadata> {
        self.stat_as(&ROOT, start, path, follow)
    }

    /// [`stat`](Vfs::stat) as `creds`.
    pub fn stat_as(
        &self,
        creds: &Credentials,
        start: &Arc<Location>,
        path: &str,
        follow: bool,
    ) -> Result<Metadata> {
        Ok(self
            .resolve_as(creds, start, path, follow)?
            .inode
            .metadata())
    }

    /// The path of `location` from the root, as `getcwd` reports it.
    pub fn path_of(&self, location: &Arc<Location>) -> Result<String> {
        self.path_within(location, None)
    }

    /// The path of `location` from `root` (a process's root directory),
    /// as `getcwd` gives it; one outside `root` starts with
    /// `(unreachable)`, as on Linux.
    pub fn path_within(&self, location: &Arc<Location>, root: Option<&Root>) -> Result<String> {
        let mut names = Vec::new();
        let mut here = location.clone();
        let mut reached = root.is_none();
        while let Some(parent) = here.parent.clone() {
            if root.is_some_and(|root| Arc::ptr_eq(&here.inode, &root.0.inode)) {
                reached = true;
                break;
            }
            let identity = here.identity();
            let mut index = 2;
            let name = loop {
                let Some(entry) = parent.inode.read_dir(index)? else {
                    return Err(Errno::ENOENT);
                };
                let child = self.crossed(parent.inode.lookup(&entry.name)?);
                let metadata = child.metadata();
                if (metadata.device, metadata.inode) == identity {
                    break entry.name;
                }
                index += 1;
            };
            names.push(name);
            here = parent;
        }
        if root.is_some_and(|root| Arc::ptr_eq(&here.inode, &root.0.inode)) {
            reached = true;
        }
        if names.is_empty() {
            return Ok(String::from(if reached { "/" } else { "(unreachable)/" }));
        }
        let mut path = String::from(if reached { "" } else { "(unreachable)" });
        for name in names.iter().rev() {
            path.push('/');
            path.push_str(name);
        }
        Ok(path)
    }
}

/// Where a seek is measured from.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Whence {
    Start,
    Current,
    End,
    /// `SEEK_DATA`, `SEEK_HOLE`: the next data, or hole, at or after the
    /// offset. Every byte of a file is data and its end the only hole, as
    /// Linux has it for file systems that do not keep holes.
    Data,
    Hole,
}

/// An open file: what a file descriptor refers to. Descriptors that were
/// duplicated share one, and with it the offset.
pub struct OpenFile {
    location: Arc<Location>,
    options: OpenOptions,
    /// The file system of the file, counted in `OPEN_ON`. Kept, because
    /// the last reference may go where nothing may sleep (a descriptor
    /// table's lock), and asking the file system might.
    device: u64,
    offset: Mutex<u64>,
}

impl Drop for OpenFile {
    fn drop(&mut self) {
        let mut open = OPEN_ON.lock();
        if let Some(count) = open.get_mut(&self.device) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                open.remove(&self.device);
            }
        }
    }
}

impl OpenFile {
    pub fn location(&self) -> &Arc<Location> {
        &self.location
    }

    /// Where the next read or write goes.
    pub fn position(&self) -> u64 {
        *self.offset.lock()
    }

    pub fn inode(&self) -> &Arc<dyn Inode> {
        &self.location.inode
    }

    pub fn options(&self) -> OpenOptions {
        self.options
    }

    /// Read at the offset and move it on.
    pub fn read(&self, buffer: &mut [u8]) -> Result<usize> {
        if !self.options.read {
            return Err(Errno::EBADF);
        }
        let at = self.reserve(buffer.len() as u64);
        let read = self.location.inode.read_at(at, buffer);
        self.settle(at, buffer.len() as u64, *read.as_ref().unwrap_or(&0) as u64);
        read
    }

    /// Take `len` bytes from the offset for a read or a write: the calls
    /// of one description at once get ranges one after the other, as on
    /// Linux. The lock is not held across the file system's work (which
    /// may wait for a disk, or take locks of its own, as `/proc` does).
    fn reserve(&self, len: u64) -> u64 {
        let mut offset = self.offset.lock();
        let at = *offset;
        *offset = at.saturating_add(len);
        at
    }

    /// The call that reserved `len` bytes at `at` did `done`: what it did
    /// not use goes back, unless the offset moved since (another call
    /// took the bytes after, or `lseek` put it elsewhere).
    fn settle(&self, at: u64, len: u64, done: u64) {
        let mut offset = self.offset.lock();
        if *offset == at.saturating_add(len) {
            *offset = at + done;
        }
    }

    /// Write at the offset (at the end, when opened for appending) and
    /// move it on.
    pub fn write(&self, data: &[u8]) -> Result<usize> {
        if !self.options.write {
            return Err(Errno::EBADF);
        }
        if self.options.append {
            let at = self.location.inode.metadata().size;
            let written = self.location.inode.write_at(at, data)?;
            *self.offset.lock() = at + written as u64;
            return Ok(written);
        }
        let at = self.reserve(data.len() as u64);
        let written = self.location.inode.write_at(at, data);
        self.settle(
            at,
            data.len() as u64,
            *written.as_ref().unwrap_or(&0) as u64,
        );
        written
    }

    /// Read at `position` without moving the offset.
    pub fn read_at(&self, position: u64, buffer: &mut [u8]) -> Result<usize> {
        if !self.options.read {
            return Err(Errno::EBADF);
        }
        self.location.inode.read_at(position, buffer)
    }

    /// Write at `position` without moving the offset. A file opened for
    /// appending is appended to wherever `position` says, as Linux does
    /// (`pwrite` on an `O_APPEND` file).
    pub fn write_at(&self, position: u64, data: &[u8]) -> Result<usize> {
        if !self.options.write {
            return Err(Errno::EBADF);
        }
        let position = if self.options.append {
            self.location.inode.metadata().size
        } else {
            position
        };
        self.location.inode.write_at(position, data)
    }

    /// Move the offset; returns the new one.
    pub fn seek(&self, offset: i64, whence: Whence) -> Result<u64> {
        let kind = self.location.inode.kind();
        if matches!(kind, FileType::Fifo | FileType::Socket) {
            return Err(Errno::ESPIPE);
        }
        let mut current = self.offset.lock();
        if matches!(whence, Whence::Data | Whence::Hole) {
            let size = self.location.inode.metadata().size;
            if offset < 0 || offset as u64 >= size {
                return Err(Errno::ENXIO);
            }
            *current = if whence == Whence::Data {
                offset as u64
            } else {
                size
            };
            return Ok(*current);
        }
        let base = match whence {
            Whence::Start => 0,
            Whence::Current => *current as i64,
            _ => self.location.inode.metadata().size as i64,
        };
        let new = base
            .checked_add(offset)
            .filter(|&new| new >= 0)
            .ok_or(Errno::EINVAL)?;
        *current = new as u64;
        Ok(*current)
    }

    /// The next directory entries, for `getdents64`: the offset counts
    /// entries. `fits` says whether one more entry fits the caller's
    /// buffer; reading stops at the first that does not.
    pub fn read_dir(&self, mut fits: impl FnMut(&DirEntry) -> bool) -> Result<Vec<DirEntry>> {
        let start = *self.offset.lock();
        let mut at = start;
        let mut entries = Vec::new();
        while let Some(entry) = self.location.inode.read_dir(at as usize)? {
            if !fits(&entry) {
                break;
            }
            entries.push(entry);
            at += 1;
        }
        let mut offset = self.offset.lock();
        *offset = (*offset).max(at);
        Ok(entries)
    }
}
