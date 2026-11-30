// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `kestrel-lfs`: Kestrel's native file system, log-structured.
//!
//! Nothing is ever overwritten in place. Changes collect in memory; a
//! commit appends the changed file blocks, then the inodes that point at
//! them, then the inode map that points at the inodes, and finally writes
//! a checkpoint that points at the inode map. A crash at any moment leaves
//! the file system as of the last checkpoint: the blocks that checkpoint
//! reaches are never reused before the next one is safely written.
//!
//! The log is cut into segments. A segment whose blocks are all dead
//! (overwritten or deleted) is reused after the next checkpoint. When
//! fewer than [`RESERVE`] segments are free, the cleaner picks the segment
//! with the fewest live blocks and moves them into the next commit, which
//! empties it.
//!
//! A commit happens on `sync`, when [`DIRTY_LIMIT`] blocks are waiting,
//! and when space runs short. `fsync` makes a partial commit instead: the
//! changed blocks and inodes after a header, one sync, no inode map and no
//! checkpoint. Mounting rolls the partial commits after the checkpoint
//! forward (and then writes a checkpoint), stopping at the first one that
//! is not whole.
//!
//! Each checkpoint carries a segment usage table (live blocks per
//! segment) and the inodes that were open with no name left, so mounting
//! reads neither every inode nor more than the root. Inodes are read when
//! a name leads to them and dropped from memory after a commit once
//! nothing holds them and nothing about them waits to be written. The
//! cleaner, which has to find every live block of a segment, reads them
//! all. File data is read through the page cache.
//!
//! The format is in [`format`]. The file system's state is behind one
//! lock, so no operation ever holds two inodes' locks.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod format;

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use kestrel_blk::Disk;
use kestrel_blk::cache::Cache;
use kestrel_core::sync::SpinLock;
use kestrel_vfs::{Change, DirEntry, Errno, FileType, FsStats, Inode, Metadata, Result, Times};

use format::{
    BLOCK, CHECKPOINTS, Checkpoint, DIRECT, DiskInode, LOG_START, MAX_FILE_BLOCKS, MAX_IMAP_BLOCKS,
    MAX_NAME, MAX_ORPHANS, PER_BLOCK, ROLL_ENTRIES, ROOT, Roll, SEGMENT_BLOCKS, SUPERBLOCK,
    Superblock, USAGE_PER_BLOCK,
};

/// Segments kept free, so that the cleaner always has room to move live
/// blocks to.
pub const RESERVE: usize = 2;
/// Changed file blocks that may wait in memory before a commit.
pub const DIRTY_LIMIT: usize = 1024;

/// Device numbers for `st_dev`, one per mount.
static DEVICES: AtomicU64 = AtomicU64::new(0x4c46_0001);

type Entries = BTreeMap<String, (u64, FileType)>;

struct Node {
    kind: FileType,
    permissions: u16,
    links: u32,
    uid: u32,
    gid: u32,
    size: u64,
    rdev: (u32, u32),
    parent: u64,
    times: Times,
    /// The address of every block of the file; 0 is a hole.
    pointers: Vec<u64>,
    /// The blocks that hold `pointers` beyond the direct ones.
    indirect: u64,
    double: u64,
    meta: Vec<u64>,
    /// Changed blocks, not yet in the log.
    data: BTreeMap<usize, Vec<u8>>,
    /// A directory's entries, once read.
    entries: Option<Entries>,
    /// The inode must be written again.
    dirty: bool,
    /// The indirect blocks must be written again.
    meta_dirty: bool,
    /// The entries must be written again.
    dir_dirty: bool,
}

impl Node {
    fn new(kind: FileType, permissions: u16, rdev: (u32, u32), parent: u64) -> Node {
        let directory = kind == FileType::Directory;
        Node {
            kind,
            permissions,
            links: if directory { 2 } else { 1 },
            uid: 0,
            gid: 0,
            size: 0,
            rdev,
            parent,
            times: Times::now(),
            pointers: Vec::new(),
            indirect: 0,
            double: 0,
            meta: Vec::new(),
            data: BTreeMap::new(),
            entries: directory.then(BTreeMap::new),
            dirty: true,
            meta_dirty: false,
            dir_dirty: directory,
        }
    }

    /// Blocks a commit of this inode writes, at most.
    fn commit_blocks(&self) -> u64 {
        if !self.dirty && self.data.is_empty() {
            return 0;
        }
        let beyond = self.pointers.len().saturating_sub(DIRECT);
        let meta = if beyond > 0 {
            2 + beyond.div_ceil(PER_BLOCK)
        } else {
            0
        };
        (self.data.len() + 1 + meta) as u64
    }
}

struct State {
    superblock: Superblock,
    sequence: u64,
    /// The checkpoint slot written last.
    slot: usize,
    head_segment: u32,
    head_offset: u32,
    next_inode: u64,
    /// Where each inode is in the log (0: nowhere yet, or free).
    imap: Vec<u64>,
    imap_blocks: Vec<u64>,
    imap_dirty: BTreeSet<usize>,
    nodes: BTreeMap<u64, Node>,
    /// The inode objects handed out, so that each inode has one.
    handles: BTreeMap<u64, Weak<LfsInode>>,
    /// Live blocks in each segment.
    usage: Vec<u32>,
    /// Where the last checkpoint's usage table is, and the block naming
    /// them (0 before the first table).
    usage_blocks: Vec<u64>,
    usage_index: u64,
    /// Segments the log may move to.
    free: BTreeSet<u32>,
    /// Segments emptied since the last checkpoint, which still reaches
    /// their blocks: free once the next one is written.
    freed: BTreeSet<u32>,
    /// Changed file blocks waiting in memory.
    dirty_blocks: usize,
    /// Segments the cleaner has emptied, for tests and statistics.
    cleaned: u64,
    /// The key partial commits after the last checkpoint carry.
    key: u64,
    /// Partial commits since the last checkpoint.
    partials: u64,
    /// Their headers (and an end marker), which nothing points at and
    /// which are dead once the next checkpoint is written.
    rolled: Vec<u64>,
    /// While a partial commit writes: the blocks it appends, in order.
    trace: Option<Vec<u64>>,
    /// A full commit wrote its end marker but no checkpoint yet.
    ended: bool,
}

/// A checkpoint's key: hard to guess for whoever writes file data.
fn fresh_key(sequence: u64) -> u64 {
    static COUNTER: AtomicU64 = AtomicU64::new(0x6c66_735f_6b65_7900);
    #[cfg(target_os = "none")]
    let noise = kestrel_core::time::now().as_nanos() as u64;
    #[cfg(not(target_os = "none"))]
    let noise = 0;
    let mixed = COUNTER.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed) ^ noise ^ sequence;
    format::checksum(&mixed.to_le_bytes()) | 1
}

struct Shared {
    cache: Cache,
    device: u64,
    state: SpinLock<State>,
}

/// A mounted file system.
pub struct Lfs {
    shared: Arc<Shared>,
}

/// How full a file system is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Stats {
    pub segments: u32,
    pub free_segments: u32,
    /// Inodes in use.
    pub inodes: usize,
    /// Of them, those in memory.
    pub loaded: usize,
    /// The sequence number of the last checkpoint.
    pub sequence: u64,
    /// Segments the cleaner has emptied since mounting.
    pub cleaned: u64,
    /// Partial commits since the last checkpoint.
    pub partials: u64,
}

/// Write an empty file system to `disk`: a root directory and the first
/// checkpoint.
pub fn format(disk: &Disk) -> Result<()> {
    let superblock = Superblock::for_device(disk.blocks()).ok_or(Errno::ENOSPC)?;
    let root = DiskInode {
        ino: ROOT,
        kind: FileType::Directory,
        permissions: 0o755,
        links: 2,
        uid: 0,
        gid: 0,
        size: 0,
        rdev: (0, 0),
        parent: ROOT,
        direct: alloc::vec![0; DIRECT],
        indirect: 0,
        double: 0,
        times: Times::now(),
    };
    let mut imap = alloc::vec![0u64; PER_BLOCK];
    imap[ROOT as usize] = LOG_START;
    // The log starts with the root, the inode map, the usage table and
    // the block that names the table's blocks.
    let table = superblock.usage_blocks();
    let addresses: Vec<u64> = (0..table as u64)
        .map(|index| LOG_START + 2 + index)
        .collect();
    let index = LOG_START + 2 + table as u64;
    let length = index + 1 - LOG_START;
    let mut usage = alloc::vec![0u32; superblock.segments as usize];
    for address in LOG_START..=index {
        usage[superblock.segment_of(address).ok_or(Errno::ENOSPC)? as usize] += 1;
    }
    let mut log = root.encode();
    log.extend_from_slice(&format::encode_addresses(&imap));
    for part in usage.chunks(USAGE_PER_BLOCK) {
        log.extend_from_slice(&format::encode_usage(part));
    }
    log.extend_from_slice(&format::encode_addresses(&addresses));
    let checkpoint = Checkpoint {
        sequence: 1,
        head_segment: (length / SEGMENT_BLOCKS) as u32,
        head_offset: (length % SEGMENT_BLOCKS) as u32,
        next_inode: ROOT + 1,
        imap: alloc::vec![LOG_START + 1],
        key: fresh_key(1),
        usage: index,
        orphans: Some(Vec::new()),
    };
    disk.write(LOG_START, log)?;
    disk.write(CHECKPOINTS[0], checkpoint.encode())?;
    disk.write(CHECKPOINTS[1], alloc::vec![0; BLOCK])?;
    disk.flush()?;
    disk.write(SUPERBLOCK, superblock.encode())?;
    disk.flush()
}

fn read_block(cache: &Cache, address: u64) -> Result<Vec<u8>> {
    let mut block = alloc::vec![0; BLOCK];
    cache.read(address, 0, &mut block)?;
    Ok(block)
}

fn valid_name(name: &str) -> Result<()> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err(Errno::EINVAL);
    }
    if name.len() > MAX_NAME {
        return Err(Errno::ENAMETOOLONG);
    }
    Ok(())
}

impl State {
    fn in_log(&self, address: u64) -> bool {
        address == 0 || self.superblock.segment_of(address).is_some()
    }

    /// Read inode `ino` from `address`, with its indirect blocks.
    fn load(&self, cache: &Cache, ino: u64, address: u64) -> Result<Node> {
        let disk = DiskInode::decode(&read_block(cache, address)?, ino)?;
        let blocks = disk.size.div_ceil(BLOCK as u64) as usize;
        if blocks > MAX_FILE_BLOCKS {
            return Err(Errno::EIO);
        }
        let mut pointers: Vec<u64> = disk
            .direct
            .iter()
            .copied()
            .take(blocks.min(DIRECT))
            .collect();
        let mut meta = Vec::new();
        if blocks > DIRECT {
            let wanted = (blocks - DIRECT).min(PER_BLOCK);
            if disk.indirect != 0 {
                meta.push(disk.indirect);
                let addresses = format::decode_addresses(&read_block(cache, disk.indirect)?);
                pointers.extend_from_slice(&addresses[..wanted]);
            } else {
                pointers.resize(pointers.len() + wanted, 0);
            }
        }
        if blocks > DIRECT + PER_BLOCK {
            let wanted = blocks - DIRECT - PER_BLOCK;
            let seconds = if disk.double != 0 {
                meta.push(disk.double);
                format::decode_addresses(&read_block(cache, disk.double)?)
            } else {
                alloc::vec![0; PER_BLOCK]
            };
            for (chunk, &second) in seconds.iter().enumerate().take(wanted.div_ceil(PER_BLOCK)) {
                let take = (wanted - chunk * PER_BLOCK).min(PER_BLOCK);
                if second != 0 {
                    meta.push(second);
                    let addresses = format::decode_addresses(&read_block(cache, second)?);
                    pointers.extend_from_slice(&addresses[..take]);
                } else {
                    pointers.resize(pointers.len() + take, 0);
                }
            }
        }
        if !pointers
            .iter()
            .chain(&meta)
            .all(|&address| self.in_log(address))
        {
            return Err(Errno::EIO);
        }
        Ok(Node {
            kind: disk.kind,
            permissions: disk.permissions,
            links: disk.links,
            uid: disk.uid,
            gid: disk.gid,
            size: disk.size,
            rdev: disk.rdev,
            parent: disk.parent,
            times: disk.times,
            pointers,
            indirect: disk.indirect,
            double: disk.double,
            meta,
            data: BTreeMap::new(),
            entries: None,
            dirty: false,
            meta_dirty: false,
            dir_dirty: false,
        })
    }

    /// Count the blocks of `node`, an inode at `address`, as live.
    fn count_node(&mut self, node: &Node, address: u64) {
        for &block in node.pointers.iter().chain(&node.meta) {
            self.count(block);
        }
        self.count(address);
    }

    /// Have inode `ino` in memory, reading it if it is not.
    fn ensure(&mut self, cache: &Cache, ino: u64) -> Result<()> {
        if self.nodes.contains_key(&ino) {
            return Ok(());
        }
        // A name never leads to a free inode.
        let address = *self.imap.get(ino as usize).ok_or(Errno::EIO)?;
        if address == 0 || ino >= self.next_inode {
            return Err(Errno::EIO);
        }
        let node = self.load(cache, ino, address)?;
        self.nodes.insert(ino, node);
        Ok(())
    }

    /// Have every inode in use in memory.
    fn load_all(&mut self, cache: &Cache) -> Result<()> {
        for ino in ROOT..self.imap.len() as u64 {
            if self.imap[ino as usize] != 0 {
                self.ensure(cache, ino)?;
            }
        }
        Ok(())
    }

    /// Drop the inodes nothing holds and nothing about which waits to be
    /// written (the root stays).
    fn evict(&mut self) {
        self.handles.retain(|_, handle| handle.strong_count() > 0);
        let handles = &self.handles;
        self.nodes.retain(|ino, node| {
            *ino == ROOT
                || handles.contains_key(ino)
                || node.links == 0
                || node.dirty
                || node.meta_dirty
                || node.dir_dirty
                || !node.data.is_empty()
        });
    }

    fn count(&mut self, address: u64) {
        if let Some(segment) = self.superblock.segment_of(address) {
            self.usage[segment as usize] += 1;
        }
    }

    /// A block is dead: one live block fewer in its segment.
    fn release(&mut self, address: u64) {
        let Some(segment) = self.superblock.segment_of(address) else {
            return;
        };
        let usage = &mut self.usage[segment as usize];
        *usage = usage.saturating_sub(1);
        if *usage == 0 && segment != self.head_segment && !self.free.contains(&segment) {
            self.freed.insert(segment);
        }
    }

    /// Put `data` at the end of the log.
    fn append(&mut self, cache: &Cache, data: &[u8]) -> Result<u64> {
        if u64::from(self.head_offset) == SEGMENT_BLOCKS {
            let next = self.free.pop_first().ok_or(Errno::ENOSPC)?;
            let old = self.head_segment;
            self.head_segment = next;
            self.head_offset = 0;
            if self.usage[old as usize] == 0 {
                self.freed.insert(old);
            }
        }
        let address = Superblock::segment_start(self.head_segment) + u64::from(self.head_offset);
        self.head_offset += 1;
        self.usage[self.head_segment as usize] += 1;
        if let Some(trace) = &mut self.trace {
            trace.push(address);
        }
        let mut block = alloc::vec![0; BLOCK];
        block[..data.len().min(BLOCK)].copy_from_slice(&data[..data.len().min(BLOCK)]);
        cache.write(address, 0, &block)?;
        Ok(address)
    }

    /// Blocks the log can take before it needs a segment it does not have.
    fn available(&self) -> u64 {
        self.free.len() as u64 * SEGMENT_BLOCKS + (SEGMENT_BLOCKS - u64::from(self.head_offset))
    }

    /// Blocks the next commit writes, at most.
    fn needed(&self) -> u64 {
        let nodes: u64 = self.nodes.values().map(Node::commit_blocks).sum();
        nodes + self.imap_blocks.len() as u64 + self.superblock.usage_blocks() as u64 + 2
    }

    fn node(&self, ino: u64) -> Result<&Node> {
        self.nodes.get(&ino).ok_or(Errno::ENOENT)
    }

    fn node_mut(&mut self, ino: u64) -> Result<&mut Node> {
        self.nodes.get_mut(&ino).ok_or(Errno::ENOENT)
    }

    /// Block `index` of a file as it is now.
    fn block_of(&self, cache: &Cache, ino: u64, index: usize) -> Result<Vec<u8>> {
        let node = self.node(ino)?;
        if let Some(block) = node.data.get(&index) {
            return Ok(block.clone());
        }
        match node.pointers.get(index).copied().unwrap_or(0) {
            0 => Ok(alloc::vec![0; BLOCK]),
            address => read_block(cache, address),
        }
    }

    fn read(&self, cache: &Cache, ino: u64, offset: u64, buffer: &mut [u8]) -> Result<usize> {
        let node = self.node(ino)?;
        if node.kind == FileType::Directory {
            return Err(Errno::EISDIR);
        }
        if offset >= node.size {
            return Ok(0);
        }
        let len = ((node.size - offset) as usize).min(buffer.len());
        let mut done = 0;
        while done < len {
            let at = offset + done as u64;
            let index = (at / BLOCK as u64) as usize;
            let within = (at % BLOCK as u64) as usize;
            let chunk = (BLOCK - within).min(len - done);
            let out = &mut buffer[done..done + chunk];
            if let Some(block) = node.data.get(&index) {
                out.copy_from_slice(&block[within..within + chunk]);
            } else {
                match node.pointers.get(index).copied().unwrap_or(0) {
                    0 => out.fill(0),
                    address => cache.read(address, within, out)?,
                }
            }
            done += chunk;
        }
        Ok(len)
    }

    /// Make room for `more` blocks of changes: commit (which also cleans)
    /// until they fit, or give up with `ENOSPC`.
    fn make_room(&mut self, cache: &Cache, more: u64) -> Result<()> {
        let reserve = RESERVE as u64 * SEGMENT_BLOCKS;
        for _ in 0..8 {
            if self.needed() + more + reserve <= self.available() {
                return Ok(());
            }
            let before = (self.available(), self.freed.len());
            self.commit_cleaning(cache, true)?;
            if (self.available(), self.freed.len()) == before
                && self.needed() + more + reserve > self.available()
            {
                break;
            }
        }
        if self.needed() + more + reserve <= self.available() {
            Ok(())
        } else {
            Err(Errno::ENOSPC)
        }
    }

    fn write(&mut self, cache: &Cache, ino: u64, offset: u64, data: &[u8]) -> Result<usize> {
        if self.node(ino)?.kind == FileType::Directory {
            return Err(Errno::EISDIR);
        }
        let end = offset.checked_add(data.len() as u64).ok_or(Errno::EFBIG)?;
        let blocks = end.div_ceil(BLOCK as u64) as usize;
        if blocks > MAX_FILE_BLOCKS {
            return Err(Errno::EFBIG);
        }
        if data.is_empty() {
            return Ok(0);
        }
        let first = (offset / BLOCK as u64) as usize;
        let touched = blocks - first;
        let fresh = {
            let node = self.node(ino)?;
            (first..blocks)
                .filter(|index| !node.data.contains_key(index))
                .count()
        };
        self.make_room(cache, fresh as u64 + 1)?;
        let mut done = 0;
        for index in first..first + touched {
            let start = (index * BLOCK) as u64;
            let within = offset.saturating_sub(start) as usize;
            let chunk = (BLOCK - within).min(data.len() - done);
            let mut block = if within == 0 && chunk == BLOCK {
                alloc::vec![0; BLOCK]
            } else {
                self.block_of(cache, ino, index)?
            };
            block[within..within + chunk].copy_from_slice(&data[done..done + chunk]);
            let node = self.node_mut(ino)?;
            if node.data.insert(index, block).is_none() {
                self.dirty_blocks += 1;
            }
            done += chunk;
        }
        let node = self.node_mut(ino)?;
        if end > node.size {
            node.size = end;
        }
        node.times.touch();
        if node.pointers.len() < blocks {
            node.meta_dirty |= blocks > DIRECT;
            node.pointers.resize(blocks, 0);
        }
        node.dirty = true;
        if self.dirty_blocks > DIRTY_LIMIT {
            self.commit(cache)?;
        }
        Ok(data.len())
    }

    fn truncate(&mut self, cache: &Cache, ino: u64, len: u64) -> Result<()> {
        if self.node(ino)?.kind == FileType::Directory {
            return Err(Errno::EISDIR);
        }
        let blocks = len.div_ceil(BLOCK as u64) as usize;
        if blocks > MAX_FILE_BLOCKS {
            return Err(Errno::EFBIG);
        }
        // The rest of a block that stays is zero from the new end on.
        let tail = (len % BLOCK as u64) as usize;
        let old_size = self.node(ino)?.size;
        if tail != 0 && len < old_size {
            let mut block = self.block_of(cache, ino, blocks - 1)?;
            block[tail..].fill(0);
            if self.node_mut(ino)?.data.insert(blocks - 1, block).is_none() {
                self.dirty_blocks += 1;
            }
        }
        let node = self.node_mut(ino)?;
        let dropped: Vec<usize> = node.data.range(blocks..).map(|(&index, _)| index).collect();
        for index in &dropped {
            node.data.remove(index);
        }
        let gone: Vec<u64> = node.pointers.iter().skip(blocks).copied().collect();
        let crosses = node.pointers.len() > DIRECT || blocks > DIRECT;
        node.pointers.resize(blocks, 0);
        node.size = len;
        node.dirty = true;
        node.times.touch();
        node.meta_dirty |= crosses;
        self.dirty_blocks = self.dirty_blocks.saturating_sub(dropped.len());
        for address in gone {
            self.release(address);
        }
        Ok(())
    }

    /// A directory's entries, read in on first use.
    fn entries(&mut self, cache: &Cache, ino: u64) -> Result<&mut Entries> {
        self.ensure(cache, ino)?;
        let node = self.node(ino)?;
        if node.kind != FileType::Directory {
            return Err(Errno::ENOTDIR);
        }
        if node.entries.is_none() {
            let mut bytes = Vec::new();
            for index in 0..node
                .pointers
                .len()
                .max(node.data.keys().next_back().map_or(0, |&last| last + 1))
            {
                bytes.extend_from_slice(&self.block_of(cache, ino, index)?);
            }
            bytes.truncate(self.node(ino)?.size as usize);
            let entries = format::decode_directory(&bytes)?;
            self.node_mut(ino)?.entries = Some(entries);
        }
        Ok(self.node_mut(ino)?.entries.as_mut().expect("just read"))
    }

    fn lookup(&mut self, cache: &Cache, directory: u64, name: &str) -> Result<u64> {
        let ino = self
            .entries(cache, directory)?
            .get(name)
            .map(|&(ino, _)| ino)
            .ok_or(Errno::ENOENT)?;
        self.ensure(cache, ino)?;
        Ok(ino)
    }

    fn create(
        &mut self,
        cache: &Cache,
        directory: u64,
        name: &str,
        kind: FileType,
        permissions: u16,
        rdev: (u32, u32),
    ) -> Result<u64> {
        valid_name(name)?;
        if self.entries(cache, directory)?.contains_key(name) {
            return Err(Errno::EEXIST);
        }
        self.make_room(cache, 2)?;
        let ino = self.next_inode;
        if ino as usize >= self.imap.len() {
            if self.imap_blocks.len() >= MAX_IMAP_BLOCKS {
                return Err(Errno::ENOSPC);
            }
            self.imap_blocks.push(0);
            self.imap.resize(self.imap.len() + PER_BLOCK, 0);
        }
        self.next_inode += 1;
        let parent = if kind == FileType::Directory {
            directory
        } else {
            0
        };
        self.nodes
            .insert(ino, Node::new(kind, permissions & 0o7777, rdev, parent));
        self.entries(cache, directory)?
            .insert(String::from(name), (ino, kind));
        let parent = self.node_mut(directory)?;
        parent.dir_dirty = true;
        parent.dirty = true;
        parent.times.touch();
        if kind == FileType::Directory {
            parent.links += 1;
        }
        Ok(ino)
    }

    fn link(&mut self, cache: &Cache, directory: u64, name: &str, target: u64) -> Result<()> {
        valid_name(name)?;
        let kind = self.node(target)?.kind;
        if kind == FileType::Directory {
            return Err(Errno::EPERM);
        }
        if self.entries(cache, directory)?.contains_key(name) {
            return Err(Errno::EEXIST);
        }
        self.entries(cache, directory)?
            .insert(String::from(name), (target, kind));
        let parent = self.node_mut(directory)?;
        parent.dir_dirty = true;
        parent.dirty = true;
        self.node_mut(directory)?.times.touch();
        let node = self.node_mut(target)?;
        node.links += 1;
        node.dirty = true;
        node.times.changed = kestrel_vfs::inode::clock();
        Ok(())
    }

    fn unlink(
        &mut self,
        cache: &Cache,
        directory: u64,
        name: &str,
        want_directory: bool,
    ) -> Result<()> {
        let (child, kind) = *self
            .entries(cache, directory)?
            .get(name)
            .ok_or(Errno::ENOENT)?;
        self.ensure(cache, child)?;
        match (want_directory, kind == FileType::Directory) {
            (true, false) => return Err(Errno::ENOTDIR),
            (false, true) => return Err(Errno::EISDIR),
            (true, true) => {
                if !self.entries(cache, child)?.is_empty() {
                    return Err(Errno::ENOTEMPTY);
                }
                self.node_mut(child)?.links = 0;
                self.node_mut(directory)?.links -= 1;
            }
            (false, false) => {
                let node = self.node_mut(child)?;
                node.links = node.links.saturating_sub(1);
            }
        }
        let node = self.node_mut(child)?;
        node.dirty = true;
        node.times.changed = kestrel_vfs::inode::clock();
        self.entries(cache, directory)?.remove(name);
        let parent = self.node_mut(directory)?;
        parent.dir_dirty = true;
        parent.dirty = true;
        parent.times.touch();
        Ok(())
    }

    /// Move `name` of `from` to `new_name` of `to`, as `rename`.
    fn rename(
        &mut self,
        cache: &Cache,
        from: u64,
        name: &str,
        to: u64,
        new_name: &str,
    ) -> Result<()> {
        valid_name(new_name)?;
        let (child, kind) = *self.entries(cache, from)?.get(name).ok_or(Errno::ENOENT)?;
        if from == to && name == new_name {
            return Ok(());
        }
        self.ensure(cache, child)?;
        let moving_directory = kind == FileType::Directory;
        if let Some(&(existing, existing_kind)) = self.entries(cache, to)?.get(new_name) {
            if existing == child {
                return Ok(());
            }
            match (moving_directory, existing_kind == FileType::Directory) {
                (true, false) => return Err(Errno::ENOTDIR),
                (false, true) => return Err(Errno::EISDIR),
                _ => {}
            }
            self.unlink(cache, to, new_name, moving_directory)?;
        }
        self.entries(cache, from)?.remove(name);
        self.entries(cache, to)?
            .insert(String::from(new_name), (child, kind));
        for directory in [from, to] {
            let node = self.node_mut(directory)?;
            node.dir_dirty = true;
            node.dirty = true;
            node.times.touch();
        }
        if moving_directory {
            self.node_mut(from)?.links -= 1;
            self.node_mut(to)?.links += 1;
            self.node_mut(child)?.parent = to;
        }
        let node = self.node_mut(child)?;
        node.dirty = true;
        node.times.changed = kestrel_vfs::inode::clock();
        Ok(())
    }

    /// Replace a file's contents (a directory being written out).
    fn replace(&mut self, ino: u64, bytes: &[u8]) -> Result<()> {
        let node = self.node_mut(ino)?;
        let old = core::mem::take(&mut node.pointers);
        let blocks = bytes.len().div_ceil(BLOCK);
        node.meta_dirty |= old.len() > DIRECT || blocks > DIRECT;
        node.data.clear();
        for (index, chunk) in bytes.chunks(BLOCK).enumerate() {
            let mut block = alloc::vec![0; BLOCK];
            block[..chunk.len()].copy_from_slice(chunk);
            node.data.insert(index, block);
        }
        node.pointers = alloc::vec![0; blocks];
        node.size = bytes.len() as u64;
        node.dirty = true;
        for address in old {
            self.release(address);
        }
        Ok(())
    }

    /// Whether anything uses inode `ino` besides its names.
    fn held(&self, ino: u64) -> bool {
        self.handles
            .get(&ino)
            .is_some_and(|handle| handle.strong_count() > 0)
    }

    /// Once free segments are down to the reserve (or when `force`d,
    /// because a write needs room), have the next commit move the live
    /// blocks of the segments with the fewest of them: one, or when forced
    /// up to four, as long as moving them fits in the space there is.
    fn clean(&mut self, cache: &Cache, force: bool) -> Result<()> {
        if self.free.len() > RESERVE && !force {
            return Ok(());
        }
        let mut candidates: Vec<u32> = (0..self.superblock.segments)
            .filter(|segment| {
                *segment != self.head_segment
                    && !self.free.contains(segment)
                    && !self.freed.contains(segment)
                    && u64::from(self.usage[*segment as usize]) < SEGMENT_BLOCKS
            })
            .collect();
        candidates.sort_by_key(|segment| self.usage[*segment as usize]);
        let mut moving = 0;
        for victim in candidates.into_iter().take(if force { 4 } else { 1 }) {
            let live = u64::from(self.usage[victim as usize]);
            if self.needed() + moving + live + 1 > self.available() {
                break;
            }
            moving += live;
            self.clean_segment(cache, victim)?;
        }
        Ok(())
    }

    /// Mark every live block of segment `victim` for the next commit.
    fn clean_segment(&mut self, cache: &Cache, victim: u32) -> Result<()> {
        // Which file a block belongs to only its inode says.
        self.load_all(cache)?;
        self.cleaned += 1;
        let superblock = self.superblock;
        let inside = |address: u64| address != 0 && superblock.segment_of(address) == Some(victim);
        for (index, &address) in self.imap_blocks.iter().enumerate() {
            if inside(address) {
                self.imap_dirty.insert(index);
            }
        }
        let inos: Vec<u64> = self.nodes.keys().copied().collect();
        for ino in inos {
            let located = inside(self.imap[ino as usize]);
            let node = self.node(ino)?;
            let moved: Vec<(usize, u64)> = node
                .pointers
                .iter()
                .enumerate()
                .filter(|&(index, &address)| inside(address) && !node.data.contains_key(&index))
                .map(|(index, &address)| (index, address))
                .collect();
            let meta = node.meta.iter().any(|&address| inside(address));
            let mut blocks = Vec::new();
            for &(index, address) in &moved {
                blocks.push((index, read_block(cache, address)?));
            }
            let node = self.node_mut(ino)?;
            for (index, block) in blocks {
                node.data.insert(index, block);
            }
            node.meta_dirty |= meta;
            node.dirty |= located || meta || !moved.is_empty();
            self.dirty_blocks += moved.len();
        }
        Ok(())
    }

    /// Changed directories become their files' contents.
    fn contents(&mut self) -> Result<()> {
        let directories: Vec<u64> = self
            .nodes
            .iter()
            .filter(|(_, node)| node.dir_dirty)
            .map(|(&ino, _)| ino)
            .collect();
        for ino in directories {
            let node = self.node_mut(ino)?;
            node.dir_dirty = false;
            if node.links == 0 {
                continue;
            }
            let bytes = format::encode_directory(
                node.entries.as_ref().expect("a changed directory was read"),
            );
            self.replace(ino, &bytes)?;
        }
        Ok(())
    }

    /// Write every change to the log and a new checkpoint after it.
    fn commit(&mut self, cache: &Cache) -> Result<()> {
        self.commit_cleaning(cache, false)
    }

    fn commit_cleaning(&mut self, cache: &Cache, force: bool) -> Result<()> {
        // After partial commits, the first block of a full commit says
        // that none follows: whatever it writes next is never taken for a
        // partial commit's header.
        let after_partials = self.partials > 0;
        if after_partials && !self.ended {
            let marker = self.append(cache, &format::encode_end(self.sequence, self.key))?;
            self.rolled.push(marker);
            // Until the checkpoint is written, no partial commit may
            // follow the marker.
            self.ended = true;
        }
        self.clean(cache, force)?;
        self.contents()?;
        // Inodes with no name that nobody holds go.
        let doomed: Vec<u64> = self
            .nodes
            .iter()
            .filter(|&(&ino, node)| node.links == 0 && !self.held(ino))
            .map(|(&ino, _)| ino)
            .collect();
        for ino in doomed {
            let node = self.nodes.remove(&ino).expect("listed");
            self.dirty_blocks = self.dirty_blocks.saturating_sub(node.data.len());
            for &address in node.pointers.iter().chain(&node.meta) {
                self.release(address);
            }
            let address = core::mem::take(&mut self.imap[ino as usize]);
            if address != 0 {
                self.release(address);
                self.imap_dirty.insert(ino as usize / PER_BLOCK);
            }
            self.handles.remove(&ino);
        }
        let changed: Vec<u64> = self
            .nodes
            .iter()
            .filter(|(_, node)| node.dirty || !node.data.is_empty())
            .map(|(&ino, _)| ino)
            .collect();
        let nothing = changed.is_empty()
            && self.imap_dirty.is_empty()
            && self.freed.is_empty()
            && !after_partials;
        if nothing {
            return Ok(());
        }
        for ino in changed {
            self.write_inode(cache, ino)?;
        }
        let blocks: Vec<usize> = core::mem::take(&mut self.imap_dirty).into_iter().collect();
        for index in blocks {
            let start = index * PER_BLOCK;
            let block = format::encode_addresses(&self.imap[start..start + PER_BLOCK]);
            let address = self.append(cache, &block)?;
            let old = core::mem::replace(&mut self.imap_blocks[index], address);
            self.release(old);
        }
        // The partial commits' headers are dead once the checkpoint is
        // written; their segments are free after it like any other.
        for address in core::mem::take(&mut self.rolled) {
            self.release(address);
        }
        let usage = self.write_usage(cache)?;
        cache.sync()?;
        let orphans: Vec<u64> = self
            .nodes
            .iter()
            .filter(|(_, node)| node.links == 0)
            .map(|(&ino, _)| ino)
            .collect();
        let key = fresh_key(self.sequence + 1);
        let checkpoint = Checkpoint {
            sequence: self.sequence + 1,
            head_segment: self.head_segment,
            head_offset: self.head_offset,
            next_inode: self.next_inode,
            imap: self.imap_blocks.clone(),
            key,
            usage,
            orphans: (orphans.len() <= MAX_ORPHANS).then_some(orphans),
        };
        let slot = 1 - self.slot;
        cache.write(CHECKPOINTS[slot], 0, &checkpoint.encode())?;
        cache.sync()?;
        self.sequence += 1;
        self.slot = slot;
        self.key = key;
        self.partials = 0;
        self.ended = false;
        let freed = core::mem::take(&mut self.freed);
        self.free.extend(freed);
        self.dirty_blocks = 0;
        self.evict();
        Ok(())
    }

    /// Append the segment usage table and the block naming its blocks;
    /// where that block is. The table's own blocks are placed first, so
    /// that it counts them.
    fn write_usage(&mut self, cache: &Cache) -> Result<u64> {
        let mut addresses = Vec::with_capacity(self.superblock.usage_blocks());
        for _ in 0..self.superblock.usage_blocks() {
            addresses.push(self.append(cache, &[])?);
        }
        let index = self.append(cache, &[])?;
        for old in core::mem::replace(&mut self.usage_blocks, addresses.clone()) {
            self.release(old);
        }
        let old = core::mem::replace(&mut self.usage_index, index);
        self.release(old);
        for (part, &address) in self.usage.chunks(USAGE_PER_BLOCK).zip(&addresses) {
            cache.write(address, 0, &format::encode_usage(part))?;
        }
        cache.write(index, 0, &format::encode_addresses(&addresses))?;
        Ok(index)
    }

    /// Read the usage table the checkpoint names at `index`.
    fn read_usage(&mut self, cache: &Cache, index: u64) -> Result<()> {
        let addresses = format::decode_addresses(&read_block(cache, index)?);
        let addresses = &addresses[..self.superblock.usage_blocks()];
        if !addresses
            .iter()
            .all(|&address| address != 0 && self.in_log(address))
        {
            return Err(Errno::EIO);
        }
        for (part, &address) in self.usage.chunks_mut(USAGE_PER_BLOCK).zip(addresses) {
            let block = format::decode_usage(&read_block(cache, address)?);
            part.copy_from_slice(&block[..part.len()]);
        }
        if self
            .usage
            .iter()
            .any(|&live| u64::from(live) > SEGMENT_BLOCKS)
        {
            return Err(Errno::EIO);
        }
        self.usage_blocks = addresses.to_vec();
        self.usage_index = index;
        Ok(())
    }

    /// `fsync`: make every change durable without a checkpoint. The
    /// changed blocks and inodes go to the log after a header that names
    /// the inodes, and one sync makes them durable; mounting after a crash
    /// rolls them forward. A full commit instead when there are too many
    /// inodes for a header, when space is short, or after a full commit
    /// failed half-way.
    fn partial_commit(&mut self, cache: &Cache) -> Result<()> {
        self.contents()?;
        let changed: Vec<u64> = self
            .nodes
            .iter()
            .filter(|(_, node)| node.dirty || !node.data.is_empty())
            .map(|(&ino, _)| ino)
            .collect();
        if changed.is_empty() {
            return Ok(());
        }
        let room = self.needed() + SEGMENT_BLOCKS * RESERVE as u64 + 2;
        if changed.len() > ROLL_ENTRIES || self.ended || self.available() < room {
            return self.commit(cache);
        }
        // The header's place first; it is written once what it covers is.
        let header = self.append(cache, &[])?;
        self.trace = Some(Vec::new());
        let written = changed
            .iter()
            .try_for_each(|&ino| self.write_inode(cache, ino));
        let trace = self.trace.take().unwrap_or_default();
        written?;
        let mut blocks = Vec::with_capacity(trace.len());
        for &address in &trace {
            blocks.push(read_block(cache, address)?);
        }
        let roll = Roll {
            sequence: self.sequence,
            key: self.key,
            counter: self.partials,
            blocks: trace.len() as u32,
            checksum: format::checksum_blocks(blocks.iter().map(Vec::as_slice)),
            next_inode: self.next_inode,
            entries: changed
                .iter()
                .map(|&ino| (ino, self.imap[ino as usize]))
                .collect(),
        };
        cache.write(header, 0, &roll.encode())?;
        cache.sync()?;
        self.partials += 1;
        self.rolled.push(header);
        self.dirty_blocks = 0;
        Ok(())
    }

    /// Mounting: roll the partial commits after the checkpoint forward.
    /// Each is found where the log went on after the one before (the
    /// lowest free segment when one filled) and applied if its header
    /// carries this checkpoint's sequence number, key and its own number,
    /// and the blocks after it are whole. How many were applied.
    fn roll_forward(&mut self, cache: &Cache) -> Result<u64> {
        let (mut segment, mut offset) = (self.head_segment, self.head_offset);
        let mut free = self.free.clone();
        let next = |segment: &mut u32, offset: &mut u32, free: &mut BTreeSet<u32>| {
            if u64::from(*offset) == SEGMENT_BLOCKS {
                *segment = free.pop_first()?;
                *offset = 0;
            }
            let address = Superblock::segment_start(*segment) + u64::from(*offset);
            *offset += 1;
            Some(address)
        };
        let mut applied = 0;
        while let Some(header) = next(&mut segment, &mut offset, &mut free) {
            let Some(roll) = Roll::decode(&read_block(cache, header)?) else {
                break;
            };
            if roll.sequence != self.sequence || roll.key != self.key || roll.counter != applied {
                break;
            }
            let mut addresses = Vec::new();
            for _ in 0..roll.blocks {
                match next(&mut segment, &mut offset, &mut free) {
                    Some(address) => addresses.push(address),
                    None => break,
                }
            }
            if addresses.len() != roll.blocks as usize {
                break;
            }
            let mut blocks = Vec::with_capacity(addresses.len());
            for &address in &addresses {
                blocks.push(read_block(cache, address)?);
            }
            if format::checksum_blocks(blocks.iter().map(Vec::as_slice)) != roll.checksum {
                break;
            }
            // Every inode it names is among its blocks, and is that inode.
            let whole = roll.entries.iter().all(|&(ino, address)| {
                addresses
                    .iter()
                    .position(|&covered| covered == address)
                    .is_some_and(|at| DiskInode::decode(&blocks[at], ino).is_ok())
                    && (ino as usize) < MAX_IMAP_BLOCKS * PER_BLOCK
                    && ino != 0
            });
            if !whole {
                break;
            }
            for &(ino, address) in &roll.entries {
                while ino as usize >= self.imap.len() {
                    self.imap_blocks.push(0);
                    self.imap.resize(self.imap.len() + PER_BLOCK, 0);
                }
                let previous = self.imap[ino as usize];
                let old = match self.nodes.remove(&ino) {
                    Some(old) => Some(old),
                    None if previous != 0 => Some(self.load(cache, ino, previous)?),
                    None => None,
                };
                if let Some(old) = old {
                    for &block in old.pointers.iter().chain(&old.meta) {
                        self.release(block);
                    }
                }
                self.imap[ino as usize] = address;
                self.release(previous);
                let node = self.load(cache, ino, address)?;
                self.count_node(&node, address);
                self.nodes.insert(ino, node);
                self.imap_dirty.insert(ino as usize / PER_BLOCK);
            }
            self.count(header);
            self.rolled.push(header);
            self.next_inode = self.next_inode.max(roll.next_inode);
            self.head_segment = segment;
            self.head_offset = offset;
            self.free = free.clone();
            applied += 1;
        }
        self.partials = applied;
        Ok(applied)
    }

    /// Append an inode's changed blocks, its indirect blocks if they
    /// changed, and the inode itself.
    fn write_inode(&mut self, cache: &Cache, ino: u64) -> Result<()> {
        let data = core::mem::take(&mut self.node_mut(ino)?.data);
        for (index, block) in data {
            let address = self.append(cache, &block)?;
            let node = self.node_mut(ino)?;
            let old = core::mem::replace(&mut node.pointers[index], address);
            node.meta_dirty |= index >= DIRECT;
            self.release(old);
        }
        if self.node(ino)?.meta_dirty {
            let node = self.node_mut(ino)?;
            let old = core::mem::take(&mut node.meta);
            let pointers = node.pointers.clone();
            for address in old {
                self.release(address);
            }
            let (mut indirect, mut double, mut meta) = (0, 0, Vec::new());
            if pointers.len() > DIRECT {
                let part = &pointers[DIRECT..pointers.len().min(DIRECT + PER_BLOCK)];
                if part.iter().any(|&address| address != 0) {
                    indirect = self.append(cache, &format::encode_addresses(part))?;
                    meta.push(indirect);
                }
            }
            if pointers.len() > DIRECT + PER_BLOCK {
                let mut seconds = Vec::new();
                for part in pointers[DIRECT + PER_BLOCK..].chunks(PER_BLOCK) {
                    if part.iter().any(|&address| address != 0) {
                        let address = self.append(cache, &format::encode_addresses(part))?;
                        meta.push(address);
                        seconds.push(address);
                    } else {
                        seconds.push(0);
                    }
                }
                if seconds.iter().any(|&address| address != 0) {
                    double = self.append(cache, &format::encode_addresses(&seconds))?;
                    meta.push(double);
                }
            }
            let node = self.node_mut(ino)?;
            node.indirect = indirect;
            node.double = double;
            node.meta = meta;
            node.meta_dirty = false;
        }
        let node = self.node(ino)?;
        let mut direct: Vec<u64> = node.pointers.iter().copied().take(DIRECT).collect();
        direct.resize(DIRECT, 0);
        let disk = DiskInode {
            ino,
            kind: node.kind,
            permissions: node.permissions,
            links: node.links,
            uid: node.uid,
            gid: node.gid,
            size: node.size,
            rdev: node.rdev,
            parent: node.parent,
            direct,
            indirect: node.indirect,
            double: node.double,
            times: node.times,
        };
        let address = self.append(cache, &disk.encode())?;
        let old = core::mem::replace(&mut self.imap[ino as usize], address);
        self.release(old);
        self.imap_dirty.insert(ino as usize / PER_BLOCK);
        self.node_mut(ino)?.dirty = false;
        Ok(())
    }
}

impl Lfs {
    /// Mount the file system on `disk`, with a page cache of
    /// `cache_blocks` blocks in `shards` shards.
    pub fn mount(disk: Arc<Disk>, cache_blocks: usize, shards: usize) -> Result<Lfs> {
        let device_blocks = disk.blocks();
        let cache = Cache::new(disk, cache_blocks, shards);
        let superblock = Superblock::decode(&read_block(&cache, SUPERBLOCK)?, device_blocks)?;
        let mut newest: Option<(usize, Checkpoint)> = None;
        for (slot, &address) in CHECKPOINTS.iter().enumerate() {
            let Some(checkpoint) = Checkpoint::decode(&read_block(&cache, address)?, &superblock)
            else {
                continue;
            };
            if newest
                .as_ref()
                .is_none_or(|(_, best)| checkpoint.sequence > best.sequence)
            {
                newest = Some((slot, checkpoint));
            }
        }
        let (slot, checkpoint) = newest.ok_or(Errno::EINVAL)?;
        let mut state = State {
            superblock,
            sequence: checkpoint.sequence,
            slot,
            head_segment: checkpoint.head_segment,
            head_offset: checkpoint.head_offset,
            next_inode: checkpoint.next_inode,
            imap: alloc::vec![0; checkpoint.imap.len() * PER_BLOCK],
            imap_blocks: checkpoint.imap.clone(),
            imap_dirty: BTreeSet::new(),
            nodes: BTreeMap::new(),
            handles: BTreeMap::new(),
            usage: alloc::vec![0; superblock.segments as usize],
            usage_blocks: Vec::new(),
            usage_index: 0,
            free: BTreeSet::new(),
            freed: BTreeSet::new(),
            dirty_blocks: 0,
            cleaned: 0,
            key: checkpoint.key,
            partials: 0,
            rolled: Vec::new(),
            trace: None,
            ended: false,
        };
        if state.next_inode as usize > state.imap.len() {
            return Err(Errno::EIO);
        }
        // Without a usage table, reading every inode is how the live
        // blocks are counted.
        let table = checkpoint.usage != 0;
        if table {
            state.read_usage(&cache, checkpoint.usage)?;
        }
        for (index, &address) in checkpoint.imap.iter().enumerate() {
            if address == 0 {
                continue;
            }
            if !table {
                state.count(address);
            }
            let addresses = format::decode_addresses(&read_block(&cache, address)?);
            state.imap[index * PER_BLOCK..(index + 1) * PER_BLOCK].copy_from_slice(&addresses);
        }
        for ino in 1..state.imap.len() as u64 {
            let address = state.imap[ino as usize];
            if address != 0 && (!state.in_log(address) || ino >= state.next_inode) {
                return Err(Errno::EIO);
            }
        }
        match (table, &checkpoint.orphans) {
            (true, Some(orphans)) => {
                state.ensure(&cache, ROOT)?;
                for &ino in orphans {
                    state.ensure(&cache, ino)?;
                }
            }
            (true, None) => state.load_all(&cache)?,
            (false, _) => {
                for ino in 1..state.imap.len() as u64 {
                    let address = state.imap[ino as usize];
                    if address != 0 {
                        let node = state.load(&cache, ino, address)?;
                        state.count_node(&node, address);
                        state.nodes.insert(ino, node);
                    }
                }
            }
        }
        if state.node(ROOT).map(|root| root.kind) != Ok(FileType::Directory) {
            return Err(Errno::EIO);
        }
        state.free = (0..superblock.segments)
            .filter(|&segment| segment != state.head_segment && state.usage[segment as usize] == 0)
            .collect();
        // What fsync made durable after the checkpoint, then a checkpoint
        // of it all, after which any segment without live blocks is free.
        if state.roll_forward(&cache)? > 0 {
            state.commit(&cache)?;
            state.free = (0..superblock.segments)
                .filter(|&segment| {
                    segment != state.head_segment && state.usage[segment as usize] == 0
                })
                .collect();
            state.freed.clear();
        }
        Ok(Lfs {
            shared: Arc::new(Shared {
                cache,
                device: DEVICES.fetch_add(1, Ordering::Relaxed),
                state: SpinLock::new(state),
            }),
        })
    }

    pub fn root(&self) -> Arc<dyn Inode> {
        LfsInode::handle(&self.shared, &mut self.shared.state.lock(), ROOT)
    }

    /// Commit: everything written so far survives a crash.
    pub fn sync(&self) -> Result<()> {
        self.shared.state.lock().commit(&self.shared.cache)
    }

    pub fn stats(&self) -> Stats {
        let state = self.shared.state.lock();
        Stats {
            segments: state.superblock.segments,
            free_segments: state.free.len() as u32,
            inodes: state.imap.iter().filter(|&&address| address != 0).count()
                + state
                    .nodes
                    .keys()
                    .filter(|&&ino| state.imap[ino as usize] == 0)
                    .count(),
            loaded: state.nodes.len(),
            sequence: state.sequence,
            cleaned: state.cleaned,
            partials: state.partials,
        }
    }

    pub fn cache(&self) -> &Cache {
        &self.shared.cache
    }
}

/// An inode of a mounted file system, as the VFS sees it.
pub struct LfsInode {
    shared: Arc<Shared>,
    ino: u64,
}

impl LfsInode {
    /// The one object for inode `ino`.
    fn handle(shared: &Arc<Shared>, state: &mut State, ino: u64) -> Arc<dyn Inode> {
        if let Some(handle) = state.handles.get(&ino).and_then(Weak::upgrade) {
            return handle;
        }
        let handle = Arc::new(LfsInode {
            shared: shared.clone(),
            ino,
        });
        state.handles.insert(ino, Arc::downgrade(&handle));
        handle
    }

    fn with<R>(&self, action: impl FnOnce(&mut State, &Cache) -> Result<R>) -> Result<R> {
        let mut state = self.shared.state.lock();
        action(&mut state, &self.shared.cache)
    }
}

impl Inode for LfsInode {
    fn metadata(&self) -> Metadata {
        let state = self.shared.state.lock();
        let node = state.node(self.ino).expect("an inode someone holds stays");
        Metadata {
            device: self.shared.device,
            inode: self.ino,
            kind: node.kind,
            permissions: node.permissions,
            links: node.links,
            uid: node.uid,
            gid: node.gid,
            size: node.size,
            rdev: node.rdev,
            times: node.times,
        }
    }

    fn set_attributes(&self, change: &Change) -> Result<()> {
        self.with(|state, _| {
            let node = state.node_mut(self.ino)?;
            change.apply(
                &mut node.permissions,
                &mut node.uid,
                &mut node.gid,
                &mut node.times,
            );
            node.dirty = true;
            Ok(())
        })
    }

    fn statfs(&self) -> Result<FsStats> {
        self.with(|state, _| {
            let inodes = (MAX_IMAP_BLOCKS * PER_BLOCK) as u64;
            Ok(FsStats {
                // "KLFS".
                kind: 0x4b4c_4653,
                block_size: BLOCK as u64,
                blocks: u64::from(state.superblock.segments) * SEGMENT_BLOCKS,
                free_blocks: state
                    .available()
                    .saturating_sub(RESERVE as u64 * SEGMENT_BLOCKS),
                files: inodes,
                free_files: inodes.saturating_sub(state.next_inode),
                name_max: MAX_NAME as u64,
            })
        })
    }

    fn rename(&self, name: &str, directory: &Arc<dyn Inode>, new_name: &str) -> Result<()> {
        let to = directory
            .as_any()
            .downcast_ref::<LfsInode>()
            .filter(|to| Arc::ptr_eq(&to.shared, &self.shared))
            .ok_or(Errno::EXDEV)?;
        self.with(|state, cache| state.rename(cache, self.ino, name, to.ino, new_name))
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize> {
        self.with(|state, cache| state.read(cache, self.ino, offset, buffer))
    }

    fn write_at(&self, offset: u64, data: &[u8]) -> Result<usize> {
        self.with(|state, cache| state.write(cache, self.ino, offset, data))
    }

    fn truncate(&self, len: u64) -> Result<()> {
        self.with(|state, cache| state.truncate(cache, self.ino, len))
    }

    fn lookup(&self, name: &str) -> Result<Arc<dyn Inode>> {
        let mut state = self.shared.state.lock();
        let ino = state.lookup(&self.shared.cache, self.ino, name)?;
        Ok(LfsInode::handle(&self.shared, &mut state, ino))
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
        let mut state = self.shared.state.lock();
        let ino = state.create(&self.shared.cache, self.ino, name, kind, permissions, rdev)?;
        Ok(LfsInode::handle(&self.shared, &mut state, ino))
    }

    fn symlink(&self, name: &str, target: &str) -> Result<Arc<dyn Inode>> {
        if target.is_empty() || target.len() >= BLOCK {
            return Err(Errno::ENAMETOOLONG);
        }
        let mut state = self.shared.state.lock();
        let cache = &self.shared.cache;
        let ino = state.create(cache, self.ino, name, FileType::Symlink, 0o777, (0, 0))?;
        // Written the way a file is: the target is its contents.
        let node = state.node_mut(ino)?;
        let mut block = alloc::vec![0; BLOCK];
        block[..target.len()].copy_from_slice(target.as_bytes());
        node.data.insert(0, block);
        node.pointers = alloc::vec![0];
        node.size = target.len() as u64;
        state.dirty_blocks += 1;
        Ok(LfsInode::handle(&self.shared, &mut state, ino))
    }

    fn link(&self, name: &str, inode: &Arc<dyn Inode>) -> Result<()> {
        let target = inode
            .as_any()
            .downcast_ref::<LfsInode>()
            .filter(|target| Arc::ptr_eq(&target.shared, &self.shared))
            .ok_or(Errno::EXDEV)?;
        self.with(|state, cache| state.link(cache, self.ino, name, target.ino))
    }

    fn unlink(&self, name: &str, directory: bool) -> Result<()> {
        self.with(|state, cache| state.unlink(cache, self.ino, name, directory))
    }

    fn read_dir(&self, index: usize) -> Result<Option<DirEntry>> {
        self.with(|state, cache| {
            let parent = state.node(self.ino)?.parent;
            let entry = match index {
                0 => Some(DirEntry {
                    name: String::from("."),
                    inode: self.ino,
                    kind: FileType::Directory,
                }),
                1 => Some(DirEntry {
                    name: String::from(".."),
                    inode: parent,
                    kind: FileType::Directory,
                }),
                index => state.entries(cache, self.ino)?.iter().nth(index - 2).map(
                    |(name, &(ino, kind))| DirEntry {
                        name: name.clone(),
                        inode: ino,
                        kind,
                    },
                ),
            };
            Ok(entry)
        })
    }

    fn read_link(&self) -> Result<String> {
        self.with(|state, cache| {
            let node = state.node(self.ino)?;
            if node.kind != FileType::Symlink {
                return Err(Errno::EINVAL);
            }
            let mut bytes = alloc::vec![0; node.size as usize];
            state.read(cache, self.ino, 0, &mut bytes)?;
            String::from_utf8(bytes).map_err(|_| Errno::EIO)
        })
    }

    /// `fsync`: a partial commit.
    fn sync(&self) -> Result<()> {
        self.with(|state, cache| state.partial_commit(cache))
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}

#[cfg(test)]
mod tests;
