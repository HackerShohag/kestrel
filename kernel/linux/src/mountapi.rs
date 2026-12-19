// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The descriptors of Linux's mount API (5.2 on): a file system context
//! (`fsopen`, `fspick`), configured with `fsconfig` and made into a
//! mount that is not attached anywhere yet (`fsmount`, or a copy of a
//! mounted tree from `open_tree`), which `move_mount` attaches.
//!
//! File systems have no options of their own here beyond tmpfs's size:
//! the keys a context is given are kept, `ro` is honoured as the mount's
//! read-only flag, and the rest change nothing.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32};

use kestrel_core::sync::SpinLock;
use kestrel_vfs::{Errno, FileType, Inode, Location, Metadata, Result, Times};

use crate::file::File;

/// What a file system context makes.
pub enum Target {
    /// A new file system of a kind `fsopen` knows.
    New(Kind),
    /// Nothing new: the mount `fspick` picked, found again at `path`
    /// from `start`, to be reconfigured.
    Picked { start: Arc<Location>, path: String },
}

/// The file systems that can be made from a context.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Tmpfs,
    Proc,
    /// The kernel's one configfs tree.
    Configfs,
    /// Mounted from the block device the `source` option names.
    Ext2,
}

impl Kind {
    /// The kind `fsopen` names (`ENODEV` for another).
    pub fn named(name: &[u8]) -> Result<Kind> {
        match name {
            b"tmpfs" | b"ramfs" => Ok(Kind::Tmpfs),
            b"proc" => Ok(Kind::Proc),
            b"configfs" => Ok(Kind::Configfs),
            b"ext2" => Ok(Kind::Ext2),
            _ => Err(Errno::ENODEV),
        }
    }
}

/// A file system context (`fsopen`, `fspick`).
pub struct Context {
    pub target: Target,
    state: SpinLock<State>,
}

#[derive(Default)]
struct State {
    /// The keys `fsconfig` set, with their values.
    options: Vec<(String, Option<String>)>,
    /// Their length joined.
    joined: usize,
    /// The file system made by `FSCONFIG_CMD_CREATE`, and whether it is to
    /// be read-only.
    created: Option<(Arc<dyn Inode>, bool)>,
}

impl Context {
    pub fn new(target: Target) -> Context {
        Context {
            target,
            state: SpinLock::new(State::default()),
        }
    }

    /// `FSCONFIG_SET_*`: keep `key` (with `value`). All of them, joined as
    /// `key=value,key`, have to fit in a page with room for a NUL and a
    /// comma, as Linux's parser for file systems without one of their own
    /// has it (`EINVAL` past that).
    pub fn set(&self, key: String, value: Option<String>) -> Result<()> {
        const PAGE: usize = 4096;
        let mut state = self.state.lock();
        // A context that made its file system takes no more options.
        if state.created.is_some() && matches!(self.target, Target::New(_)) {
            return Err(Errno::EBUSY);
        }
        let size = key.len() + value.as_ref().map_or(0, |value| value.len() + 1);
        if state.joined > PAGE.saturating_sub(2 + size) {
            return Err(Errno::EINVAL);
        }
        state.joined += usize::from(state.joined > 0) + size;
        state.options.push((key, value));
        Ok(())
    }

    /// The options, as `key=value,key` for a file system's parser.
    pub fn options(&self) -> String {
        let state = self.state.lock();
        let mut text = String::new();
        for (key, value) in &state.options {
            if !text.is_empty() {
                text.push(',');
            }
            text.push_str(key);
            if let Some(value) = value {
                text.push('=');
                text.push_str(value);
            }
        }
        text
    }

    /// The `source` option's value: what to mount from.
    pub fn source(&self) -> Option<String> {
        let state = self.state.lock();
        state
            .options
            .iter()
            .rev()
            .find(|(key, _)| key == "source")
            .and_then(|(_, value)| value.clone())
    }

    /// Whether the options ask for read-only (the last of `ro` and `rw`).
    pub fn read_only(&self) -> Option<bool> {
        let state = self.state.lock();
        state
            .options
            .iter()
            .rev()
            .find_map(|(key, _)| match key.as_str() {
                "ro" => Some(true),
                "rw" => Some(false),
                _ => None,
            })
    }

    /// `FSCONFIG_CMD_CREATE` made `root`.
    pub fn set_created(&self, root: Arc<dyn Inode>) -> Result<()> {
        let read_only = self.read_only().unwrap_or(false);
        let mut state = self.state.lock();
        if state.created.is_some() {
            return Err(Errno::EBUSY);
        }
        state.created = Some((root, read_only));
        Ok(())
    }

    /// What `FSCONFIG_CMD_CREATE` made, and whether it is read-only.
    pub fn created(&self) -> Option<(Arc<dyn Inode>, bool)> {
        self.state.lock().created.clone()
    }
}

/// A mount that is not attached anywhere yet (`fsmount`, `open_tree`).
pub struct Detached {
    pub root: Arc<dyn Inode>,
    /// Its flags (`MOUNT_*` of the VFS), which `mount_setattr` changes.
    pub flags: AtomicU32,
    /// `move_mount` attached it: it is the tree's now.
    pub attached: AtomicBool,
}

/// What a descriptor of the mount API is.
pub enum Object {
    Context(Context),
    Detached(Detached),
}

impl File for Object {
    fn metadata(&self) -> Metadata {
        let kind = match self {
            Object::Detached(detached) => detached.root.kind(),
            Object::Context(_) => FileType::Regular,
        };
        Metadata {
            device: 0,
            inode: self as *const Object as usize as u64,
            kind,
            permissions: 0o600,
            links: 1,
            uid: 0,
            gid: 0,
            size: 0,
            rdev: (0, 0),
            times: Times::default(),
        }
    }

    fn mount_object(&self) -> Option<&Object> {
        Some(self)
    }
}

/// `MOUNT_ATTR_*` of the mount API as the VFS's `MOUNT_*` flags (the
/// bits of `mount`'s `MS_*` it keeps); `EINVAL` for a bit it does not
/// know.
pub fn flags_of_attributes(attributes: u64) -> Result<u32> {
    const KNOWN: u64 = 0x1 | 0x2 | 0x4 | 0x8 | 0x70 | 0x80 | 0x20_0000;
    if attributes & !KNOWN != 0 {
        return Err(Errno::EINVAL);
    }
    let mut flags = 0;
    for (attribute, flag) in [
        (0x1, 1),
        (0x2, 2),
        (0x4, 4),
        (0x8, 8),
        (0x10, 0x400),
        (0x20, 1 << 24),
        (0x80, 0x800),
        (0x20_0000, 0x100),
    ] {
        if attributes & attribute != 0 {
            flags |= flag;
        }
    }
    Ok(flags)
}
