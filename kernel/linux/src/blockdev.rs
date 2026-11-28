// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Block device files: a disk of `kestrel-blk` read and written as one
//! long file, as `/dev/ram0` and its kind are on Linux.
//!
//! The kernel registers a disk under a device number ([`register`]); a
//! node with that number opens as a [`BlockFile`]. Reads and writes go
//! through whole blocks: a write that covers part of one reads it first.
//! The size `ioctl`s programs ask (`BLKGETSIZE64` and the rest) are
//! answered by [`BlockFile::ioctl`].

use alloc::collections::BTreeMap;
use alloc::sync::Arc;

use kestrel_blk::{BLOCK_SIZE, Disk};
use kestrel_core::sync::SpinLock;
use kestrel_vfs::{Errno, FileType, Metadata, OpenFile, Result, Whence};

use crate::file::File;

static DISKS: SpinLock<BTreeMap<(u32, u32), Arc<Disk>>> = SpinLock::new(BTreeMap::new());

/// Make `disk` the block device numbered `rdev`.
pub fn register(rdev: (u32, u32), disk: Arc<Disk>) {
    DISKS.lock().insert(rdev, disk);
}

/// The disk of the block device numbered `rdev`, for a file system to be
/// mounted from: a registered disk, or a loop device as it is bound now
/// (`ENXIO` for neither, or an unbound loop device).
pub fn disk(rdev: (u32, u32)) -> Result<Arc<Disk>> {
    if rdev.0 == crate::loopdev::MAJOR {
        return crate::loopdev::device(rdev.1)?.disk();
    }
    DISKS.lock().get(&rdev).cloned().ok_or(Errno::ENXIO)
}

/// Open the block device a node numbered `rdev` stands for (`ENXIO` if
/// there is none), as the open file `node`.
pub fn open(rdev: (u32, u32), node: OpenFile) -> Result<Arc<dyn File>> {
    let disk = DISKS.lock().get(&rdev).cloned().ok_or(Errno::ENXIO)?;
    Ok(Arc::new(BlockFile {
        disk,
        node,
        position: SpinLock::new(0),
    }))
}

pub struct BlockFile {
    disk: Arc<Disk>,
    /// The node it was opened through, which `fstat` reports.
    node: OpenFile,
    position: SpinLock<u64>,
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
        Some(match request {
            BLKGETSIZE64 => Ok(self.size()),
            // In 512-byte sectors.
            BLKGETSIZE => Ok(self.size() / 512),
            BLKSSZGET => Ok(512),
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
