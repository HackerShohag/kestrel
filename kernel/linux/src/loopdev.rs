// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Loop devices: a block device whose blocks are a file's bytes, as
//! Linux's `loop` driver has them.
//!
//! `/dev/loop-control` (character device 10:237) hands out free devices
//! (`LOOP_CTL_GET_FREE`) and adds or removes them; `/dev/loopN` (block
//! device 7:N) is bound to a file with `LOOP_SET_FD` or `LOOP_CONFIGURE`
//! and then reads and writes that file, from an offset and up to a size
//! limit. What Linux shows of a device under `/sys/block/loopN` (`size`,
//! `ro`, and while bound `loop/backing_file`, `offset`, `sizelimit`,
//! `autoclear`, `partscan`, `dio`) is written there at each change.
//!
//! With `LO_FLAGS_PARTSCAN` (and on `BLKRRPART`) the device's MBR
//! partition table is read: each primary partition becomes `/dev/loopNpM`,
//! a block device of Linux's extended major (259) that reads and writes
//! that part of the device, and `/sys/block/loopN/loopNpM` says where it
//! is. GPT tables and logical partitions are not read.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use kestrel_core::sync::SpinLock;
use kestrel_vfs::vfs::{OpenFile, OpenOptions};
use kestrel_vfs::{Errno, FileType, Metadata, Result, Vfs, Whence};

use crate::file::File;

/// The block devices' major number, and the control device's numbers.
pub const MAJOR: u32 = 7;
pub const CONTROL: (u32, u32) = (10, 237);
/// Devices there are from boot on, as with Linux's default.
pub const INITIAL: u32 = 8;

const LO_FLAGS_READ_ONLY: u32 = 1;
const LO_FLAGS_AUTOCLEAR: u32 = 4;
const LO_FLAGS_PARTSCAN: u32 = 8;
const LO_FLAGS_DIRECT_IO: u32 = 16;
/// What `LOOP_SET_STATUS` may set and clear.
const SETTABLE: u32 = LO_FLAGS_AUTOCLEAR | LO_FLAGS_PARTSCAN;
const CLEARABLE: u32 = LO_FLAGS_AUTOCLEAR;

/// Partitions' major: Linux's `BLOCK_EXT_MAJOR`, whose minors
/// `blockdev::ext_minor` hands out to every user of it.
pub const PARTITION_MAJOR: u32 = crate::blocknum::EXT_MAJOR;

/// A partition of a loop device: its number there, and its bytes.
struct Partition {
    device: Arc<Loop>,
    number: u32,
    start: u64,
    length: u64,
}

static PARTITIONS: SpinLock<BTreeMap<u32, Arc<Partition>>> = SpinLock::new(BTreeMap::new());

/// The primary partitions an MBR in `sector` names: number, first sector
/// and sectors. Empty entries, extended ones (whose logical partitions are
/// not read) and GPT's protective one are left out.
fn primary_partitions(sector: &[u8; 512]) -> Vec<(u32, u64, u64)> {
    if sector[510..512] != [0x55, 0xAA] {
        return Vec::new();
    }
    (0..4)
        .filter_map(|index| {
            let entry = &sector[446 + 16 * index..][..16];
            let start = u32::from_le_bytes(entry[8..12].try_into().expect("4 bytes"));
            let count = u32::from_le_bytes(entry[12..16].try_into().expect("4 bytes"));
            let usable = !matches!(entry[4], 0 | 0x05 | 0x0f | 0x85 | 0xee) && count > 0;
            usable.then_some((index as u32 + 1, u64::from(start), u64::from(count)))
        })
        .collect()
}

/// Take away loop device `index`'s partitions: their nodes, `/sys`
/// entries and records.
fn drop_partitions(vfs: &Vfs, index: u32) {
    let gone: Vec<Arc<Partition>> = {
        let mut partitions = PARTITIONS.lock();
        let minors: Vec<u32> = partitions
            .iter()
            .filter(|(_, partition)| partition.device.index == index)
            .map(|(&minor, _)| minor)
            .collect();
        minors
            .into_iter()
            .filter_map(|minor| {
                crate::blockdev::release_ext_minor(minor);
                partitions.remove(&minor)
            })
            .collect()
    };
    let root = vfs.root();
    for partition in gone {
        let name = alloc::format!("loop{index}p{}", partition.number);
        let _ = vfs.unlink(&root, &alloc::format!("/dev/{name}"), false);
        remove_tree(vfs, &alloc::format!("/sys/block/loop{index}/{name}"));
    }
}

/// Read loop device `index`'s partition table again: its partitions are
/// what the table says now.
pub fn scan(vfs: &Vfs, index: u32) -> Result<()> {
    let device = device(index)?;
    drop_partitions(vfs, index);
    let mut sector = [0u8; 512];
    if device.read_at(0, &mut sector)? < 512 {
        return Ok(());
    }
    let size = device.size();
    let root = vfs.root();
    for (number, first, count) in primary_partitions(&sector) {
        let start = first * 512;
        if start >= size {
            continue;
        }
        let length = (count * 512).min(size - start);
        let Some(minor) = crate::blockdev::ext_minor() else {
            return Err(Errno::ENOSPC);
        };
        PARTITIONS.lock().insert(
            minor,
            Arc::new(Partition {
                device: device.clone(),
                number,
                start,
                length,
            }),
        );
        let name = alloc::format!("loop{index}p{number}");
        let node = alloc::format!("/dev/{name}");
        let _ = vfs.unlink(&root, &node, false);
        vfs.make_node(
            &root,
            &node,
            FileType::BlockDevice,
            0o660,
            (PARTITION_MAJOR, minor),
        )?;
        let directory = alloc::format!("/sys/block/loop{index}/{name}");
        let _ = vfs.make_node(&root, &directory, FileType::Directory, 0o755, (0, 0));
        for (file, text) in [
            ("partition", alloc::format!("{number}\n")),
            ("start", alloc::format!("{first}\n")),
            ("size", alloc::format!("{}\n", length / 512)),
            ("dev", alloc::format!("{PARTITION_MAJOR}:{minor}\n")),
        ] {
            write_file(vfs, &alloc::format!("{directory}/{file}"), &text);
        }
    }
    Ok(())
}

/// `BLKRRPART` on loop device `index`: only for one scanned for partitions
/// (`EINVAL` otherwise, as Linux says for a disk without them).
pub fn rescan(vfs: &Vfs, index: u32) -> Result<()> {
    let scans = device(index)?
        .binding
        .lock()
        .as_ref()
        .is_some_and(|binding| binding.flags & LO_FLAGS_PARTSCAN != 0);
    if !scans {
        return Err(Errno::EINVAL);
    }
    scan(vfs, index)
}

/// `/dev/loopNpM` opened.
pub struct PartitionFile {
    partition: Arc<Partition>,
    node: OpenFile,
    position: SpinLock<u64>,
}

/// Open partition `minor` through `node`.
/// Whether `minor` (under [`PARTITION_MAJOR`]) is a loop device's
/// partition.
pub fn is_partition(minor: u32) -> bool {
    PARTITIONS.lock().contains_key(&minor)
}

pub fn open_partition(minor: u32, node: OpenFile) -> Result<Arc<dyn File>> {
    let partition = PARTITIONS.lock().get(&minor).cloned().ok_or(Errno::ENXIO)?;
    Ok(Arc::new(PartitionFile {
        partition,
        node,
        position: SpinLock::new(0),
    }))
}

impl PartitionFile {
    /// How much of `len` bytes at `offset` lies in the partition.
    fn within(&self, offset: u64, len: usize) -> usize {
        (len as u64).min(self.partition.length.saturating_sub(offset)) as usize
    }
}

impl File for PartitionFile {
    fn read(&self, buffer: &mut [u8]) -> Result<usize> {
        let at = *self.position.lock();
        let read = self.read_at(at, buffer)?;
        *self.position.lock() = at + read as u64;
        Ok(read)
    }

    fn write(&self, data: &[u8]) -> Result<usize> {
        let at = *self.position.lock();
        let wrote = self.write_at(at, data)?;
        *self.position.lock() = at + wrote as u64;
        Ok(wrote)
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize> {
        let len = self.within(offset, buffer.len());
        self.partition
            .device
            .read_at(self.partition.start + offset, &mut buffer[..len])
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> Result<usize> {
        let len = self.within(offset, data.len());
        if len == 0 && !data.is_empty() {
            return Err(Errno::ENOSPC);
        }
        self.partition
            .device
            .write_at(self.partition.start + offset, &data[..len])
    }

    fn seek(&self, offset: i64, whence: Whence) -> Result<u64> {
        let mut position = self.position.lock();
        let base = match whence {
            Whence::Start => 0,
            Whence::Current => *position as i64,
            Whence::End => self.partition.length as i64,
            _ => return Err(Errno::EINVAL),
        };
        let at = base
            .checked_add(offset)
            .filter(|&at| at >= 0)
            .ok_or(Errno::EINVAL)?;
        *position = at as u64;
        Ok(*position)
    }

    fn metadata(&self) -> Metadata {
        Metadata {
            size: self.partition.length,
            ..self.node.inode().metadata()
        }
    }

    fn vfs(&self) -> Option<&OpenFile> {
        Some(&self.node)
    }
}

/// A bound device's file and how it is used.
#[derive(Clone)]
struct Binding {
    file: Arc<dyn File>,
    offset: u64,
    /// 0: up to the end of the file.
    size_limit: u64,
    flags: u32,
    /// What `LOOP_SET_STATUS` named it (`lo_file_name`).
    name: [u8; 64],
    block_size: u32,
    /// The size, as it was when bound or `LOOP_SET_CAPACITY` last looked.
    size: u64,
}

impl Binding {
    fn measure(&self) -> u64 {
        let length = self.file.metadata().size.saturating_sub(self.offset);
        if self.size_limit == 0 {
            length
        } else {
            length.min(self.size_limit)
        }
    }
}

/// A loop device.
pub struct Loop {
    pub index: u32,
    binding: SpinLock<Option<Binding>>,
}

static DEVICES: SpinLock<BTreeMap<u32, Arc<Loop>>> = SpinLock::new(BTreeMap::new());

/// Make loop device `index` and its node `/dev/loopN` (and its `/sys`
/// entry). `EEXIST` if it is there already.
pub fn add(vfs: &Vfs, index: u32) -> Result<()> {
    if index >= 1 << 20 {
        return Err(Errno::EINVAL);
    }
    {
        let mut devices = DEVICES.lock();
        if devices.contains_key(&index) {
            return Err(Errno::EEXIST);
        }
        devices.insert(
            index,
            Arc::new(Loop {
                index,
                binding: SpinLock::new(None),
            }),
        );
    }
    let root = vfs.root();
    let path = alloc::format!("/dev/loop{index}");
    if vfs.stat(&root, &path, false).is_err() {
        vfs.make_node(&root, &path, FileType::BlockDevice, 0o660, (MAJOR, index))?;
    }
    publish(vfs, index, None);
    Ok(())
}

/// Take device `index` away (`EBUSY` while it is bound).
pub fn remove(vfs: &Vfs, index: u32) -> Result<()> {
    let mut devices = DEVICES.lock();
    let device = devices.get(&index).ok_or(Errno::ENODEV)?;
    if device.binding.lock().is_some() {
        return Err(Errno::EBUSY);
    }
    devices.remove(&index);
    drop(devices);
    let root = vfs.root();
    let _ = vfs.unlink(&root, &alloc::format!("/dev/loop{index}"), false);
    remove_tree(vfs, &alloc::format!("/sys/block/loop{index}"));
    Ok(())
}

/// The first device that is not bound, made if every one is.
pub fn free(vfs: &Vfs) -> Result<u32> {
    let (found, next) = {
        let devices = DEVICES.lock();
        let found = devices
            .values()
            .find(|device| device.binding.lock().is_none())
            .map(|device| device.index);
        (found, devices.keys().next_back().map_or(0, |last| last + 1))
    };
    match found {
        Some(index) => Ok(index),
        None => add(vfs, next).map(|()| next),
    }
}

/// The device a node numbered `minor` stands for.
pub fn device(minor: u32) -> Result<Arc<Loop>> {
    DEVICES.lock().get(&minor).cloned().ok_or(Errno::ENXIO)
}

fn write_file(vfs: &Vfs, path: &str, text: &str) {
    let root = vfs.root();
    let options = OpenOptions {
        write: true,
        create: true,
        truncate: true,
        permissions: 0o444,
        ..OpenOptions::default()
    };
    if let Ok(file) = vfs.open(&root, path, options) {
        let _ = file.write(text.as_bytes());
    }
}

fn remove_tree(vfs: &Vfs, path: &str) {
    let root = vfs.root();
    for name in [
        "size",
        "ro",
        "queue/logical_block_size",
        "queue/dma_alignment",
    ] {
        let _ = vfs.unlink(&root, &alloc::format!("{path}/{name}"), false);
    }
    let _ = vfs.unlink(&root, &alloc::format!("{path}/queue"), true);
    remove_loop_directory(vfs, path);
    let _ = vfs.unlink(&root, path, true);
}

fn remove_loop_directory(vfs: &Vfs, path: &str) {
    let root = vfs.root();
    for name in [
        "backing_file",
        "offset",
        "sizelimit",
        "autoclear",
        "partscan",
        "dio",
    ] {
        let _ = vfs.unlink(&root, &alloc::format!("{path}/loop/{name}"), false);
    }
    let _ = vfs.unlink(&root, &alloc::format!("{path}/loop"), true);
}

/// `/sys/block/NAME/queue`, as every block device has it: its logical
/// block size and the alignment its DMA needs (none to speak of).
pub fn queue(vfs: &Vfs, base: &str, block_size: u32) {
    let root = vfs.root();
    let directory = alloc::format!("{base}/queue");
    if vfs.stat(&root, &directory, true).is_err() {
        let _ = vfs.make_node(&root, &directory, FileType::Directory, 0o755, (0, 0));
    }
    write_file(
        vfs,
        &alloc::format!("{directory}/logical_block_size"),
        &alloc::format!("{block_size}\n"),
    );
    write_file(vfs, &alloc::format!("{directory}/dma_alignment"), "511\n");
}

/// Write what `/sys/block/loopN` shows of device `index`.
fn publish(vfs: &Vfs, index: u32, binding: Option<&Binding>) {
    let root = vfs.root();
    let base = alloc::format!("/sys/block/loop{index}");
    for directory in ["/sys/block", base.as_str()] {
        if vfs.stat(&root, directory, true).is_err() {
            let _ = vfs.make_node(&root, directory, FileType::Directory, 0o755, (0, 0));
        }
    }
    let size = binding.map_or(0, |binding| binding.size / 512);
    let read_only = binding.is_some_and(|binding| binding.flags & LO_FLAGS_READ_ONLY != 0);
    write_file(
        vfs,
        &alloc::format!("{base}/size"),
        &alloc::format!("{size}\n"),
    );
    write_file(
        vfs,
        &alloc::format!("{base}/ro"),
        if read_only { "1\n" } else { "0\n" },
    );
    let block_size = binding.map_or(512, |binding| binding.block_size);
    queue(vfs, &base, block_size);
    let Some(binding) = binding else {
        remove_loop_directory(vfs, &base);
        return;
    };
    let directory = alloc::format!("{base}/loop");
    if vfs.stat(&root, &directory, true).is_err() {
        let _ = vfs.make_node(&root, &directory, FileType::Directory, 0o755, (0, 0));
    }
    let flag = |bit: u32| {
        if binding.flags & bit != 0 {
            "1\n"
        } else {
            "0\n"
        }
    };
    let backing = binding.file.describe(vfs);
    let entries: [(&str, String); 6] = [
        ("backing_file", alloc::format!("{backing}\n")),
        ("offset", alloc::format!("{}\n", binding.offset)),
        ("sizelimit", alloc::format!("{}\n", binding.size_limit)),
        ("autoclear", String::from(flag(LO_FLAGS_AUTOCLEAR))),
        ("partscan", String::from(flag(LO_FLAGS_PARTSCAN))),
        ("dio", String::from(flag(LO_FLAGS_DIRECT_IO))),
    ];
    for (name, text) in entries {
        write_file(vfs, &alloc::format!("{directory}/{name}"), &text);
    }
}

/// Where the old `struct loop_info` has its fields: `lo_device` and
/// `lo_rdevice` are `__kernel_old_dev_t`, an `unsigned long` on x86-64 and
/// an `unsigned int` in the generic layout AArch64 uses.
#[cfg(not(target_arch = "aarch64"))]
mod old {
    pub const SIZE: usize = 168;
    pub const DEVICE: usize = 8;
    pub const DEVICE_LEN: usize = 8;
    pub const INODE: usize = 16;
    pub const RDEVICE: usize = 24;
    pub const OFFSET: usize = 32;
    pub const FLAGS: usize = 44;
    pub const NAME: usize = 48;
}
#[cfg(target_arch = "aarch64")]
mod old {
    pub const SIZE: usize = 160;
    pub const DEVICE: usize = 4;
    pub const DEVICE_LEN: usize = 4;
    pub const INODE: usize = 8;
    pub const RDEVICE: usize = 16;
    pub const OFFSET: usize = 20;
    pub const FLAGS: usize = 32;
    pub const NAME: usize = 36;
}

/// The size of the old `struct loop_info` here.
pub const OLD_INFO_SIZE: usize = old::SIZE;

/// `struct loop_info64` as Linux lays it out (232 bytes).
pub struct Info {
    pub offset: u64,
    pub size_limit: u64,
    pub flags: u32,
    pub name: [u8; 64],
}

impl Info {
    pub const SIZE: usize = 232;

    pub fn from_bytes(bytes: &[u8]) -> Info {
        let long = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"));
        let mut name = [0u8; 64];
        name.copy_from_slice(&bytes[56..120]);
        Info {
            offset: long(24),
            size_limit: long(32),
            flags: u32::from_le_bytes(bytes[52..56].try_into().expect("4 bytes")),
            name,
        }
    }

    /// The old `struct loop_info`: an int offset, no limit.
    pub fn from_old_bytes(bytes: &[u8]) -> Info {
        let int = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"));
        let mut name = [0u8; 64];
        name.copy_from_slice(&bytes[old::NAME..old::NAME + 64]);
        Info {
            offset: u64::from(int(old::OFFSET)),
            size_limit: 0,
            flags: int(old::FLAGS),
            name,
        }
    }
}

impl Loop {
    fn bound(&self) -> Result<Binding> {
        self.binding.lock().clone().ok_or(Errno::ENXIO)
    }

    /// The bytes the device holds now (0 while unbound).
    pub fn size(&self) -> u64 {
        self.binding
            .lock()
            .as_ref()
            .map_or(0, |binding| binding.size)
    }

    pub fn block_size(&self) -> u32 {
        self.binding
            .lock()
            .as_ref()
            .map_or(512, |binding| binding.block_size)
    }

    /// `LOOP_SET_FD` and `LOOP_CONFIGURE`: bind `file`, read-only if it is
    /// open only for reading or `read_only` asks.
    pub fn bind(
        &self,
        vfs: &Vfs,
        file: Arc<dyn File>,
        writable: bool,
        info: Option<&Info>,
        block_size: u32,
    ) -> Result<()> {
        if !matches!(
            file.metadata().kind,
            FileType::Regular | FileType::BlockDevice
        ) {
            return Err(Errno::EINVAL);
        }
        if block_size != 0 && !valid_block_size(block_size) {
            return Err(Errno::EINVAL);
        }
        let mut binding = self.binding.lock();
        if binding.is_some() {
            return Err(Errno::EBUSY);
        }
        let mut new = Binding {
            file,
            offset: 0,
            size_limit: 0,
            flags: if writable { 0 } else { LO_FLAGS_READ_ONLY },
            name: [0; 64],
            block_size: if block_size == 0 { 512 } else { block_size },
            size: 0,
        };
        if let Some(info) = info {
            new.offset = info.offset;
            new.size_limit = info.size_limit;
            new.flags |= info.flags & (SETTABLE | LO_FLAGS_READ_ONLY | LO_FLAGS_DIRECT_IO);
            new.name = info.name;
        }
        new.size = new.measure();
        *binding = Some(new.clone());
        // Not under the lock: writing /sys walks the mount table, which
        // asks mounted file systems, which may read through this device.
        drop(binding);
        publish(vfs, self.index, Some(&new));
        if new.flags & LO_FLAGS_PARTSCAN != 0 {
            scan(vfs, self.index)?;
        }
        Ok(())
    }

    /// `LOOP_CLR_FD`.
    pub fn unbind(&self, vfs: &Vfs) -> Result<()> {
        // The file goes after the lock: closing it takes the VFS's locks.
        let old = self.binding.lock().take();
        if old.is_none() {
            return Err(Errno::ENXIO);
        }
        drop(old);
        drop_partitions(vfs, self.index);
        publish(vfs, self.index, None);
        Ok(())
    }

    /// `LOOP_CHANGE_FD`: another file of the same size, for a read-only
    /// device only.
    pub fn change(&self, vfs: &Vfs, file: Arc<dyn File>) -> Result<()> {
        let mut binding = self.binding.lock();
        let current = binding.as_mut().ok_or(Errno::ENXIO)?;
        if current.flags & LO_FLAGS_READ_ONLY == 0 {
            return Err(Errno::EINVAL);
        }
        if !matches!(
            file.metadata().kind,
            FileType::Regular | FileType::BlockDevice
        ) || file.metadata().size != current.file.metadata().size
        {
            return Err(Errno::EINVAL);
        }
        let old = core::mem::replace(&mut current.file, file);
        current.size = current.measure();
        let now = current.clone();
        drop(binding);
        // As in `unbind`: the old file goes after the lock.
        drop(old);
        publish(vfs, self.index, Some(&now));
        Ok(())
    }

    /// `LOOP_SET_STATUS` and `LOOP_SET_STATUS64`.
    pub fn set_status(&self, vfs: &Vfs, info: &Info) -> Result<()> {
        let mut binding = self.binding.lock();
        let current = binding.as_mut().ok_or(Errno::ENXIO)?;
        current.offset = info.offset;
        current.size_limit = info.size_limit;
        // As Linux: what may be set comes from `info`, the rest stays, and
        // what may not be cleared stays set.
        let previous = current.flags;
        current.flags = (info.flags & SETTABLE) | (previous & !SETTABLE) | (previous & !CLEARABLE);
        current.name = info.name;
        current.size = current.measure();
        let now = current.clone();
        drop(binding);
        publish(vfs, self.index, Some(&now));
        // Asked for partitions now: they are read.
        if now.flags & LO_FLAGS_PARTSCAN != 0 && previous & LO_FLAGS_PARTSCAN == 0 {
            scan(vfs, self.index)?;
        }
        Ok(())
    }

    /// `LOOP_GET_STATUS64`'s answer.
    pub fn status(&self, own: &Metadata) -> Result<[u8; Info::SIZE]> {
        let binding = self.bound()?;
        let backing = binding.file.metadata();
        let mut out = [0u8; Info::SIZE];
        out[..8].copy_from_slice(&backing.device.to_le_bytes());
        out[8..16].copy_from_slice(&backing.inode.to_le_bytes());
        let rdev = u64::from(own.rdev.0) << 8 | u64::from(own.rdev.1);
        out[16..24].copy_from_slice(&rdev.to_le_bytes());
        out[24..32].copy_from_slice(&binding.offset.to_le_bytes());
        out[32..40].copy_from_slice(&binding.size_limit.to_le_bytes());
        out[40..44].copy_from_slice(&self.index.to_le_bytes());
        out[52..56].copy_from_slice(&binding.flags.to_le_bytes());
        out[56..120].copy_from_slice(&binding.name);
        Ok(out)
    }

    /// The old `LOOP_GET_STATUS`'s answer (`EOVERFLOW` for what an int
    /// cannot hold).
    pub fn old_status(&self, own: &Metadata) -> Result<[u8; old::SIZE]> {
        let binding = self.bound()?;
        let backing = binding.file.metadata();
        if binding.offset > i32::MAX as u64 {
            return Err(Errno::EOVERFLOW);
        }
        let mut out = [0u8; old::SIZE];
        out[..4].copy_from_slice(&self.index.to_le_bytes());
        let rdev = u64::from(own.rdev.0 << 8 | own.rdev.1);
        for (at, value) in [(old::DEVICE, backing.device), (old::RDEVICE, rdev)] {
            out[at..at + old::DEVICE_LEN].copy_from_slice(&value.to_le_bytes()[..old::DEVICE_LEN]);
        }
        out[old::INODE..old::INODE + 8].copy_from_slice(&backing.inode.to_le_bytes());
        out[old::OFFSET..old::OFFSET + 4].copy_from_slice(&(binding.offset as u32).to_le_bytes());
        out[old::FLAGS..old::FLAGS + 4].copy_from_slice(&binding.flags.to_le_bytes());
        out[old::NAME..old::NAME + 64].copy_from_slice(&binding.name);
        Ok(out)
    }

    /// `LOOP_SET_CAPACITY`: the size again, from the file as it is now.
    pub fn refresh(&self, vfs: &Vfs) -> Result<()> {
        let mut binding = self.binding.lock();
        let current = binding.as_mut().ok_or(Errno::ENXIO)?;
        current.size = current.measure();
        let now = current.clone();
        drop(binding);
        publish(vfs, self.index, Some(&now));
        Ok(())
    }

    /// `LOOP_SET_DIRECT_IO`: only with an offset that is whole blocks.
    pub fn set_direct(&self, vfs: &Vfs, on: bool) -> Result<()> {
        let mut binding = self.binding.lock();
        let current = binding.as_mut().ok_or(Errno::ENXIO)?;
        if on {
            if !current.offset.is_multiple_of(u64::from(current.block_size)) {
                return Err(Errno::EINVAL);
            }
            current.flags |= LO_FLAGS_DIRECT_IO;
        } else {
            current.flags &= !LO_FLAGS_DIRECT_IO;
        }
        let now = current.clone();
        drop(binding);
        publish(vfs, self.index, Some(&now));
        Ok(())
    }

    /// `LOOP_SET_BLOCK_SIZE`: a power of two from 512 to a page.
    pub fn set_block_size(&self, size: u64) -> Result<()> {
        let mut binding = self.binding.lock();
        let current = binding.as_mut().ok_or(Errno::ENXIO)?;
        let size = u32::try_from(size).map_err(|_| Errno::EINVAL)?;
        if !valid_block_size(size) {
            return Err(Errno::EINVAL);
        }
        current.block_size = size;
        Ok(())
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize> {
        let Ok(binding) = self.bound() else {
            return Ok(0);
        };
        if offset >= binding.size {
            return Ok(0);
        }
        let len = (buffer.len() as u64).min(binding.size - offset) as usize;
        binding
            .file
            .read_at(binding.offset + offset, &mut buffer[..len])
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> Result<usize> {
        let binding = self.bound().map_err(|_| Errno::ENOSPC)?;
        if binding.flags & LO_FLAGS_READ_ONLY != 0 {
            return Err(Errno::EPERM);
        }
        if data.is_empty() {
            return Ok(0);
        }
        if offset >= binding.size {
            return Err(Errno::ENOSPC);
        }
        let len = (data.len() as u64).min(binding.size - offset) as usize;
        binding.file.write_at(binding.offset + offset, &data[..len])
    }
}

/// A bound loop device as the block layer sees it, for mounting what is
/// on it: whole 4 KiB blocks of the bound file, as big as the device was
/// when it was made.
struct LoopDisk {
    device: Arc<Loop>,
    blocks: u64,
}

impl kestrel_blk::Device for LoopDisk {
    fn blocks(&self) -> u64 {
        self.blocks
    }

    fn submit(
        &self,
        _queue: usize,
        mut request: kestrel_blk::Request,
        done: kestrel_blk::Completion,
    ) {
        let at = request.block * kestrel_blk::BLOCK_SIZE as u64;
        let result = match request.operation {
            kestrel_blk::Operation::Read => {
                // What the file does not hold reads as zeros.
                request.data.fill(0);
                self.device.read_at(at, &mut request.data).map(|_| ())
            }
            kestrel_blk::Operation::Write => {
                let mut done = 0;
                let mut result = Ok(());
                while done < request.data.len() {
                    match self
                        .device
                        .write_at(at + done as u64, &request.data[done..])
                    {
                        Ok(0) => {
                            result = Err(Errno::EIO);
                            break;
                        }
                        Ok(wrote) => done += wrote,
                        Err(error) => {
                            result = Err(error);
                            break;
                        }
                    }
                }
                result
            }
            kestrel_blk::Operation::Flush => Ok(()),
            // Never asked: it says it has neither.
            kestrel_blk::Operation::Discard { .. } | kestrel_blk::Operation::WriteZeroes { .. } => {
                Err(Errno::EOPNOTSUPP)
            }
        };
        done.complete(result.map(|()| request.data));
    }
}

impl Loop {
    /// The device as a disk, for a file system to be mounted from (`ENXIO`
    /// while it is not bound).
    pub fn disk(self: &Arc<Self>) -> Result<Arc<kestrel_blk::Disk>> {
        let size = self.bound()?.size;
        let device = Arc::new(LoopDisk {
            device: self.clone(),
            blocks: size / kestrel_blk::BLOCK_SIZE as u64,
        });
        Ok(Arc::new(kestrel_blk::Disk::new(device)))
    }
}

fn valid_block_size(size: u32) -> bool {
    (512..=4096).contains(&size) && size.is_power_of_two()
}

/// `/dev/loopN` opened.
pub struct LoopFile {
    pub device: Arc<Loop>,
    node: OpenFile,
    position: SpinLock<u64>,
}

/// Open device `minor` through `node`.
pub fn open(minor: u32, node: OpenFile) -> Result<Arc<dyn File>> {
    Ok(Arc::new(LoopFile {
        device: device(minor)?,
        node,
        position: SpinLock::new(0),
    }))
}

impl File for LoopFile {
    fn read(&self, buffer: &mut [u8]) -> Result<usize> {
        let at = *self.position.lock();
        let read = self.device.read_at(at, buffer)?;
        *self.position.lock() = at + read as u64;
        Ok(read)
    }

    fn write(&self, data: &[u8]) -> Result<usize> {
        let at = *self.position.lock();
        let wrote = self.device.write_at(at, data)?;
        *self.position.lock() = at + wrote as u64;
        Ok(wrote)
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize> {
        self.device.read_at(offset, buffer)
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> Result<usize> {
        self.device.write_at(offset, data)
    }

    fn seek(&self, offset: i64, whence: Whence) -> Result<u64> {
        let mut position = self.position.lock();
        let base = match whence {
            Whence::Start => 0,
            Whence::Current => *position as i64,
            Whence::End => self.device.size() as i64,
            _ => return Err(Errno::EINVAL),
        };
        let at = base
            .checked_add(offset)
            .filter(|&at| at >= 0)
            .ok_or(Errno::EINVAL)?;
        *position = at as u64;
        Ok(*position)
    }

    fn metadata(&self) -> Metadata {
        self.node.inode().metadata()
    }

    fn vfs(&self) -> Option<&OpenFile> {
        Some(&self.node)
    }

    fn loop_device(&self) -> Option<&LoopFile> {
        Some(self)
    }
}

/// `/dev/loop-control`.
pub struct Control;

impl File for Control {
    fn metadata(&self) -> Metadata {
        crate::file::device_metadata(CONTROL.0, CONTROL.1)
    }

    fn loop_control(&self) -> bool {
        true
    }
}

/// Devices there are, for tests: index and whether bound.
pub fn devices() -> Vec<(u32, bool)> {
    DEVICES
        .lock()
        .values()
        .map(|device| (device.index, device.binding.lock().is_some()))
        .collect()
}
