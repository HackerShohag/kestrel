// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Block device files: a disk of `kestrel-blk` read and written as one
//! long file, as `/dev/ram0` and its kind are on Linux.
//!
//! The kernel registers a disk under a device number ([`register`]), or
//! all the disks `kestrel_blk::genhd` lists under Linux's numbers for
//! them ([`sync_disks`], [`crate::blocknum`]); a node with that number
//! opens as a [`BlockFile`]. Reads and writes go through whole blocks: a
//! write that covers part of one reads it first. The size `ioctl`s
//! programs ask (`BLKGETSIZE64` and the rest) are answered by
//! [`BlockFile::ioctl`]. A read-only disk does not open for writing
//! (`EACCES`, as Linux's `bdev_permission`).

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use kestrel_blk::{BLOCK_SIZE, Disk, genhd};
use kestrel_core::sync::{Mutex, SpinLock};
use kestrel_vfs::{Errno, FileType, Metadata, OpenFile, Result, Whence};

use crate::blocknum::Numbering;
use crate::file::File;

struct Registered {
    disk: Arc<Disk>,
    /// The `genhd` name, for disks registered by [`sync_disks`].
    name: Option<String>,
    /// The device's own block size (`BLKSSZGET`).
    logical_block_size: u32,
}

struct Registry {
    disks: BTreeMap<(u32, u32), Registered>,
    numbers: Numbering,
}

static DISKS: SpinLock<Registry> = SpinLock::new(Registry {
    disks: BTreeMap::new(),
    numbers: Numbering::new(),
});

/// Make `disk` the block device numbered `rdev`.
pub fn register(rdev: (u32, u32), disk: Arc<Disk>) {
    DISKS.lock().disks.insert(
        rdev,
        Registered {
            disk,
            name: None,
            logical_block_size: 512,
        },
    );
}

/// What [`sync_disks`] changed: disks and partitions, by name and
/// number, for their nodes in `/dev`.
#[derive(Default, Debug)]
pub struct Changes {
    pub added: Vec<(String, (u32, u32))>,
    pub removed: Vec<(String, (u32, u32))>,
}

/// Bring the registered disks in line with `kestrel_blk::genhd`: every
/// disk and partition it lists gets Linux's number for it, and those it
/// no longer lists are dropped.
pub fn sync_disks() -> Changes {
    let listed = genhd::disks();
    let mut registry = DISKS.lock();
    let gone: Vec<(u32, u32)> = registry
        .disks
        .iter()
        .filter(|(_, entry)| {
            entry
                .name
                .as_ref()
                .is_some_and(|name| !listed.iter().any(|listed| &listed.name == name))
        })
        .map(|(&rdev, _)| rdev)
        .collect();
    let mut removed = Vec::new();
    let mut changes = Changes::default();
    for rdev in gone {
        registry.numbers.release(rdev);
        if let Some(entry) = registry.disks.remove(&rdev) {
            changes
                .removed
                .extend(entry.name.clone().map(|name| (name, rdev)));
            removed.push(entry);
        }
    }
    for entry in &listed {
        let known = registry
            .disks
            .values()
            .any(|known| known.name.as_ref() == Some(&entry.name));
        if known {
            continue;
        }
        let (disk, partition) = match (&entry.parent, &entry.partition) {
            (Some(parent), Some(partition)) => (parent.as_str(), partition.number),
            _ => (entry.name.as_str(), 0),
        };
        let Some(rdev) = registry.numbers.assign(disk, partition) else {
            kestrel_core::warn!("blockdev: no device number left for {}", entry.name);
            continue;
        };
        if registry.disks.contains_key(&rdev) {
            kestrel_core::warn!(
                "blockdev: {} would take {rdev:?}, which is in use",
                entry.name
            );
            registry.numbers.release(rdev);
            continue;
        }
        registry.disks.insert(
            rdev,
            Registered {
                disk: Arc::new(Disk::new(entry.device.clone())),
                name: Some(entry.name.clone()),
                logical_block_size: entry.device.logical_block_size() as u32,
            },
        );
        changes.added.push((entry.name.clone(), rdev));
    }
    drop(registry);
    // Disks dropped outside the lock.
    drop(removed);
    changes
}

/// A minor under `BLOCK_EXT_MAJOR` (259) for a block device that numbers
/// its own (a loop device's partition): every user of the major takes its
/// numbers here, so none is handed out twice.
pub fn ext_minor() -> Option<u32> {
    DISKS.lock().numbers.ext_minor()
}

/// Give back a minor [`ext_minor`] gave.
pub fn release_ext_minor(minor: u32) {
    DISKS
        .lock()
        .numbers
        .release((crate::blocknum::EXT_MAJOR, minor));
}

/// `/proc/partitions`: every disk [`sync_disks`] registered, with its
/// number and its size in 1 KiB blocks, as Linux lists them.
pub fn partitions() -> String {
    use core::fmt::Write;
    let mut out = String::from("major minor  #blocks  name\n\n");
    let registry = DISKS.lock();
    let mut named: Vec<(&String, (u32, u32), u64)> = registry
        .disks
        .iter()
        .filter_map(|(&rdev, entry)| {
            let kib = entry.disk.blocks() * (BLOCK_SIZE as u64 / 1024);
            entry.name.as_ref().map(|name| (name, rdev, kib))
        })
        .collect();
    // In the order genhd lists them: a disk, then its partitions.
    let order = genhd::disks();
    named.sort_by_key(|(name, ..)| order.iter().position(|entry| &entry.name == *name));
    for (name, (major, minor), kib) in named {
        let _ = writeln!(out, "{major:4} {minor:7} {kib:10} {name}");
    }
    out
}

/// The disk of the block device numbered `rdev`, for a file system to be
/// mounted from: a registered disk, or a loop device as it is bound now
/// (`ENXIO` for neither, or an unbound loop device).
pub fn disk(rdev: (u32, u32)) -> Result<Arc<Disk>> {
    if rdev.0 == crate::loopdev::MAJOR {
        return crate::loopdev::device(rdev.1)?.disk();
    }
    DISKS
        .lock()
        .disks
        .get(&rdev)
        .map(|entry| entry.disk.clone())
        .ok_or(Errno::ENXIO)
}

/// Open the block device a node numbered `rdev` stands for (`ENXIO` if
/// there is none), as the open file `node`: `EACCES` for writing to a
/// read-only one.
pub fn open(rdev: (u32, u32), node: OpenFile) -> Result<Arc<dyn File>> {
    let (disk, logical_block_size) = DISKS
        .lock()
        .disks
        .get(&rdev)
        .map(|entry| (entry.disk.clone(), entry.logical_block_size))
        .ok_or(Errno::ENXIO)?;
    if node.options().write && disk.read_only() {
        return Err(Errno::EACCES);
    }
    Ok(Arc::new(BlockFile {
        disk,
        node,
        position: Mutex::new(0),
        logical_block_size,
    }))
}

pub struct BlockFile {
    disk: Arc<Disk>,
    /// The node it was opened through, which `fstat` reports.
    node: OpenFile,
    /// Held across the disk I/O a read or write does, so a sleeping lock.
    position: Mutex<u64>,
    logical_block_size: u32,
}

impl BlockFile {
    fn size(&self) -> u64 {
        self.disk.blocks() * BLOCK_SIZE as u64
    }

    /// Read at `offset`, up to the end of the disk.
    fn read_bytes(&self, offset: u64, buffer: &mut [u8]) -> Result<usize> {
        let size = self.size();
        if offset >= size {
            return Ok(0);
        }
        let len = (buffer.len() as u64).min(size - offset) as usize;
        let block = BLOCK_SIZE as u64;
        let (first, last) = (offset / block, (offset + len as u64 - 1) / block);
        let data = self.disk.read(first, (last - first + 1) as usize)?;
        let start = (offset - first * block) as usize;
        buffer[..len].copy_from_slice(&data[start..start + len]);
        Ok(len)
    }

    /// Write at `offset`, not past the end of the disk (`ENOSPC` when
    /// nothing fits).
    fn write_bytes(&self, offset: u64, data: &[u8]) -> Result<usize> {
        let size = self.size();
        if data.is_empty() {
            return Ok(0);
        }
        if offset >= size {
            return Err(Errno::ENOSPC);
        }
        let len = (data.len() as u64).min(size - offset) as usize;
        let block = BLOCK_SIZE as u64;
        let (first, last) = (offset / block, (offset + len as u64 - 1) / block);
        let count = (last - first + 1) as usize;
        let start = (offset - first * block) as usize;
        // Whole blocks: those only partly covered are read first.
        let mut blocks = if start == 0 && len.is_multiple_of(BLOCK_SIZE) {
            alloc::vec![0; count * BLOCK_SIZE]
        } else {
            self.disk.read(first, count)?
        };
        blocks[start..start + len].copy_from_slice(&data[..len]);
        self.disk.write(first, blocks)?;
        Ok(len)
    }

    /// The block device `ioctl`s: `None` if `request` is not one.
    pub fn ioctl(&self, request: u64) -> Option<Result<u64>> {
        const BLKGETSIZE64: u64 = 0x8008_1272;
        const BLKGETSIZE: u64 = 0x1260;
        const BLKSSZGET: u64 = 0x1268;
        const BLKBSZGET: u64 = 0x8008_1270;
        const BLKFLSBUF: u64 = 0x1261;
        const BLKROGET: u64 = 0x125e;
        Some(match request {
            BLKGETSIZE64 => Ok(self.size()),
            // In 512-byte sectors.
            BLKGETSIZE => Ok(self.size() / 512),
            BLKSSZGET => Ok(u64::from(self.logical_block_size)),
            BLKROGET => Ok(u64::from(self.disk.read_only())),
            BLKBSZGET => Ok(BLOCK_SIZE as u64),
            BLKFLSBUF => self.disk.flush().map(|()| 0),
            _ => return None,
        })
    }
}

impl File for BlockFile {
    fn read(&self, buffer: &mut [u8]) -> Result<usize> {
        let mut position = self.position.lock();
        let read = self.read_bytes(*position, buffer)?;
        *position += read as u64;
        Ok(read)
    }

    fn write(&self, data: &[u8]) -> Result<usize> {
        let mut position = self.position.lock();
        let wrote = self.write_bytes(*position, data)?;
        *position += wrote as u64;
        Ok(wrote)
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize> {
        self.read_bytes(offset, buffer)
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> Result<usize> {
        self.write_bytes(offset, data)
    }

    fn seek(&self, offset: i64, whence: Whence) -> Result<u64> {
        let mut position = self.position.lock();
        let base = match whence {
            Whence::Start => 0,
            Whence::Current => *position as i64,
            Whence::End => self.size() as i64,
            // A device has no holes.
            Whence::Data | Whence::Hole => return Err(Errno::EINVAL),
        };
        let new = base
            .checked_add(offset)
            .filter(|&new| new >= 0)
            .ok_or(Errno::EINVAL)?;
        *position = new as u64;
        Ok(*position)
    }

    fn sync(&self) -> Result<()> {
        self.disk.flush()
    }

    fn metadata(&self) -> Metadata {
        Metadata {
            kind: FileType::BlockDevice,
            ..self.node.inode().metadata()
        }
    }

    fn access_mode(&self) -> u64 {
        let options = self.node.options();
        match (options.read, options.write) {
            (true, false) => 0,
            (false, true) => 1,
            _ => 2,
        }
    }

    fn block_device(&self) -> Option<&BlockFile> {
        Some(self)
    }
}
