// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! A file system in memory: what the initramfs is unpacked into, and the
//! root file system until there is a disk.

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::sync::{Arc, Weak};
use core::sync::atomic::{AtomicU64, Ordering};

use kestrel_core::sync::SpinLock;

use crate::errno::{Errno, Result};
use crate::inode::{
    ATTRIBUTE_FLAGS, Change, DirEntry, FS_IMMUTABLE_FL, FileType, FsStats, Inode, Metadata, Times,
    change_allowed, clock, fixed_by, write_allowed,
};
use crate::sparse::Sparse;

/// The longest name a directory entry may have.
pub const NAME_MAX: usize = 255;

static DEVICES: AtomicU64 = AtomicU64::new(1);

struct Shared {
    device: u64,
    next_inode: AtomicU64,
    /// The most bytes of file data it holds (`tmpfs`'s `size=`), and how
    /// many it holds. Past the limit writes are `ENOSPC`, so that files
    /// cannot take the memory the kernel itself needs.
    limit: u64,
    used: AtomicU64,
    /// What `statfs` says it is: Linux's ramfs or tmpfs.
    magic: u64,
}

/// `statfs` magic numbers.
pub const RAMFS_MAGIC: u64 = 0x8584_58f6;
pub const TMPFS_MAGIC: u64 = 0x0102_1994;

enum Content {
    /// Sparse: a file far larger than memory takes only what it holds.
    File(Sparse),
    Directory {
        entries: BTreeMap<String, Arc<RamInode>>,
        parent: Weak<RamInode>,
    },
    Link(String),
    Node,
    /// What a kernel object shows and takes (a sysfs attribute).
    Attribute(Arc<dyn Attribute>),
}

/// A file whose contents a kernel object makes when it is read, and
/// whose writes it takes, as Linux's sysfs attributes (`show` and
/// `store`). Neither is called with a lock of the file system held, so
/// either may sleep.
pub trait Attribute: Send + Sync {
    /// The file's contents now.
    fn show(&self) -> String;

    /// The same for a file whose reading can fail, as a chip's may: the
    /// error is the reader's. This is what a read calls.
    fn try_show(&self) -> Result<String> {
        Ok(self.show())
    }

    /// Take what was written (one write's bytes). Read-only by default.
    fn store(&self, _text: &str) -> Result<()> {
        Err(Errno::EACCES)
    }
}

/// Add an attribute file `name`, with `permissions`, to `directory`, a
/// directory of a RAM file system (`ENOTDIR` for anything else).
pub fn add_attribute(
    directory: &Arc<dyn Inode>,
    name: &str,
    permissions: u16,
    attribute: Arc<dyn Attribute>,
) -> Result<Arc<dyn Inode>> {
    let directory = RamInode::own(directory).ok_or(Errno::ENOTDIR)?;
    let child = RamInode::make(
        &directory.shared,
        FileType::Regular,
        permissions,
        (0, 0),
        Weak::new(),
    );
    child.state.lock().content = Content::Attribute(attribute);
    directory.insert(name, child.clone())?;
    Ok(child)
}

struct State {
    content: Content,
    permissions: u16,
    uid: u32,
    gid: u32,
    times: Times,
    links: u32,
    /// Set when a directory is being removed: nothing can be added to it
    /// any more.
    removed: bool,
    /// Attribute flags (`chattr`).
    flags: u32,
}

/// A file, directory, link or node of a RAM file system.
pub struct RamInode {
    shared: Arc<Shared>,
    inode: u64,
    kind: FileType,
    rdev: (u32, u32),
    state: SpinLock<State>,
    this: Weak<RamInode>,
}

/// Make a new RAM file system and return its root directory.
pub fn new() -> Arc<dyn Inode> {
    make_root(u64::MAX, RAMFS_MAGIC)
}

/// A `tmpfs`: a RAM file system holding at most `limit` bytes of file
/// data.
pub fn tmpfs(limit: u64) -> Arc<dyn Inode> {
    make_root(limit, TMPFS_MAGIC)
}

fn make_root(limit: u64, magic: u64) -> Arc<dyn Inode> {
    let shared = Arc::new(Shared {
        device: DEVICES.fetch_add(1, Ordering::Relaxed),
        next_inode: AtomicU64::new(1),
        limit,
        used: AtomicU64::new(0),
        magic,
    });
    RamInode::make(&shared, FileType::Directory, 0o755, (0, 0), Weak::new())
}

/// The bytes a `tmpfs` `size=` option (`k`, `m`, `g` suffixes, or `%` of
/// `memory`) in mount data `options` asks for, if it has one.
pub fn size_option(options: &str, memory: u64) -> Option<u64> {
    let value = options
        .split(',')
        .find_map(|option| option.strip_prefix("size="))?;
    let split = value
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(value.len());
    let (digits, unit) = value.split_at(split);
    let number: u64 = digits.parse().ok()?;
    Some(match unit.to_ascii_lowercase().as_str() {
        "" => number,
        "k" => number << 10,
        "m" => number << 20,
        "g" => number << 30,
        "%" => memory / 100 * number,
        _ => return None,
    })
}

impl RamInode {
    fn make(
        shared: &Arc<Shared>,
        kind: FileType,
        permissions: u16,
        rdev: (u32, u32),
        parent: Weak<RamInode>,
    ) -> Arc<RamInode> {
        let content = match kind {
            FileType::Regular => Content::File(Sparse::default()),
            FileType::Directory => Content::Directory {
                entries: BTreeMap::new(),
                parent,
            },
            FileType::Symlink => Content::Link(String::new()),
            _ => Content::Node,
        };
        Arc::new_cyclic(|this| RamInode {
            shared: shared.clone(),
            inode: shared.next_inode.fetch_add(1, Ordering::Relaxed),
            kind,
            rdev,
            state: SpinLock::new(State {
                content,
                permissions: permissions & 0o7777,
                uid: 0,
                gid: 0,
                times: Times::now(),
                links: if kind == FileType::Directory { 2 } else { 1 },
                removed: false,
                flags: 0,
            }),
            this: this.clone(),
        })
    }

    /// The entry `name` of this directory, as a RAM inode.
    fn lookup_own(&self, name: &str) -> Result<Arc<RamInode>> {
        let state = self.state.lock();
        let Content::Directory { entries, .. } = &state.content else {
            return Err(Errno::ENOTDIR);
        };
        entries.get(name).cloned().ok_or(Errno::ENOENT)
    }

    fn own(inode: &Arc<dyn Inode>) -> Option<Arc<RamInode>> {
        let ram = inode.as_any().downcast_ref::<RamInode>()?;
        ram.this.upgrade()
    }

    fn check_name(name: &str) -> Result<()> {
        if name.is_empty() || name == "." || name == ".." || name.contains('/') {
            return Err(Errno::EINVAL);
        }
        if name.len() > NAME_MAX {
            return Err(Errno::ENAMETOOLONG);
        }
        Ok(())
    }

    /// Add `child` as `name` to this directory.
    fn flags(&self) -> u32 {
        self.state.lock().flags
    }

    fn insert(&self, name: &str, child: Arc<RamInode>) -> Result<()> {
        Self::check_name(name)?;
        let mut state = self.state.lock();
        if state.removed {
            return Err(Errno::ENOENT);
        }
        // Nothing is added to an immutable directory.
        if state.flags & FS_IMMUTABLE_FL != 0 {
            return Err(Errno::EPERM);
        }
        let Content::Directory { entries, .. } = &mut state.content else {
            return Err(Errno::ENOTDIR);
        };
        if entries.contains_key(name) {
            return Err(Errno::EEXIST);
        }
        let subdirectory = child.kind == FileType::Directory;
        entries.insert(name.to_string(), child);
        if subdirectory {
            state.links += 1;
        }
        state.times.touch();
        Ok(())
    }
}

impl Inode for RamInode {
    fn metadata(&self) -> Metadata {
        let state = self.state.lock();
        let size = match &state.content {
            Content::File(data) => data.len(),
            Content::Link(target) => target.len() as u64,
            Content::Directory { entries, .. } => entries.len() as u64,
            Content::Node => 0,
            // What Linux's sysfs says of every attribute.
            Content::Attribute(_) => 4096,
        };
        Metadata {
            device: self.shared.device,
            inode: self.inode,
            kind: self.kind,
            permissions: state.permissions,
            links: state.links,
            uid: state.uid,
            gid: state.gid,
            size,
            rdev: self.rdev,
            times: state.times,
        }
    }

    fn kind(&self) -> FileType {
        self.kind
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize> {
        let state = self.state.lock();
        let attribute = match &state.content {
            Content::File(data) => return Ok(data.read_at(offset, buffer)),
            Content::Attribute(attribute) => attribute.clone(),
            _ => return Err(self.not_a_file()),
        };
        drop(state);
        let text = attribute.try_show()?;
        let bytes = text.as_bytes();
        let start = (offset.min(bytes.len() as u64)) as usize;
        let len = buffer.len().min(bytes.len() - start);
        buffer[..len].copy_from_slice(&bytes[start..start + len]);
        Ok(len)
    }

    fn write_at(&self, offset: u64, bytes: &[u8]) -> Result<usize> {
        let mut state = self.state.lock();
        if let Content::Attribute(attribute) = &state.content {
            let attribute = attribute.clone();
            drop(state);
            let text = core::str::from_utf8(bytes).map_err(|_| Errno::EINVAL)?;
            attribute.store(text)?;
            return Ok(bytes.len());
        }
        let flags = state.flags;
        let Content::File(data) = &mut state.content else {
            return Err(self.not_a_file());
        };
        write_allowed(flags, offset, data.len())?;
        // Pages a write adds count against the file system's limit.
        let growth = data.growth(offset, bytes.len());
        if growth > 0 {
            let used = self.shared.used.load(Ordering::Acquire);
            if used.saturating_add(growth) > self.shared.limit {
                return Err(Errno::ENOSPC);
            }
        }
        let before = data.allocated();
        let written = data.write_at(offset, bytes);
        self.shared
            .used
            .fetch_add(data.allocated() - before, Ordering::AcqRel);
        let written = written?;
        state.times.touch();
        Ok(written)
    }

    fn truncate(&self, len: u64) -> Result<()> {
        let mut state = self.state.lock();
        // Opening an attribute with O_TRUNC (`echo 1 > file`) changes
        // nothing, as on sysfs.
        if matches!(state.content, Content::Attribute(_)) {
            return Ok(());
        }
        fixed_by(state.flags)?;
        let Content::File(data) = &mut state.content else {
            return Err(self.not_a_file());
        };
        let before = data.allocated();
        data.truncate(len)?;
        self.shared
            .used
            .fetch_sub(before - data.allocated(), Ordering::AcqRel);
        state.times.touch();
        Ok(())
    }

    fn lookup(&self, name: &str) -> Result<Arc<dyn Inode>> {
        let state = self.state.lock();
        let Content::Directory { entries, .. } = &state.content else {
            return Err(Errno::ENOTDIR);
        };
        entries
            .get(name)
            .map(|child| child.clone() as Arc<dyn Inode>)
            .ok_or(Errno::ENOENT)
    }

    fn create(
        &self,
        name: &str,
        kind: FileType,
        permissions: u16,
        rdev: (u32, u32),
    ) -> Result<Arc<dyn Inode>> {
        if kind == FileType::Symlink {
            return Err(Errno::EINVAL);
        }
        let child = RamInode::make(&self.shared, kind, permissions, rdev, self.this.clone());
        self.insert(name, child.clone())?;
        Ok(child)
    }

    fn symlink(&self, name: &str, target: &str) -> Result<Arc<dyn Inode>> {
        if target.is_empty() {
            return Err(Errno::ENOENT);
        }
        let child = RamInode::make(&self.shared, FileType::Symlink, 0o777, (0, 0), Weak::new());
        child.state.lock().content = Content::Link(target.to_string());
        self.insert(name, child.clone())?;
        Ok(child)
    }

    fn link(&self, name: &str, inode: &Arc<dyn Inode>) -> Result<()> {
        let target = RamInode::own(inode)
            .filter(|target| Arc::ptr_eq(&target.shared, &self.shared))
            .ok_or(Errno::EXDEV)?;
        if target.kind == FileType::Directory {
            return Err(Errno::EPERM);
        }
        fixed_by(target.flags())?;
        self.insert(name, target.clone())?;
        let mut state = target.state.lock();
        state.links += 1;
        state.times.changed = clock();
        Ok(())
    }

    fn unlink(&self, name: &str, directory: bool) -> Result<()> {
        // Never two inodes' locks at once: the child is checked under its
        // own lock, then the name removed under the parent's. Neither may
        // be immutable or append-only.
        fixed_by(self.flags())?;
        let child = self.lookup_own(name)?;
        fixed_by(child.flags())?;
        match (directory, child.kind == FileType::Directory) {
            (true, false) => return Err(Errno::ENOTDIR),
            (false, true) => return Err(Errno::EISDIR),
            (true, true) => {
                let mut state = child.state.lock();
                let empty = matches!(&state.content, Content::Directory { entries, .. } if entries.is_empty());
                if !empty {
                    return Err(Errno::ENOTEMPTY);
                }
                state.removed = true;
            }
            (false, false) => {}
        }
        let removed = {
            let mut state = self.state.lock();
            let Content::Directory { entries, .. } = &mut state.content else {
                return Err(Errno::ENOTDIR);
            };
            // Still the same inode under that name?
            let same = entries
                .get(name)
                .is_some_and(|found| Arc::ptr_eq(found, &child));
            if same {
                entries.remove(name);
                if directory {
                    state.links -= 1;
                }
                state.times.touch();
            }
            same
        };
        let mut state = child.state.lock();
        if !removed {
            state.removed = false;
            return Err(Errno::ENOENT);
        }
        state.links = if directory {
            0
        } else {
            state.links.saturating_sub(1)
        };
        state.times.changed = clock();
        Ok(())
    }

    fn set_attributes(&self, change: &Change) -> Result<()> {
        let mut state = self.state.lock();
        change_allowed(state.flags, change)?;
        let State {
            permissions,
            uid,
            gid,
            times,
            ..
        } = &mut *state;
        change.apply(permissions, uid, gid, times);
        Ok(())
    }

    fn attribute_flags(&self) -> Option<u32> {
        Some(self.flags())
    }

    fn set_attribute_flags(&self, flags: u32) -> Result<()> {
        if flags & !ATTRIBUTE_FLAGS != 0 {
            return Err(Errno::EOPNOTSUPP);
        }
        let mut state = self.state.lock();
        state.flags = flags;
        state.times.changed = clock();
        Ok(())
    }

    fn statfs(&self) -> Result<FsStats> {
        // Without a limit it reports no size, like Linux's ramfs; with one,
        // what it may hold and what is left, like tmpfs.
        let (blocks, free) = if self.shared.limit == u64::MAX {
            (0, 0)
        } else {
            let used = self.shared.used.load(Ordering::Acquire);
            (
                self.shared.limit / 4096,
                self.shared.limit.saturating_sub(used) / 4096,
            )
        };
        Ok(FsStats {
            kind: self.shared.magic,
            block_size: 4096,
            name_max: NAME_MAX as u64,
            blocks,
            free_blocks: free,
            ..FsStats::default()
        })
    }

    fn rename(&self, name: &str, directory: &Arc<dyn Inode>, new_name: &str) -> Result<()> {
        Self::check_name(new_name)?;
        let target = RamInode::own(directory)
            .filter(|target| Arc::ptr_eq(&target.shared, &self.shared))
            .ok_or(Errno::EXDEV)?;
        let child = self.lookup_own(name)?;
        if target.inode == self.inode && name == new_name {
            return Ok(());
        }
        // Out of a directory entries may leave, of an inode that may move,
        // into one that takes entries.
        fixed_by(self.flags())?;
        fixed_by(child.flags())?;
        if target.flags() & FS_IMMUTABLE_FL != 0 {
            return Err(Errno::EPERM);
        }
        if let Ok(existing) = target.lookup_own(new_name) {
            fixed_by(existing.flags())?;
            fixed_by(target.flags())?;
        }
        let moving_directory = child.kind == FileType::Directory;
        if let Ok(existing) = target.lookup_own(new_name) {
            if Arc::ptr_eq(&existing, &child) {
                // Two names of one file: rename does nothing.
                return Ok(());
            }
            match (moving_directory, existing.kind == FileType::Directory) {
                (true, false) => return Err(Errno::ENOTDIR),
                (false, true) => return Err(Errno::EISDIR),
                _ => {}
            }
            target.unlink(new_name, moving_directory)?;
        }
        // Never two inodes' locks at once: out of this directory under its
        // lock, then into the other under its own.
        {
            let mut state = self.state.lock();
            let Content::Directory { entries, .. } = &mut state.content else {
                return Err(Errno::ENOTDIR);
            };
            if !entries
                .get(name)
                .is_some_and(|found| Arc::ptr_eq(found, &child))
            {
                return Err(Errno::ENOENT);
            }
            entries.remove(name);
            if moving_directory {
                state.links -= 1;
            }
            state.times.touch();
        }
        if let Err(error) = target.insert(new_name, child.clone()) {
            // Put it back where it was.
            let _ = self.insert(name, child);
            return Err(error);
        }
        let mut state = child.state.lock();
        if let Content::Directory { parent, .. } = &mut state.content {
            *parent = target.this.clone();
        }
        state.times.changed = clock();
        Ok(())
    }

    fn exchange(&self, name: &str, directory: &Arc<dyn Inode>, other: &str) -> Result<()> {
        let target = RamInode::own(directory)
            .filter(|target| Arc::ptr_eq(&target.shared, &self.shared))
            .ok_or(Errno::EXDEV)?;
        let (first, second) = (self.lookup_own(name)?, target.lookup_own(other)?);
        if Arc::ptr_eq(&first, &second) {
            return Ok(());
        }
        for inode in [self, &target, &first, &second] {
            fixed_by(inode.flags())?;
        }
        let same = target.inode == self.inode;
        let (first_directory, second_directory) = (
            first.kind == FileType::Directory,
            second.kind == FileType::Directory,
        );
        // Each directory's entry changes under its own lock, one after the
        // other: never two inodes' locks at once.
        let swap = |at: &RamInode, entry: &str, was: &Arc<RamInode>, now: &Arc<RamInode>| {
            let mut state = at.state.lock();
            let Content::Directory { entries, .. } = &mut state.content else {
                return Err(Errno::ENOTDIR);
            };
            match entries.get_mut(entry) {
                Some(found) if Arc::ptr_eq(found, was) => *found = now.clone(),
                _ => return Err(Errno::ENOENT),
            }
            // A directory that comes or goes changes the `..` links.
            if !same {
                let (came, went) = (
                    now.kind == FileType::Directory,
                    was.kind == FileType::Directory,
                );
                if came && !went {
                    state.links += 1;
                } else if went && !came {
                    state.links -= 1;
                }
            }
            state.times.touch();
            Ok(())
        };
        swap(self, name, &first, &second)?;
        if let Err(error) = swap(&target, other, &second, &first) {
            let _ = swap(self, name, &second, &first);
            return Err(error);
        }
        if !same {
            for (moved, now_in, is_directory) in [
                (&first, &target.this, first_directory),
                (&second, &self.this, second_directory),
            ] {
                let mut state = moved.state.lock();
                if is_directory && let Content::Directory { parent, .. } = &mut state.content {
                    *parent = now_in.clone();
                }
                state.times.changed = clock();
            }
        }
        Ok(())
    }

    fn read_dir(&self, index: usize) -> Result<Option<DirEntry>> {
        let state = self.state.lock();
        let Content::Directory { entries, parent } = &state.content else {
            return Err(Errno::ENOTDIR);
        };
        let entry = match index {
            0 => DirEntry {
                name: ".".to_string(),
                inode: self.inode,
                kind: FileType::Directory,
            },
            1 => DirEntry {
                name: "..".to_string(),
                inode: parent.upgrade().map_or(self.inode, |parent| parent.inode),
                kind: FileType::Directory,
            },
            _ => match entries.iter().nth(index - 2) {
                Some((name, child)) => DirEntry {
                    name: name.clone(),
                    inode: child.inode,
                    kind: child.kind,
                },
                None => return Ok(None),
            },
        };
        Ok(Some(entry))
    }

    fn read_link(&self) -> Result<String> {
        match &self.state.lock().content {
            Content::Link(target) => Ok(target.clone()),
            _ => Err(Errno::EINVAL),
        }
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

impl Drop for RamInode {
    /// A file's pages go with it, and leave the file system's count.
    fn drop(&mut self) {
        if let Content::File(data) = &self.state.get_mut().content {
            self.shared
                .used
                .fetch_sub(data.allocated(), Ordering::AcqRel);
        }
    }
}
