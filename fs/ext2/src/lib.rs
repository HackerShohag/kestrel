// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The second extended file system, read and written: what `mke2fs`
//! makes and Linux mounts as `ext2`, on any `kestrel-blk` disk.
//!
//! [`mount`] checks the superblock and gives the root directory as an
//! [`Inode`]. Revision 0 and 1, 1, 2 and 4 KiB blocks, the `filetype`,
//! `sparse_super` and `large_file` features. A file system with an
//! incompatible feature Kestrel does not know (extents, 64-bit, a journal
//! to replay) is refused; one with an unknown read-only-compatible feature
//! is mounted read-only. Directories with an htree index read as plain
//! ones, and lose the index flag when changed, as older kernels leave
//! them. Extended attributes are kept but not read.
//!
//! One lock per file system guards its metadata, and every change is
//! written through the block cache to the disk before the operation
//! returns, so that whoever reads the disk afterwards (`fsck`, another
//! mount) sees it. A file that loses its last name while it is open
//! stays until its last handle goes.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod format;

#[cfg(test)]
mod tests;

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;

use kestrel_blk::cache::Cache;
use kestrel_blk::{BLOCK_SIZE as PAGE, Disk};
use kestrel_core::sync::{Mutex, SpinLock};
use kestrel_vfs::inode::{
    ATTRIBUTE_FLAGS, FS_IMMUTABLE_FL, change_allowed, fixed_by, write_allowed,
};
use kestrel_vfs::{Change, DirEntry, Errno, FileType, FsStats, Inode, Metadata, Result, Times};

use format::{
    DIRECT, DOUBLE, DiskInode, Entry, FAST_LINK, GROUP_DESCRIPTOR_SIZE, Group, INCOMPAT_KNOWN,
    INDEX_FLAG, LINK_MAX, NAME_MAX, RO_COMPAT_KNOWN, RO_COMPAT_LARGE_FILE, ROOT, SINGLE,
    SUPERBLOCK_OFFSET, SUPERBLOCK_SIZE, Superblock, TRIPLE,
};

/// `statfs`'s magic number for ext2.
pub const MAGIC: u64 = 0xEF53;

/// Device numbers for `st_dev`, one per mount.
static DEVICES: AtomicU64 = AtomicU64::new(0x4532_0001);

/// Blocks the cache keeps.
const CACHE_BLOCKS: usize = 1024;

/// A mounted ext2 file system.
pub struct Ext2 {
    cache: Cache,
    block_size: usize,
    inode_size: usize,
    device: u64,
    read_only: bool,
    state: Mutex<State>,
    /// The inodes there are handles to, so that one with no name left is
    /// freed only when the last handle goes.
    handles: SpinLock<BTreeMap<u32, Weak<Ext2Inode>>>,
    /// Inodes whose last handle went, to look at in the next operation.
    released: SpinLock<Vec<u32>>,
    this: Weak<Ext2>,
}

struct State {
    sb: Superblock,
    groups: Vec<Group>,
}

/// An inode of a mounted ext2 file system.
pub struct Ext2Inode {
    fs: Arc<Ext2>,
    number: u32,
}

impl Drop for Ext2Inode {
    fn drop(&mut self) {
        self.fs.released.lock().push(self.number);
    }
}

/// Mount the ext2 file system on `disk`; its root directory. `EINVAL`
/// if it is not one Kestrel can use.
pub fn mount(disk: Arc<Disk>) -> Result<Arc<dyn Inode>> {
    let cache = Cache::new(disk, CACHE_BLOCKS, 4);
    let mut raw = alloc::vec![0u8; SUPERBLOCK_SIZE];
    read_through(&cache, SUPERBLOCK_OFFSET, &mut raw)?;
    let sb = Superblock::parse(&raw)?;
    if sb.incompat & !INCOMPAT_KNOWN != 0 {
        return Err(Errno::EINVAL);
    }
    let block_size = sb.block_size();
    let total = sb.blocks_count as u64 * block_size as u64;
    if total > cache.disk().blocks() * PAGE as u64 {
        return Err(Errno::EINVAL);
    }
    let read_only = sb.ro_compat & !RO_COMPAT_KNOWN != 0;
    let descriptors_at = u64::from(sb.first_data_block + 1) * block_size as u64;
    let mut table = alloc::vec![0u8; sb.groups() as usize * GROUP_DESCRIPTOR_SIZE];
    read_through(&cache, descriptors_at, &mut table)?;
    let groups: Vec<Group> = table
        .as_chunks::<GROUP_DESCRIPTOR_SIZE>()
        .0
        .iter()
        .map(|descriptor| Group::parse(descriptor))
        .collect();
    let blocks = sb.blocks_count;
    let table_blocks =
        (sb.inodes_per_group as usize * usize::from(sb.inode_size)).div_ceil(block_size) as u32;
    if groups.iter().any(|group| {
        group.block_bitmap >= blocks
            || group.inode_bitmap >= blocks
            || group.inode_table.saturating_add(table_blocks) > blocks
    }) {
        return Err(Errno::EINVAL);
    }
    let inode_size = usize::from(sb.inode_size);
    let fs = Arc::new_cyclic(|this| Ext2 {
        cache,
        block_size,
        inode_size,
        device: DEVICES.fetch_add(1, Ordering::Relaxed),
        read_only,
        state: Mutex::new(State { sb, groups }),
        handles: SpinLock::new(BTreeMap::new()),
        released: SpinLock::new(Vec::new()),
        this: this.clone(),
    });
    let root = fs.handle(ROOT);
    if root.disk_inode()?.kind() != FileType::Directory {
        return Err(Errno::EINVAL);
    }
    Ok(root)
}

/// Read `buffer.len()` bytes at byte `at` of the disk, through `cache`.
fn read_through(cache: &Cache, at: u64, buffer: &mut [u8]) -> Result<()> {
    let mut done = 0;
    while done < buffer.len() {
        let position = at + done as u64;
        let (page, within) = (position / PAGE as u64, (position % PAGE as u64) as usize);
        let len = (PAGE - within).min(buffer.len() - done);
        cache.read(page, within, &mut buffer[done..done + len])?;
        done += len;
    }
    Ok(())
}

fn seconds(time: Duration) -> u32 {
    time.as_secs().min(u64::from(u32::MAX)) as u32
}

fn now() -> u32 {
    seconds(kestrel_vfs::inode::clock())
}

impl Ext2 {
    fn arc(&self) -> Arc<Ext2> {
        self.this
            .upgrade()
            .expect("a file system outlives its inodes")
    }

    /// A handle to inode `number`: the one there is, or a new one.
    fn handle(&self, number: u32) -> Arc<Ext2Inode> {
        let mut handles = self.handles.lock();
        if let Some(live) = handles.get(&number).and_then(Weak::upgrade) {
            return live;
        }
        let inode = Arc::new(Ext2Inode {
            fs: self.arc(),
            number,
        });
        handles.insert(number, Arc::downgrade(&inode));
        inode
    }

    fn has_handle(&self, number: u32) -> bool {
        self.handles
            .lock()
            .get(&number)
            .is_some_and(|handle| handle.strong_count() > 0)
    }

    fn read_bytes(&self, at: u64, buffer: &mut [u8]) -> Result<()> {
        read_through(&self.cache, at, buffer)
    }

    fn write_bytes(&self, at: u64, data: &[u8]) -> Result<()> {
        if self.read_only {
            return Err(Errno::EROFS);
        }
        let mut done = 0;
        while done < data.len() {
            let position = at + done as u64;
            let (page, within) = (position / PAGE as u64, (position % PAGE as u64) as usize);
            let len = (PAGE - within).min(data.len() - done);
            self.cache.write(page, within, &data[done..done + len])?;
            done += len;
        }
        Ok(())
    }

    fn block_at(&self, block: u32) -> u64 {
        u64::from(block) * self.block_size as u64
    }

    fn read_block(&self, state: &State, block: u32) -> Result<Vec<u8>> {
        if block == 0 || block >= state.sb.blocks_count {
            return Err(Errno::EIO);
        }
        let mut data = alloc::vec![0u8; self.block_size];
        self.read_bytes(self.block_at(block), &mut data)?;
        Ok(data)
    }

    fn write_block(&self, state: &State, block: u32, data: &[u8]) -> Result<()> {
        if block == 0 || block >= state.sb.blocks_count {
            return Err(Errno::EIO);
        }
        self.write_bytes(self.block_at(block), data)
    }

    /// Where inode `number` is on the disk (`EIO` outside the tables).
    fn inode_place(&self, state: &State, number: u32) -> Result<u64> {
        if number == 0 || number > state.sb.inodes_count {
            return Err(Errno::EIO);
        }
        let index = number - 1;
        let group = state
            .groups
            .get((index / state.sb.inodes_per_group) as usize)
            .ok_or(Errno::EIO)?;
        let within = (index % state.sb.inodes_per_group) as u64 * self.inode_size as u64;
        Ok(self.block_at(group.inode_table) + within)
    }

    fn read_inode(&self, state: &State, number: u32) -> Result<DiskInode> {
        let mut raw = alloc::vec![0u8; self.inode_size];
        self.read_bytes(self.inode_place(state, number)?, &mut raw)?;
        Ok(DiskInode::parse(&raw))
    }

    fn write_inode(&self, state: &State, number: u32, inode: &DiskInode) -> Result<()> {
        self.write_bytes(self.inode_place(state, number)?, &inode.to_bytes())
    }

    /// Write the superblock and the group descriptors back (the primary
    /// copies), then everything dirty to the disk.
    fn commit(&self, state: &mut State) -> Result<()> {
        state.sb.wtime = now();
        self.write_bytes(SUPERBLOCK_OFFSET, &state.sb.to_bytes())?;
        let at = self.block_at(state.sb.first_data_block + 1);
        let mut table = alloc::vec![0u8; state.groups.len() * GROUP_DESCRIPTOR_SIZE];
        self.read_bytes(at, &mut table)?;
        for (index, group) in state.groups.iter().enumerate() {
            group.store(&mut table[index * GROUP_DESCRIPTOR_SIZE..]);
        }
        self.write_bytes(at, &table)?;
        self.cache.sync()
    }

    /// Free what the inodes whose last handle went and that have no name
    /// left hold.
    fn reap(&self, state: &mut State) -> Result<()> {
        let released = core::mem::take(&mut *self.released.lock());
        let mut freed = false;
        for number in released {
            if self.has_handle(number) {
                continue;
            }
            self.handles.lock().remove(&number);
            let inode = self.read_inode(state, number)?;
            if inode.links == 0 && inode.mode != 0 && inode.dtime == 0 {
                self.delete(state, number, inode)?;
                freed = true;
            }
        }
        if freed {
            self.commit(state)?;
        }
        Ok(())
    }

    /// Give back inode `number` and everything it holds.
    fn delete(&self, state: &mut State, number: u32, mut inode: DiskInode) -> Result<()> {
        let is_directory = inode.kind() == FileType::Directory;
        if self.has_data_blocks(&inode) {
            self.free_from(state, &mut inode, 0)?;
        }
        inode.size = 0;
        // A time, never 0 or an inode number: a free inode without one is
        // one fsck thinks was lost, and a small one is read as the next
        // inode of ext3's orphan list. (The clock reads 0 until the kernel
        // sets it.)
        inode.dtime = now().max(state.sb.inodes_count.saturating_add(1));
        self.write_inode(state, number, &inode)?;
        self.free_inode(state, number, is_directory)
    }

    /// Whether the block pointers of `inode` are block numbers, not a
    /// symbolic link's target or a device's numbers.
    fn has_data_blocks(&self, inode: &DiskInode) -> bool {
        match inode.kind() {
            FileType::Regular | FileType::Directory => true,
            FileType::Symlink => !inode.is_fast_link(self.block_size),
            _ => false,
        }
    }

    /// The group of block `block`.
    fn group_of_block(&self, state: &State, block: u32) -> usize {
        ((block - state.sb.first_data_block) / state.sb.blocks_per_group) as usize
    }

    /// A free block, from group `goal` on; zeroed.
    fn alloc_block(&self, state: &mut State, goal: usize) -> Result<u32> {
        let count = state.groups.len();
        for step in 0..count {
            let index = (goal + step) % count;
            if state.groups[index].free_blocks == 0 {
                continue;
            }
            let bitmap_block = state.groups[index].block_bitmap;
            let mut bitmap = self.read_block(state, bitmap_block)?;
            let first = state.sb.first_data_block + index as u32 * state.sb.blocks_per_group;
            let in_group = (state.sb.blocks_count - first).min(state.sb.blocks_per_group);
            let Some(bit) = (0..in_group as usize).find(|&bit| !format::bit(&bitmap, bit)) else {
                // The count said there was room: trust the bitmap.
                state.groups[index].free_blocks = 0;
                continue;
            };
            format::set_bit(&mut bitmap, bit, true);
            self.write_block(state, bitmap_block, &bitmap)?;
            state.groups[index].free_blocks -= 1;
            state.sb.free_blocks = state.sb.free_blocks.saturating_sub(1);
            let block = first + bit as u32;
            self.write_block(state, block, &alloc::vec![0u8; self.block_size])?;
            return Ok(block);
        }
        Err(Errno::ENOSPC)
    }

    fn free_block(&self, state: &mut State, block: u32) -> Result<()> {
        if block <= state.sb.first_data_block || block >= state.sb.blocks_count {
            return Err(Errno::EIO);
        }
        let index = self.group_of_block(state, block);
        let bitmap_block = state.groups[index].block_bitmap;
        let mut bitmap = self.read_block(state, bitmap_block)?;
        let bit = ((block - state.sb.first_data_block) % state.sb.blocks_per_group) as usize;
        if format::bit(&bitmap, bit) {
            format::set_bit(&mut bitmap, bit, false);
            self.write_block(state, bitmap_block, &bitmap)?;
            state.groups[index].free_blocks += 1;
            state.sb.free_blocks += 1;
        }
        Ok(())
    }

    /// A free inode, from group `goal` on.
    fn alloc_inode(&self, state: &mut State, goal: usize, directory: bool) -> Result<u32> {
        let count = state.groups.len();
        for step in 0..count {
            let index = (goal + step) % count;
            if state.groups[index].free_inodes == 0 {
                continue;
            }
            let bitmap_block = state.groups[index].inode_bitmap;
            let mut bitmap = self.read_block(state, bitmap_block)?;
            let base = index as u32 * state.sb.inodes_per_group;
            let first_allowed = state.sb.first_inode.saturating_sub(base + 1) as usize;
            let per_group = state.sb.inodes_per_group as usize;
            let Some(bit) = (first_allowed..per_group).find(|&bit| !format::bit(&bitmap, bit))
            else {
                state.groups[index].free_inodes = 0;
                continue;
            };
            format::set_bit(&mut bitmap, bit, true);
            self.write_block(state, bitmap_block, &bitmap)?;
            state.groups[index].free_inodes -= 1;
            if directory {
                state.groups[index].used_dirs += 1;
            }
            state.sb.free_inodes = state.sb.free_inodes.saturating_sub(1);
            return Ok(base + bit as u32 + 1);
        }
        Err(Errno::ENOSPC)
    }

    fn free_inode(&self, state: &mut State, number: u32, directory: bool) -> Result<()> {
        let index = ((number - 1) / state.sb.inodes_per_group) as usize;
        let bitmap_block = state.groups[index].inode_bitmap;
        let mut bitmap = self.read_block(state, bitmap_block)?;
        let bit = ((number - 1) % state.sb.inodes_per_group) as usize;
        if format::bit(&bitmap, bit) {
            format::set_bit(&mut bitmap, bit, false);
            self.write_block(state, bitmap_block, &bitmap)?;
            let group = &mut state.groups[index];
            group.free_inodes += 1;
            if directory {
                group.used_dirs = group.used_dirs.saturating_sub(1);
            }
            state.sb.free_inodes += 1;
        }
        Ok(())
    }

    fn pointers_per_block(&self) -> u64 {
        self.block_size as u64 / 4
    }

    /// The most blocks a file can have.
    fn max_blocks(&self) -> u64 {
        let per = self.pointers_per_block();
        DIRECT as u64 + per + per * per + per * per * per
    }

    /// The disk block of block `logical` of `inode`, or `None` for a
    /// hole. With `goal`, a hole gets a block (and the indirect blocks on
    /// the way), allocated from that group on.
    fn map(
        &self,
        state: &mut State,
        inode: &mut DiskInode,
        logical: u64,
        goal: Option<usize>,
    ) -> Result<Option<u32>> {
        let per = self.pointers_per_block();
        let sectors = (self.block_size / 512) as u32;
        // Which pointer of the inode, and the indexes below it.
        let (slot, path): (usize, Vec<u64>) = if logical < DIRECT as u64 {
            (logical as usize, Vec::new())
        } else if logical - (DIRECT as u64) < per {
            (SINGLE, alloc::vec![logical - DIRECT as u64])
        } else if logical - DIRECT as u64 - per < per * per {
            let rest = logical - DIRECT as u64 - per;
            (DOUBLE, alloc::vec![rest / per, rest % per])
        } else {
            let rest = logical - DIRECT as u64 - per - per * per;
            if rest >= per * per * per {
                return Err(Errno::EFBIG);
            }
            (
                TRIPLE,
                alloc::vec![rest / (per * per), rest / per % per, rest % per],
            )
        };
        let mut block = inode.block[slot];
        if block == 0 {
            let Some(goal) = goal else {
                return Ok(None);
            };
            block = self.alloc_block(state, goal)?;
            inode.block[slot] = block;
            inode.sectors += sectors;
        }
        for index in path {
            let mut table = self.read_block(state, block)?;
            let at = index as usize * 4;
            let mut next = u32::from_le_bytes(table[at..at + 4].try_into().expect("4 bytes"));
            if next == 0 {
                let Some(goal) = goal else {
                    return Ok(None);
                };
                next = self.alloc_block(state, goal)?;
                inode.sectors += sectors;
                table[at..at + 4].copy_from_slice(&next.to_le_bytes());
                self.write_block(state, block, &table)?;
            }
            if next >= state.sb.blocks_count {
                return Err(Errno::EIO);
            }
            block = next;
        }
        Ok(Some(block))
    }

    /// Free the blocks of `inode` from block `from` on, and the indirect
    /// blocks that hold nothing any more.
    fn free_from(&self, state: &mut State, inode: &mut DiskInode, from: u64) -> Result<()> {
        let per = self.pointers_per_block();
        let sectors = (self.block_size / 512) as u32;
        for slot in 0..DIRECT {
            if slot as u64 >= from && inode.block[slot] != 0 {
                self.free_block(state, inode.block[slot])?;
                inode.block[slot] = 0;
                inode.sectors = inode.sectors.saturating_sub(sectors);
            }
        }
        let mut start = DIRECT as u64;
        for (slot, level) in [(SINGLE, 1u32), (DOUBLE, 2), (TRIPLE, 3)] {
            let span = per.pow(level);
            if inode.block[slot] != 0 && start + span > from {
                let first = from.saturating_sub(start);
                if self.free_tree(state, inode, inode.block[slot], level, first)? {
                    self.free_block(state, inode.block[slot])?;
                    inode.block[slot] = 0;
                    inode.sectors = inode.sectors.saturating_sub(sectors);
                }
            }
            start += span;
        }
        Ok(())
    }

    /// Free what the indirect block `table` (of `level`) reaches from
    /// relative block `first` on. Whether it is empty now.
    fn free_tree(
        &self,
        state: &mut State,
        inode: &mut DiskInode,
        table: u32,
        level: u32,
        first: u64,
    ) -> Result<bool> {
        let per = self.pointers_per_block();
        let sectors = (self.block_size / 512) as u32;
        let span = per.pow(level - 1);
        let mut pointers = self.read_block(state, table)?;
        let mut changed = false;
        let mut empty = true;
        for index in 0..per as usize {
            let at = index * 4;
            let pointer = u32::from_le_bytes(pointers[at..at + 4].try_into().expect("4 bytes"));
            if pointer == 0 {
                continue;
            }
            let start = index as u64 * span;
            if start + span <= first {
                empty = false;
                continue;
            }
            let all = if level == 1 {
                true
            } else {
                self.free_tree(
                    state,
                    inode,
                    pointer,
                    level - 1,
                    first.saturating_sub(start),
                )?
            };
            if all {
                self.free_block(state, pointer)?;
                inode.sectors = inode.sectors.saturating_sub(sectors);
                pointers[at..at + 4].copy_from_slice(&0u32.to_le_bytes());
                changed = true;
            } else {
                empty = false;
            }
        }
        if changed && !empty {
            self.write_block(state, table, &pointers)?;
        }
        Ok(empty)
    }

    /// Read from `inode`'s data.
    fn read_data(
        &self,
        state: &mut State,
        inode: &mut DiskInode,
        offset: u64,
        buffer: &mut [u8],
    ) -> Result<usize> {
        if offset >= inode.size {
            return Ok(0);
        }
        let len = (buffer.len() as u64).min(inode.size - offset) as usize;
        let block_size = self.block_size as u64;
        let mut done = 0;
        while done < len {
            let position = offset + done as u64;
            let within = (position % block_size) as usize;
            let chunk = (self.block_size - within).min(len - done);
            match self.map(state, inode, position / block_size, None)? {
                Some(block) => self.read_bytes(
                    self.block_at(block) + within as u64,
                    &mut buffer[done..done + chunk],
                )?,
                None => buffer[done..done + chunk].fill(0),
            }
            done += chunk;
        }
        Ok(len)
    }

    /// Write into `inode`'s data, growing it; what was written (some, if
    /// the disk filled up on the way).
    fn write_data(
        &self,
        state: &mut State,
        number: u32,
        inode: &mut DiskInode,
        offset: u64,
        data: &[u8],
    ) -> Result<usize> {
        let block_size = self.block_size as u64;
        let end = offset.checked_add(data.len() as u64).ok_or(Errno::EFBIG)?;
        if end.div_ceil(block_size) > self.max_blocks() {
            return Err(Errno::EFBIG);
        }
        let goal = ((number - 1) / state.sb.inodes_per_group) as usize;
        let mut done = 0;
        let mut failed = None;
        while done < data.len() {
            let position = offset + done as u64;
            let within = (position % block_size) as usize;
            let chunk = (self.block_size - within).min(data.len() - done);
            let block = match self.map(state, inode, position / block_size, Some(goal)) {
                Ok(Some(block)) => block,
                Ok(None) => unreachable!("a goal maps every block"),
                Err(error) => {
                    failed = Some(error);
                    break;
                }
            };
            self.write_bytes(
                self.block_at(block) + within as u64,
                &data[done..done + chunk],
            )?;
            done += chunk;
        }
        let written_end = offset + done as u64;
        if written_end > inode.size {
            inode.size = written_end;
            if written_end > i32::MAX as u64 {
                state.sb.ro_compat |= RO_COMPAT_LARGE_FILE;
            }
        }
        match failed {
            Some(error) if done == 0 => Err(error),
            _ => Ok(done),
        }
    }

    /// Make `inode` `len` bytes long: blocks past the end go, the rest of
    /// the last block is zeroed so that growing again shows zeros.
    fn resize(&self, state: &mut State, inode: &mut DiskInode, len: u64) -> Result<()> {
        let block_size = self.block_size as u64;
        if len.div_ceil(block_size) > self.max_blocks() {
            return Err(Errno::EFBIG);
        }
        if len < inode.size {
            self.free_from(state, inode, len.div_ceil(block_size))?;
            let within = (len % block_size) as usize;
            if within != 0
                && let Some(block) = self.map(state, inode, len / block_size, None)?
            {
                let zeros = alloc::vec![0u8; self.block_size - within];
                self.write_bytes(self.block_at(block) + within as u64, &zeros)?;
            }
        }
        inode.size = len;
        if len > i32::MAX as u64 {
            state.sb.ro_compat |= RO_COMPAT_LARGE_FILE;
        }
        Ok(())
    }

    /// The entries of directory `inode`, each with the logical block it is
    /// in, free ones left out.
    fn directory(&self, state: &mut State, inode: &mut DiskInode) -> Result<Vec<(u64, Entry)>> {
        let blocks = inode.size / self.block_size as u64;
        let mut out = Vec::new();
        for logical in 0..blocks {
            let Some(block) = self.map(state, inode, logical, None)? else {
                continue;
            };
            let data = self.read_block(state, block)?;
            for entry in format::entries(&data)? {
                if entry.inode != 0 {
                    out.push((logical, entry));
                }
            }
        }
        Ok(out)
    }

    fn find(
        &self,
        state: &mut State,
        directory: &mut DiskInode,
        name: &str,
    ) -> Result<Option<Entry>> {
        Ok(self
            .directory(state, directory)?
            .into_iter()
            .map(|(_, entry)| entry)
            .find(|entry| entry.name == name))
    }

    /// Add the entry `name` for `child` to directory `number`.
    fn add_entry(
        &self,
        state: &mut State,
        number: u32,
        directory: &mut DiskInode,
        name: &str,
        child: u32,
        kind: FileType,
    ) -> Result<()> {
        let needed = format::entry_len(name.len());
        let file_type = format::entry_type(kind);
        let blocks = directory.size / self.block_size as u64;
        directory.flags &= !INDEX_FLAG;
        for logical in 0..blocks {
            let Some(block) = self.map(state, directory, logical, None)? else {
                continue;
            };
            let mut data = self.read_block(state, block)?;
            for entry in format::entries(&data)? {
                let used = if entry.inode == 0 {
                    0
                } else {
                    format::entry_len(entry.name.len())
                };
                if entry.rec_len - used < needed {
                    continue;
                }
                if entry.inode == 0 {
                    format::put_entry(
                        &mut data,
                        entry.offset,
                        child,
                        entry.rec_len,
                        name,
                        file_type,
                    );
                } else {
                    format::put_entry(
                        &mut data,
                        entry.offset,
                        entry.inode,
                        used,
                        &entry.name,
                        entry.file_type,
                    );
                    format::put_entry(
                        &mut data,
                        entry.offset + used,
                        child,
                        entry.rec_len - used,
                        name,
                        file_type,
                    );
                }
                return self.write_block(state, block, &data);
            }
        }
        // No room: a new block at the end.
        let goal = ((number - 1) / state.sb.inodes_per_group) as usize;
        let block = self
            .map(state, directory, blocks, Some(goal))?
            .expect("a goal maps every block");
        let mut data = alloc::vec![0u8; self.block_size];
        format::put_entry(&mut data, 0, child, self.block_size, name, file_type);
        self.write_block(state, block, &data)?;
        directory.size += self.block_size as u64;
        Ok(())
    }

    /// Take the entry `name` out of `directory`; the inode it named.
    fn remove_entry(
        &self,
        state: &mut State,
        directory: &mut DiskInode,
        name: &str,
    ) -> Result<u32> {
        let blocks = directory.size / self.block_size as u64;
        directory.flags &= !INDEX_FLAG;
        for logical in 0..blocks {
            let Some(block) = self.map(state, directory, logical, None)? else {
                continue;
            };
            let mut data = self.read_block(state, block)?;
            let list = format::entries(&data)?;
            let Some(position) = list
                .iter()
                .position(|entry| entry.inode != 0 && entry.name == name)
            else {
                continue;
            };
            let entry = &list[position];
            if position == 0 {
                // The first entry of a block stays, free.
                data[entry.offset..entry.offset + 4].copy_from_slice(&0u32.to_le_bytes());
            } else {
                // Its space goes to the entry before it.
                let previous = &list[position - 1];
                let merged = (previous.rec_len + entry.rec_len) as u16;
                data[previous.offset + 4..previous.offset + 6]
                    .copy_from_slice(&merged.to_le_bytes());
            }
            self.write_block(state, block, &data)?;
            return Ok(entry.inode);
        }
        Err(Errno::ENOENT)
    }

    /// Point the entry `name` of `directory` at `child` instead.
    fn retarget(
        &self,
        state: &mut State,
        directory: &mut DiskInode,
        name: &str,
        child: u32,
        kind: FileType,
    ) -> Result<()> {
        let blocks = directory.size / self.block_size as u64;
        for logical in 0..blocks {
            let Some(block) = self.map(state, directory, logical, None)? else {
                continue;
            };
            let mut data = self.read_block(state, block)?;
            if let Some(entry) = format::entries(&data)?
                .into_iter()
                .find(|entry| entry.inode != 0 && entry.name == name)
            {
                data[entry.offset..entry.offset + 4].copy_from_slice(&child.to_le_bytes());
                data[entry.offset + 7] = format::entry_type(kind);
                return self.write_block(state, block, &data);
            }
        }
        Err(Errno::ENOENT)
    }

    fn is_empty(&self, state: &mut State, directory: &mut DiskInode) -> Result<bool> {
        Ok(self
            .directory(state, directory)?
            .iter()
            .all(|(_, entry)| entry.name == "." || entry.name == ".."))
    }

    /// One fewer name for inode `number`: freed if it has none left and no
    /// handle; a directory loses its `.` too.
    fn drop_link(&self, state: &mut State, number: u32) -> Result<()> {
        let mut inode = self.read_inode(state, number)?;
        if inode.kind() == FileType::Directory {
            inode.links = 0;
        } else {
            inode.links = inode.links.saturating_sub(1);
        }
        inode.ctime = now();
        if inode.links == 0 && !self.has_handle(number) {
            return self.delete(state, number, inode);
        }
        self.write_inode(state, number, &inode)
    }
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

impl Ext2Inode {
    fn disk_inode(&self) -> Result<DiskInode> {
        let state = self.fs.state.lock();
        self.fs.read_inode(&state, self.number)
    }

    /// Run `action` on the file system's state, after freeing what was
    /// released, and write what it changed through to the disk.
    fn change<T>(&self, action: impl FnOnce(&Ext2, &mut State) -> Result<T>) -> Result<T> {
        if self.fs.read_only {
            return Err(Errno::EROFS);
        }
        let mut state = self.fs.state.lock();
        self.fs.reap(&mut state)?;
        let result = action(&self.fs, &mut state);
        // Whatever got as far as the cache goes out, also after an error.
        let committed = self.fs.commit(&mut state);
        let value = result?;
        committed?;
        Ok(value)
    }

    fn same_fs(&self, other: &Arc<dyn Inode>) -> Result<u32> {
        let other = other
            .as_any()
            .downcast_ref::<Ext2Inode>()
            .filter(|other| Arc::ptr_eq(&other.fs, &self.fs))
            .ok_or(Errno::EXDEV)?;
        Ok(other.number)
    }

    /// Make a new inode of `kind` named `name` in this directory, set up
    /// by `fill` (before it is written) and linked in.
    fn make(
        &self,
        name: &str,
        kind: FileType,
        permissions: u16,
        fill: impl FnOnce(&Ext2, &mut State, u32, &mut DiskInode) -> Result<()>,
    ) -> Result<Arc<dyn Inode>> {
        check_name(name)?;
        let number = self.change(|fs, state| {
            let mut directory = fs.read_inode(state, self.number)?;
            if directory.kind() != FileType::Directory {
                return Err(Errno::ENOTDIR);
            }
            if directory.links == 0 {
                return Err(Errno::ENOENT);
            }
            // Nothing is added to an immutable directory.
            if directory.flags & FS_IMMUTABLE_FL != 0 {
                return Err(Errno::EPERM);
            }
            if fs.find(state, &mut directory, name)?.is_some() {
                return Err(Errno::EEXIST);
            }
            let is_directory = kind == FileType::Directory;
            if is_directory && directory.links >= LINK_MAX {
                return Err(Errno::EMLINK);
            }
            let goal = ((self.number - 1) / state.sb.inodes_per_group) as usize;
            let number = fs.alloc_inode(state, goal, is_directory)?;
            let time = now();
            let mut inode = DiskInode::new(
                fs.inode_size,
                format::mode_of_kind(kind) | (permissions & 0o7777),
            );
            inode.links = 1;
            inode.atime = time;
            inode.ctime = time;
            inode.mtime = time;
            let made = fill(fs, state, number, &mut inode)
                .and_then(|()| fs.write_inode(state, number, &inode))
                .and_then(|()| {
                    fs.add_entry(state, self.number, &mut directory, name, number, kind)
                });
            if let Err(error) = made {
                if fs.has_data_blocks(&inode) {
                    let _ = fs.free_from(state, &mut inode, 0);
                }
                let _ = fs.free_inode(state, number, is_directory);
                return Err(error);
            }
            if is_directory {
                directory.links += 1;
            }
            directory.mtime = time;
            directory.ctime = time;
            fs.write_inode(state, self.number, &directory)?;
            Ok(number)
        })?;
        Ok(self.fs.handle(number))
    }
}

impl Inode for Ext2Inode {
    fn metadata(&self) -> Metadata {
        let Ok(inode) = self.disk_inode() else {
            return Metadata {
                device: self.fs.device,
                inode: u64::from(self.number),
                kind: FileType::Regular,
                permissions: 0,
                links: 0,
                uid: 0,
                gid: 0,
                size: 0,
                rdev: (0, 0),
                times: Times::default(),
            };
        };
        let kind = inode.kind();
        Metadata {
            device: self.fs.device,
            inode: u64::from(self.number),
            kind,
            permissions: inode.mode & 0o7777,
            links: u32::from(inode.links),
            uid: inode.uid,
            gid: inode.gid,
            size: inode.size,
            rdev: if matches!(kind, FileType::CharDevice | FileType::BlockDevice) {
                inode.rdev()
            } else {
                (0, 0)
            },
            times: Times {
                accessed: Duration::from_secs(u64::from(inode.atime)),
                modified: Duration::from_secs(u64::from(inode.mtime)),
                changed: Duration::from_secs(u64::from(inode.ctime)),
            },
        }
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize> {
        let mut state = self.fs.state.lock();
        let mut inode = self.fs.read_inode(&state, self.number)?;
        match inode.kind() {
            FileType::Regular => {}
            FileType::Directory => return Err(Errno::EISDIR),
            _ => return Err(Errno::EINVAL),
        }
        self.fs.read_data(&mut state, &mut inode, offset, buffer)
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> Result<usize> {
        self.change(|fs, state| {
            let mut inode = fs.read_inode(state, self.number)?;
            match inode.kind() {
                FileType::Regular => {}
                FileType::Directory => return Err(Errno::EISDIR),
                _ => return Err(Errno::EINVAL),
            }
            write_allowed(inode.flags, offset, inode.size)?;
            let wrote = fs.write_data(state, self.number, &mut inode, offset, data);
            if wrote.as_ref().is_ok_and(|&count| count > 0) {
                let time = now();
                inode.mtime = time;
                inode.ctime = time;
            }
            fs.write_inode(state, self.number, &inode)?;
            wrote
        })
    }

    fn truncate(&self, len: u64) -> Result<()> {
        self.change(|fs, state| {
            let mut inode = fs.read_inode(state, self.number)?;
            match inode.kind() {
                FileType::Regular => {}
                FileType::Directory => return Err(Errno::EISDIR),
                _ => return Err(Errno::EINVAL),
            }
            fixed_by(inode.flags)?;
            let resized = fs.resize(state, &mut inode, len);
            let time = now();
            inode.mtime = time;
            inode.ctime = time;
            fs.write_inode(state, self.number, &inode)?;
            resized
        })
    }

    fn lookup(&self, name: &str) -> Result<Arc<dyn Inode>> {
        let number = {
            let mut state = self.fs.state.lock();
            let mut directory = self.fs.read_inode(&state, self.number)?;
            if directory.kind() != FileType::Directory {
                return Err(Errno::ENOTDIR);
            }
            let entry = self
                .fs
                .find(&mut state, &mut directory, name)?
                .ok_or(Errno::ENOENT)?;
            if entry.inode > state.sb.inodes_count {
                return Err(Errno::EIO);
            }
            entry.inode
        };
        Ok(self.fs.handle(number))
    }

    fn create(
        &self,
        name: &str,
        kind: FileType,
        permissions: u16,
        rdev: (u32, u32),
    ) -> Result<Arc<dyn Inode>> {
        let parent = self.number;
        self.make(name, kind, permissions, |fs, state, number, inode| {
            match kind {
                FileType::Directory => {
                    let goal = ((number - 1) / state.sb.inodes_per_group) as usize;
                    let block = fs
                        .map(state, inode, 0, Some(goal))?
                        .expect("a goal maps every block");
                    let mut data = alloc::vec![0u8; fs.block_size];
                    format::put_entry(&mut data, 0, number, 12, ".", 2);
                    format::put_entry(&mut data, 12, parent, fs.block_size - 12, "..", 2);
                    fs.write_block(state, block, &data)?;
                    inode.size = fs.block_size as u64;
                    inode.links = 2;
                }
                FileType::CharDevice | FileType::BlockDevice => inode.set_rdev(rdev),
                FileType::Symlink => return Err(Errno::EINVAL),
                _ => {}
            }
            Ok(())
        })
    }

    fn symlink(&self, name: &str, target: &str) -> Result<Arc<dyn Inode>> {
        if target.is_empty() {
            return Err(Errno::ENOENT);
        }
        if target.len() >= self.fs.block_size {
            return Err(Errno::ENAMETOOLONG);
        }
        self.make(
            name,
            FileType::Symlink,
            0o777,
            |fs, state, number, inode| {
                inode.size = target.len() as u64;
                if target.len() < FAST_LINK {
                    inode.set_inline_bytes(target.as_bytes());
                    return Ok(());
                }
                let goal = ((number - 1) / state.sb.inodes_per_group) as usize;
                let block = fs
                    .map(state, inode, 0, Some(goal))?
                    .expect("a goal maps every block");
                let mut data = alloc::vec![0u8; fs.block_size];
                data[..target.len()].copy_from_slice(target.as_bytes());
                fs.write_block(state, block, &data)
            },
        )
    }

    fn link(&self, name: &str, inode: &Arc<dyn Inode>) -> Result<()> {
        check_name(name)?;
        let child = self.same_fs(inode)?;
        self.change(|fs, state| {
            let mut directory = fs.read_inode(state, self.number)?;
            if directory.kind() != FileType::Directory {
                return Err(Errno::ENOTDIR);
            }
            if directory.flags & FS_IMMUTABLE_FL != 0 {
                return Err(Errno::EPERM);
            }
            let mut target = fs.read_inode(state, child)?;
            fixed_by(target.flags)?;
            if target.kind() == FileType::Directory {
                return Err(Errno::EPERM);
            }
            if target.links == 0 {
                return Err(Errno::ENOENT);
            }
            if target.links >= LINK_MAX {
                return Err(Errno::EMLINK);
            }
            if fs.find(state, &mut directory, name)?.is_some() {
                return Err(Errno::EEXIST);
            }
            fs.add_entry(
                state,
                self.number,
                &mut directory,
                name,
                child,
                target.kind(),
            )?;
            target.links += 1;
            let time = now();
            target.ctime = time;
            directory.mtime = time;
            directory.ctime = time;
            fs.write_inode(state, child, &target)?;
            fs.write_inode(state, self.number, &directory)
        })
    }

    fn unlink(&self, name: &str, directory: bool) -> Result<()> {
        if name == "." || name == ".." {
            return Err(if directory {
                Errno::EINVAL
            } else {
                Errno::EISDIR
            });
        }
        self.change(|fs, state| {
            let mut parent = fs.read_inode(state, self.number)?;
            if parent.kind() != FileType::Directory {
                return Err(Errno::ENOTDIR);
            }
            fixed_by(parent.flags)?;
            let entry = fs.find(state, &mut parent, name)?.ok_or(Errno::ENOENT)?;
            let mut child = fs.read_inode(state, entry.inode)?;
            fixed_by(child.flags)?;
            let is_directory = child.kind() == FileType::Directory;
            match (directory, is_directory) {
                (true, false) => return Err(Errno::ENOTDIR),
                (false, true) => return Err(Errno::EISDIR),
                (true, true) if !fs.is_empty(state, &mut child)? => return Err(Errno::ENOTEMPTY),
                _ => {}
            }
            fs.remove_entry(state, &mut parent, name)?;
            if is_directory {
                parent.links = parent.links.saturating_sub(1);
            }
            let time = now();
            parent.mtime = time;
            parent.ctime = time;
            fs.write_inode(state, self.number, &parent)?;
            fs.drop_link(state, entry.inode)
        })
    }

    fn read_dir(&self, index: usize) -> Result<Option<DirEntry>> {
        let mut state = self.fs.state.lock();
        let mut directory = self.fs.read_inode(&state, self.number)?;
        if directory.kind() != FileType::Directory {
            return Err(Errno::ENOTDIR);
        }
        let entries = self.fs.directory(&mut state, &mut directory)?;
        // `.` and `..` first, whatever the disk's order.
        let mut ordered: Vec<&Entry> = entries
            .iter()
            .map(|(_, entry)| entry)
            .filter(|entry| entry.name == "." || entry.name == "..")
            .collect();
        ordered.sort_by_key(|entry| entry.name.len());
        ordered.extend(
            entries
                .iter()
                .map(|(_, entry)| entry)
                .filter(|entry| entry.name != "." && entry.name != ".."),
        );
        let Some(entry) = ordered.get(index) else {
            return Ok(None);
        };
        let kind = match entry.file_type {
            1 => FileType::Regular,
            2 => FileType::Directory,
            3 => FileType::CharDevice,
            4 => FileType::BlockDevice,
            5 => FileType::Fifo,
            6 => FileType::Socket,
            7 => FileType::Symlink,
            // Without `filetype` the inode says.
            _ => self.fs.read_inode(&state, entry.inode)?.kind(),
        };
        Ok(Some(DirEntry {
            name: entry.name.clone(),
            inode: u64::from(entry.inode),
            kind,
        }))
    }

    fn read_link(&self) -> Result<String> {
        let mut state = self.fs.state.lock();
        let mut inode = self.fs.read_inode(&state, self.number)?;
        if inode.kind() != FileType::Symlink {
            return Err(Errno::EINVAL);
        }
        let len = (inode.size as usize).min(self.fs.block_size);
        let bytes = if inode.is_fast_link(self.fs.block_size) {
            let mut inline = inode.inline_bytes();
            inline.truncate(len.min(FAST_LINK));
            inline
        } else {
            let mut data = alloc::vec![0u8; len];
            self.fs.read_data(&mut state, &mut inode, 0, &mut data)?;
            data
        };
        String::from_utf8(bytes).map_err(|_| Errno::EIO)
    }

    fn set_attributes(&self, change: &Change) -> Result<()> {
        self.change(|fs, state| {
            let mut inode = fs.read_inode(state, self.number)?;
            change_allowed(inode.flags, change)?;
            let mut permissions = inode.mode & 0o7777;
            let (mut uid, mut gid) = (inode.uid, inode.gid);
            let mut times = Times {
                accessed: Duration::from_secs(u64::from(inode.atime)),
                modified: Duration::from_secs(u64::from(inode.mtime)),
                changed: Duration::from_secs(u64::from(inode.ctime)),
            };
            change.apply(&mut permissions, &mut uid, &mut gid, &mut times);
            inode.mode = (inode.mode & format::S_IFMT) | permissions;
            inode.uid = uid;
            inode.gid = gid;
            inode.atime = seconds(times.accessed);
            inode.mtime = seconds(times.modified);
            inode.ctime = seconds(times.changed);
            fs.write_inode(state, self.number, &inode)
        })
    }

    fn statfs(&self) -> Result<FsStats> {
        let state = self.fs.state.lock();
        Ok(FsStats {
            kind: MAGIC,
            block_size: self.fs.block_size as u64,
            blocks: u64::from(state.sb.blocks_count),
            free_blocks: u64::from(state.sb.free_blocks),
            files: u64::from(state.sb.inodes_count),
            free_files: u64::from(state.sb.free_inodes),
            name_max: NAME_MAX as u64,
        })
    }

    fn rename(&self, name: &str, directory: &Arc<dyn Inode>, new_name: &str) -> Result<()> {
        check_name(new_name)?;
        let target = self.same_fs(directory)?;
        self.change(|fs, state| {
            let mut from = fs.read_inode(state, self.number)?;
            let entry = fs.find(state, &mut from, name)?.ok_or(Errno::ENOENT)?;
            if target == self.number && name == new_name {
                return Ok(());
            }
            let child = entry.inode;
            let mut moved = fs.read_inode(state, child)?;
            fixed_by(from.flags)?;
            fixed_by(moved.flags)?;
            let kind = moved.kind();
            let moving_directory = kind == FileType::Directory;
            // The same directory's inode is read again after each change.
            let mut to = fs.read_inode(state, target)?;
            if to.kind() != FileType::Directory {
                return Err(Errno::ENOTDIR);
            }
            if to.flags & FS_IMMUTABLE_FL != 0 {
                return Err(Errno::EPERM);
            }
            let existing = fs.find(state, &mut to, new_name)?;
            let time = now();
            match existing {
                Some(existing) if existing.inode == child => return Ok(()),
                Some(existing) => {
                    let mut replaced = fs.read_inode(state, existing.inode)?;
                    fixed_by(replaced.flags)?;
                    fixed_by(to.flags)?;
                    match (moving_directory, replaced.kind() == FileType::Directory) {
                        (true, false) => return Err(Errno::ENOTDIR),
                        (false, true) => return Err(Errno::EISDIR),
                        (true, true) if !fs.is_empty(state, &mut replaced)? => {
                            return Err(Errno::ENOTEMPTY);
                        }
                        _ => {}
                    }
                    fs.retarget(state, &mut to, new_name, child, kind)?;
                    if replaced.kind() == FileType::Directory {
                        to.links = to.links.saturating_sub(1);
                    }
                    fs.write_inode(state, target, &to)?;
                    fs.drop_link(state, existing.inode)?;
                }
                None => {
                    if moving_directory && target != self.number && to.links >= LINK_MAX {
                        return Err(Errno::EMLINK);
                    }
                    fs.add_entry(state, target, &mut to, new_name, child, kind)?;
                    fs.write_inode(state, target, &to)?;
                }
            }
            let mut from = fs.read_inode(state, self.number)?;
            fs.remove_entry(state, &mut from, name)?;
            from.mtime = time;
            from.ctime = time;
            if moving_directory && target != self.number {
                // Its `..` moves with it.
                fs.retarget(state, &mut moved, "..", target, FileType::Directory)?;
                fs.write_inode(state, child, &moved)?;
                from.links = from.links.saturating_sub(1);
                let mut to = fs.read_inode(state, target)?;
                to.links += 1;
                to.mtime = time;
                to.ctime = time;
                fs.write_inode(state, target, &to)?;
            } else if target != self.number {
                let mut to = fs.read_inode(state, target)?;
                to.mtime = time;
                to.ctime = time;
                fs.write_inode(state, target, &to)?;
            }
            fs.write_inode(state, self.number, &from)?;
            let mut moved = fs.read_inode(state, child)?;
            moved.ctime = time;
            fs.write_inode(state, child, &moved)
        })
    }

    /// Linux's ext2 has no `fallocate`.
    fn can_allocate(&self) -> bool {
        false
    }

    /// The attribute flags are `i_flags`' immutable and append-only bits,
    /// which have the same values; the others ext2 keeps (the htree index
    /// mark among them) are not shown or changed.
    fn attribute_flags(&self) -> Option<u32> {
        let state = self.fs.state.lock();
        let inode = self.fs.read_inode(&state, self.number).ok()?;
        Some(inode.flags & ATTRIBUTE_FLAGS)
    }

    fn set_attribute_flags(&self, flags: u32) -> Result<()> {
        if flags & !ATTRIBUTE_FLAGS != 0 {
            return Err(Errno::EOPNOTSUPP);
        }
        self.change(|fs, state| {
            let mut inode = fs.read_inode(state, self.number)?;
            inode.flags = (inode.flags & !ATTRIBUTE_FLAGS) | flags;
            inode.ctime = now();
            fs.write_inode(state, self.number, &inode)
        })
    }

    fn sync(&self) -> Result<()> {
        if self.fs.read_only {
            return Ok(());
        }
        let mut state = self.fs.state.lock();
        self.fs.reap(&mut state)?;
        self.fs.commit(&mut state)
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}
