// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The on-disk format. Every structure is one 4 KiB block, little-endian.
//! The superblock, checkpoints and inodes end in a checksum, so a torn or
//! foreign block is noticed rather than believed.
//!
//! | Block | What |
//! | --- | --- |
//! | 0 | superblock: sizes, written once by `format` |
//! | 1, 2 | checkpoints, written in turn; the valid one with the higher sequence number counts |
//! | 3 | unused |
//! | 4 on | the log, in segments of [`SEGMENT_BLOCKS`] blocks |
//!
//! The log holds file data, indirect blocks (512 addresses each), inodes
//! (one per block) and the inode map (512 inode addresses per block, in
//! inode order). A checkpoint names the inode map's blocks and where the
//! log goes on; everything a checkpoint reaches is the file system.
//!
//! A checkpoint also names the segment usage table: a block of addresses
//! of the table's blocks, which hold each segment's number of live blocks
//! as of that checkpoint (4 bytes each, [`USAGE_PER_BLOCK`] a block), the
//! table's own blocks included. With it the checkpoint lists the inodes
//! that have no name left but were still open (at most [`MAX_ORPHANS`];
//! with more it says so, and mounting reads every inode instead), so that
//! mounting knows which segments are free and which inodes to remove
//! without reading every inode. A checkpoint with no table (from before
//! there was one) has 0 there, and mounting counts by reading every inode.
//!
//! After a checkpoint the log may hold partial commits (`fsync`): a
//! [`Roll`] header, then the changed file blocks, indirect blocks and
//! inodes it covers. The first one starts where the checkpoint says the
//! log goes on, each next one right after the one before, and the log
//! moves to the lowest free segment whenever one fills, so whoever
//! mounts finds them where they must be and never takes file data for
//! one. A header carries the checkpoint's sequence number and random key,
//! its own number, and a checksum of what follows; a full commit begins
//! with an [`end`](encode_end) marker, so that the blocks it goes on to
//! write are never read as a header either.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

use core::time::Duration;

use kestrel_vfs::{Errno, FileType, Result, Times};

pub const BLOCK: usize = 4096;
pub const MAGIC: [u8; 8] = *b"KESTRLFS";
pub const VERSION: u32 = 1;
pub const SEGMENT_BLOCKS: u64 = 64;
pub const SUPERBLOCK: u64 = 0;
pub const CHECKPOINTS: [u64; 2] = [1, 2];
/// The first block of segment 0.
pub const LOG_START: u64 = 4;
/// Addresses per indirect or inode-map block.
pub const PER_BLOCK: usize = BLOCK / 8;
pub const DIRECT: usize = 480;
/// The most inode-map blocks a checkpoint can name.
pub const MAX_IMAP_BLOCKS: usize = 480;
/// Segments one block of the segment usage table covers.
pub const USAGE_PER_BLOCK: usize = BLOCK / 4;
/// The most segments a file system has: one block names the usage table's
/// blocks. A larger device leaves the rest unused.
pub const MAX_SEGMENTS: u32 = (PER_BLOCK * USAGE_PER_BLOCK) as u32;
/// The largest file, in blocks: direct, one indirect, one double indirect.
pub const MAX_FILE_BLOCKS: usize = DIRECT + PER_BLOCK + PER_BLOCK * PER_BLOCK;
pub const ROOT: u64 = 1;
pub const MAX_NAME: usize = 255;

const CHECKSUM: usize = BLOCK - 8;
const CHECKPOINT_MAGIC: [u8; 8] = *b"KLFSCKPT";
const ROLL_MAGIC: [u8; 8] = *b"KLFSROLL";
const END_MAGIC: [u8; 8] = *b"KLFSREND";
/// Where a checkpoint keeps its key: after the largest inode map list.
const CHECKPOINT_KEY: usize = 40 + 8 * MAX_IMAP_BLOCKS;
/// Then the address of the usage table's index, the number of orphans
/// (`TOO_MANY` when they did not fit), and the orphans.
const CHECKPOINT_USAGE: usize = CHECKPOINT_KEY + 8;
const CHECKPOINT_ORPHAN_COUNT: usize = CHECKPOINT_USAGE + 8;
const CHECKPOINT_ORPHANS: usize = CHECKPOINT_ORPHAN_COUNT + 8;
const TOO_MANY: u32 = u32::MAX;
/// Orphans a checkpoint can list.
pub const MAX_ORPHANS: usize = (CHECKSUM - CHECKPOINT_ORPHANS) / 8;
/// Inodes one partial commit can name.
pub const ROLL_ENTRIES: usize = 240;
const INODE_MAGIC: [u8; 4] = *b"INOD";

/// FNV-1a, 64 bits: enough to tell a whole block from a torn or stray one.
pub fn checksum(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

fn seal(block: &mut [u8]) {
    let sum = checksum(&block[..CHECKSUM]);
    block[CHECKSUM..].copy_from_slice(&sum.to_le_bytes());
}

fn sealed(block: &[u8]) -> bool {
    block.len() == BLOCK && checksum(&block[..CHECKSUM]).to_le_bytes() == block[CHECKSUM..]
}

fn get<const N: usize>(block: &[u8], at: usize) -> [u8; N] {
    block[at..at + N].try_into().expect("in the block")
}

fn u32_at(block: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(get(block, at))
}

fn u64_at(block: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(get(block, at))
}

fn put(block: &mut [u8], at: usize, bytes: &[u8]) {
    block[at..at + bytes.len()].copy_from_slice(bytes);
}

/// The sizes of a file system.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Superblock {
    pub blocks: u64,
    pub segments: u32,
}

impl Superblock {
    /// The layout for a device of `blocks` blocks; `None` if it is too
    /// small for a log of at least four segments.
    pub fn for_device(blocks: u64) -> Option<Superblock> {
        let segments = (blocks.checked_sub(LOG_START)? / SEGMENT_BLOCKS).min(MAX_SEGMENTS.into());
        (segments >= 4).then_some(Superblock {
            blocks,
            segments: segments as u32,
        })
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut block = alloc::vec![0; BLOCK];
        put(&mut block, 0, &MAGIC);
        put(&mut block, 8, &VERSION.to_le_bytes());
        put(&mut block, 12, &(BLOCK as u32).to_le_bytes());
        put(&mut block, 16, &self.blocks.to_le_bytes());
        put(&mut block, 24, &(SEGMENT_BLOCKS as u32).to_le_bytes());
        put(&mut block, 28, &self.segments.to_le_bytes());
        seal(&mut block);
        block
    }

    /// The superblock, if this is one of this version that fits a device
    /// of `device_blocks` blocks.
    pub fn decode(block: &[u8], device_blocks: u64) -> Result<Superblock> {
        if !sealed(block) || get::<8>(block, 0) != MAGIC {
            return Err(Errno::EINVAL);
        }
        let fits = u32_at(block, 8) == VERSION
            && u32_at(block, 12) as usize == BLOCK
            && u32_at(block, 24) as u64 == SEGMENT_BLOCKS;
        let superblock = Superblock {
            blocks: u64_at(block, 16),
            segments: u32_at(block, 28),
        };
        let end = LOG_START + u64::from(superblock.segments) * SEGMENT_BLOCKS;
        if !fits
            || superblock.blocks > device_blocks
            || end > superblock.blocks
            || superblock.segments > MAX_SEGMENTS
        {
            return Err(Errno::EINVAL);
        }
        Ok(superblock)
    }

    /// The segment block `address` is in, if it is in the log.
    pub fn segment_of(&self, address: u64) -> Option<u32> {
        let segment = address.checked_sub(LOG_START)? / SEGMENT_BLOCKS;
        (segment < u64::from(self.segments)).then_some(segment as u32)
    }

    pub fn segment_start(segment: u32) -> u64 {
        LOG_START + u64::from(segment) * SEGMENT_BLOCKS
    }

    /// Blocks the segment usage table takes.
    pub fn usage_blocks(&self) -> usize {
        (self.segments as usize).div_ceil(USAGE_PER_BLOCK)
    }
}

/// A checkpoint: the state of the file system at one moment.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Checkpoint {
    pub sequence: u64,
    /// Where the log goes on.
    pub head_segment: u32,
    pub head_offset: u32,
    pub next_inode: u64,
    /// The inode map's blocks.
    pub imap: Vec<u64>,
    /// What the partial commits after it have to carry: chosen anew with
    /// every checkpoint, so that a block written in an earlier life of a
    /// segment never passes for one. 0 in checkpoints from before them.
    pub key: u64,
    /// The block that names the segment usage table's blocks; 0 for none.
    pub usage: u64,
    /// Inodes without a name, which were open when it was written: removed
    /// on mounting. `None` when there were too many to list.
    pub orphans: Option<Vec<u64>>,
}

impl Checkpoint {
    pub fn encode(&self) -> Vec<u8> {
        let mut block = alloc::vec![0; BLOCK];
        put(&mut block, 0, &CHECKPOINT_MAGIC);
        put(&mut block, 8, &self.sequence.to_le_bytes());
        put(&mut block, 16, &self.head_segment.to_le_bytes());
        put(&mut block, 20, &self.head_offset.to_le_bytes());
        put(&mut block, 24, &self.next_inode.to_le_bytes());
        put(&mut block, 32, &(self.imap.len() as u32).to_le_bytes());
        for (index, address) in self.imap.iter().enumerate() {
            put(&mut block, 40 + 8 * index, &address.to_le_bytes());
        }
        put(&mut block, CHECKPOINT_KEY, &self.key.to_le_bytes());
        put(&mut block, CHECKPOINT_USAGE, &self.usage.to_le_bytes());
        match &self.orphans {
            Some(orphans) if orphans.len() <= MAX_ORPHANS => {
                put(
                    &mut block,
                    CHECKPOINT_ORPHAN_COUNT,
                    &(orphans.len() as u32).to_le_bytes(),
                );
                for (index, ino) in orphans.iter().enumerate() {
                    put(
                        &mut block,
                        CHECKPOINT_ORPHANS + 8 * index,
                        &ino.to_le_bytes(),
                    );
                }
            }
            _ => put(&mut block, CHECKPOINT_ORPHAN_COUNT, &TOO_MANY.to_le_bytes()),
        }
        seal(&mut block);
        block
    }

    /// The checkpoint, or `None` if the block is not a whole, valid one
    /// for `superblock` (never written, torn, or nonsense).
    pub fn decode(block: &[u8], superblock: &Superblock) -> Option<Checkpoint> {
        if !sealed(block) || get::<8>(block, 0) != CHECKPOINT_MAGIC {
            return None;
        }
        let count = u32_at(block, 32) as usize;
        if count > MAX_IMAP_BLOCKS {
            return None;
        }
        let orphans = match u32_at(block, CHECKPOINT_ORPHAN_COUNT) {
            TOO_MANY => None,
            count if count as usize <= MAX_ORPHANS => Some(
                (0..count as usize)
                    .map(|index| u64_at(block, CHECKPOINT_ORPHANS + 8 * index))
                    .collect::<Vec<u64>>(),
            ),
            _ => return None,
        };
        let checkpoint = Checkpoint {
            sequence: u64_at(block, 8),
            head_segment: u32_at(block, 16),
            head_offset: u32_at(block, 20),
            next_inode: u64_at(block, 24),
            imap: (0..count)
                .map(|index| u64_at(block, 40 + 8 * index))
                .collect(),
            key: u64_at(block, CHECKPOINT_KEY),
            usage: u64_at(block, CHECKPOINT_USAGE),
            orphans,
        };
        let in_log = checkpoint
            .imap
            .iter()
            .chain(core::iter::once(&checkpoint.usage))
            .all(|&address| address == 0 || superblock.segment_of(address).is_some())
            && checkpoint
                .orphans
                .iter()
                .flatten()
                .all(|&ino| ino >= ROOT && ino < checkpoint.next_inode);
        let sane = checkpoint.head_segment < superblock.segments
            && u64::from(checkpoint.head_offset) <= SEGMENT_BLOCKS
            && checkpoint.next_inode > ROOT
            && in_log;
        sane.then_some(checkpoint)
    }
}

/// A partial commit's header.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Roll {
    /// The checkpoint it follows, and that checkpoint's key.
    pub sequence: u64,
    pub key: u64,
    /// Which partial commit after that checkpoint, from 0.
    pub counter: u64,
    /// How many blocks follow it, and their checksum.
    pub blocks: u32,
    pub checksum: u64,
    pub next_inode: u64,
    /// The inodes it writes: number and where.
    pub entries: Vec<(u64, u64)>,
}

impl Roll {
    pub fn encode(&self) -> Vec<u8> {
        let mut block = alloc::vec![0; BLOCK];
        put(&mut block, 0, &ROLL_MAGIC);
        put(&mut block, 8, &self.sequence.to_le_bytes());
        put(&mut block, 16, &self.key.to_le_bytes());
        put(&mut block, 24, &self.counter.to_le_bytes());
        put(&mut block, 32, &self.blocks.to_le_bytes());
        put(&mut block, 36, &(self.entries.len() as u32).to_le_bytes());
        put(&mut block, 40, &self.next_inode.to_le_bytes());
        put(&mut block, 48, &self.checksum.to_le_bytes());
        for (index, (ino, address)) in self.entries.iter().take(ROLL_ENTRIES).enumerate() {
            put(&mut block, 64 + 16 * index, &ino.to_le_bytes());
            put(&mut block, 72 + 16 * index, &address.to_le_bytes());
        }
        seal(&mut block);
        block
    }

    /// The header, or `None` for a block that is not a whole one.
    pub fn decode(block: &[u8]) -> Option<Roll> {
        if !sealed(block) || get::<8>(block, 0) != ROLL_MAGIC {
            return None;
        }
        let count = u32_at(block, 36) as usize;
        if count > ROLL_ENTRIES {
            return None;
        }
        Some(Roll {
            sequence: u64_at(block, 8),
            key: u64_at(block, 16),
            counter: u64_at(block, 24),
            blocks: u32_at(block, 32),
            checksum: u64_at(block, 48),
            next_inode: u64_at(block, 40),
            entries: (0..count)
                .map(|index| {
                    (
                        u64_at(block, 64 + 16 * index),
                        u64_at(block, 72 + 16 * index),
                    )
                })
                .collect(),
        })
    }
}

/// The marker a full commit writes first after partial commits: no
/// partial commit comes after it.
pub fn encode_end(sequence: u64, key: u64) -> Vec<u8> {
    let mut block = alloc::vec![0; BLOCK];
    put(&mut block, 0, &END_MAGIC);
    put(&mut block, 8, &sequence.to_le_bytes());
    put(&mut block, 16, &key.to_le_bytes());
    seal(&mut block);
    block
}

/// The checksum of the blocks a partial commit covers, in order.
pub fn checksum_blocks<'a>(blocks: impl IntoIterator<Item = &'a [u8]>) -> u64 {
    blocks
        .into_iter()
        .fold(0xcbf2_9ce4_8422_2325, |hash, block| {
            block.iter().fold(hash, |hash, &byte| {
                (hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
            })
        })
}

pub fn kind_code(kind: FileType) -> u8 {
    kind.dirent_type()
}

pub fn kind_of(code: u8) -> Option<FileType> {
    Some(match code {
        1 => FileType::Fifo,
        2 => FileType::CharDevice,
        4 => FileType::Directory,
        6 => FileType::BlockDevice,
        8 => FileType::Regular,
        10 => FileType::Symlink,
        12 => FileType::Socket,
        _ => return None,
    })
}

/// An inode as stored.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DiskInode {
    pub ino: u64,
    pub kind: FileType,
    pub permissions: u16,
    pub links: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub rdev: (u32, u32),
    /// A directory's parent (itself for the root).
    pub parent: u64,
    pub direct: Vec<u64>,
    pub indirect: u64,
    pub double: u64,
    pub times: Times,
}

/// Where an inode block keeps its times: after the addresses.
const TIMES: usize = 80 + 8 * DIRECT;

fn put_time(block: &mut [u8], at: usize, time: Duration) {
    put(block, at, &time.as_secs().to_le_bytes());
    put(block, at + 8, &time.subsec_nanos().to_le_bytes());
}

fn time_at(block: &[u8], at: usize) -> Duration {
    Duration::new(u64_at(block, at), u32_at(block, at + 8).min(999_999_999))
}

impl DiskInode {
    pub fn encode(&self) -> Vec<u8> {
        let mut block = alloc::vec![0; BLOCK];
        put(&mut block, 0, &INODE_MAGIC);
        block[4] = kind_code(self.kind);
        put(&mut block, 6, &self.permissions.to_le_bytes());
        put(&mut block, 8, &self.links.to_le_bytes());
        put(&mut block, 12, &self.uid.to_le_bytes());
        put(&mut block, 16, &self.gid.to_le_bytes());
        put(&mut block, 20, &self.rdev.0.to_le_bytes());
        put(&mut block, 24, &self.rdev.1.to_le_bytes());
        put(&mut block, 32, &self.size.to_le_bytes());
        put(&mut block, 40, &self.ino.to_le_bytes());
        put(&mut block, 48, &self.parent.to_le_bytes());
        for (index, address) in self.direct.iter().take(DIRECT).enumerate() {
            put(&mut block, 64 + 8 * index, &address.to_le_bytes());
        }
        put(&mut block, 64 + 8 * DIRECT, &self.indirect.to_le_bytes());
        put(&mut block, 72 + 8 * DIRECT, &self.double.to_le_bytes());
        put_time(&mut block, TIMES, self.times.accessed);
        put_time(&mut block, TIMES + 12, self.times.modified);
        put_time(&mut block, TIMES + 24, self.times.changed);
        seal(&mut block);
        block
    }

    /// The inode, checked to be inode `ino`.
    pub fn decode(block: &[u8], ino: u64) -> Result<DiskInode> {
        if !sealed(block) || get::<4>(block, 0) != INODE_MAGIC || u64_at(block, 40) != ino {
            return Err(Errno::EIO);
        }
        let kind = kind_of(block[4]).ok_or(Errno::EIO)?;
        Ok(DiskInode {
            ino,
            kind,
            permissions: u16::from_le_bytes(get(block, 6)) & 0o7777,
            links: u32_at(block, 8),
            uid: u32_at(block, 12),
            gid: u32_at(block, 16),
            rdev: (u32_at(block, 20), u32_at(block, 24)),
            size: u64_at(block, 32),
            parent: u64_at(block, 48),
            direct: (0..DIRECT)
                .map(|index| u64_at(block, 64 + 8 * index))
                .collect(),
            indirect: u64_at(block, 64 + 8 * DIRECT),
            double: u64_at(block, 72 + 8 * DIRECT),
            times: Times {
                accessed: time_at(block, TIMES),
                modified: time_at(block, TIMES + 12),
                changed: time_at(block, TIMES + 24),
            },
        })
    }
}

/// A block of addresses: an indirect block or a block of the inode map.
pub fn encode_addresses(addresses: &[u64]) -> Vec<u8> {
    let mut block = alloc::vec![0; BLOCK];
    for (index, address) in addresses.iter().take(PER_BLOCK).enumerate() {
        put(&mut block, 8 * index, &address.to_le_bytes());
    }
    block
}

pub fn decode_addresses(block: &[u8]) -> Vec<u64> {
    (0..PER_BLOCK)
        .map(|index| u64_at(block, 8 * index))
        .collect()
}

/// A block of the segment usage table: live blocks per segment.
pub fn encode_usage(usage: &[u32]) -> Vec<u8> {
    let mut block = alloc::vec![0; BLOCK];
    for (index, live) in usage.iter().take(USAGE_PER_BLOCK).enumerate() {
        put(&mut block, 4 * index, &live.to_le_bytes());
    }
    block
}

pub fn decode_usage(block: &[u8]) -> Vec<u32> {
    (0..USAGE_PER_BLOCK)
        .map(|index| u32_at(block, 4 * index))
        .collect()
}

/// A directory's entries, as its file contents: for each, the inode (8
/// bytes), the kind (1), the name's length (1) and the name.
pub fn encode_directory(entries: &BTreeMap<String, (u64, FileType)>) -> Vec<u8> {
    let mut bytes = Vec::new();
    for (name, (ino, kind)) in entries {
        bytes.extend_from_slice(&ino.to_le_bytes());
        bytes.push(kind_code(*kind));
        bytes.push(name.len() as u8);
        bytes.extend_from_slice(name.as_bytes());
    }
    bytes
}

pub fn decode_directory(bytes: &[u8]) -> Result<BTreeMap<String, (u64, FileType)>> {
    let mut entries = BTreeMap::new();
    let mut at = 0;
    while at < bytes.len() {
        let header = bytes.get(at..at + 10).ok_or(Errno::EIO)?;
        let ino = u64_at(header, 0);
        let kind = kind_of(header[8]).ok_or(Errno::EIO)?;
        let len = usize::from(header[9]);
        let name = bytes.get(at + 10..at + 10 + len).ok_or(Errno::EIO)?;
        let name = core::str::from_utf8(name).map_err(|_| Errno::EIO)?;
        if name.is_empty() || name.contains('/') || name == "." || name == ".." || ino == 0 {
            return Err(Errno::EIO);
        }
        entries.insert(String::from(name), (ino, kind));
        at += 10 + len;
    }
    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_superblock_fits_its_device() {
        assert_eq!(Superblock::for_device(100), None);
        let superblock = Superblock::for_device(LOG_START + 10 * SEGMENT_BLOCKS + 5).unwrap();
        assert_eq!(superblock.segments, 10);
        let block = superblock.encode();
        assert_eq!(
            Superblock::decode(&block, superblock.blocks),
            Ok(superblock)
        );
        // Not on a smaller device; not when torn.
        assert!(Superblock::decode(&block, 100).is_err());
        let mut torn = block.clone();
        torn[20] ^= 1;
        assert!(Superblock::decode(&torn, superblock.blocks).is_err());
        assert_eq!(superblock.segment_of(LOG_START), Some(0));
        assert_eq!(superblock.segment_of(LOG_START + 10 * SEGMENT_BLOCKS), None);
        assert_eq!(superblock.segment_of(2), None);
    }

    #[test]
    fn checkpoints_and_inodes_survive_a_round_trip_and_not_damage() {
        let superblock = Superblock::for_device(LOG_START + 8 * SEGMENT_BLOCKS).unwrap();
        let checkpoint = Checkpoint {
            sequence: 9,
            head_segment: 3,
            head_offset: 17,
            next_inode: 40,
            imap: alloc::vec![LOG_START + 5, 0],
            key: 0x1234_5678,
            usage: LOG_START + 9,
            orphans: Some(alloc::vec![7, 39]),
        };
        let block = checkpoint.encode();
        assert_eq!(
            Checkpoint::decode(&block, &superblock),
            Some(checkpoint.clone())
        );
        let mut torn = block;
        torn[100] ^= 0xff;
        assert_eq!(Checkpoint::decode(&torn, &superblock), None);
        let outside = Checkpoint {
            imap: alloc::vec![99_999],
            ..checkpoint.clone()
        };
        assert_eq!(Checkpoint::decode(&outside.encode(), &superblock), None);
        // Too many orphans to list is said as such; an orphan that cannot
        // exist is nonsense.
        let crowded = Checkpoint {
            orphans: Some((2..40).collect()),
            ..checkpoint.clone()
        };
        assert_eq!(
            Checkpoint::decode(&crowded.encode(), &superblock)
                .unwrap()
                .orphans,
            None
        );
        let impossible = Checkpoint {
            orphans: Some(alloc::vec![40]),
            ..checkpoint.clone()
        };
        assert_eq!(Checkpoint::decode(&impossible.encode(), &superblock), None);
        let usage: Vec<u32> = (0..USAGE_PER_BLOCK as u32)
            .map(|segment| segment % 65)
            .collect();
        assert_eq!(decode_usage(&encode_usage(&usage)), usage);
        assert_eq!(
            Checkpoint::decode(&alloc::vec![0; BLOCK], &superblock),
            None
        );

        let mut direct = alloc::vec![0; DIRECT];
        direct[0] = 77;
        direct[DIRECT - 1] = 78;
        let inode = DiskInode {
            ino: 5,
            kind: FileType::Regular,
            permissions: 0o644,
            links: 1,
            uid: 0,
            gid: 0,
            size: 12345,
            rdev: (0, 0),
            parent: 0,
            direct,
            indirect: 79,
            double: 80,
            times: Times {
                accessed: Duration::new(1, 2),
                modified: Duration::new(3, 4),
                changed: Duration::new(5, 6),
            },
        };
        let block = inode.encode();
        assert_eq!(DiskInode::decode(&block, 5), Ok(inode));
        assert_eq!(DiskInode::decode(&block, 6), Err(Errno::EIO));
    }

    #[test]
    fn directories_decode_and_refuse_nonsense() {
        let mut entries = BTreeMap::new();
        entries.insert(String::from("a"), (2, FileType::Regular));
        entries.insert(String::from("sub"), (3, FileType::Directory));
        let bytes = encode_directory(&entries);
        assert_eq!(decode_directory(&bytes), Ok(entries));
        assert_eq!(decode_directory(&bytes[..bytes.len() - 1]), Err(Errno::EIO));
        let mut slash = bytes.clone();
        slash[10] = b'/';
        assert_eq!(decode_directory(&slash), Err(Errno::EIO));
        let addresses: Vec<u64> = (1..=PER_BLOCK as u64).collect();
        assert_eq!(decode_addresses(&encode_addresses(&addresses)), addresses);
    }
}
