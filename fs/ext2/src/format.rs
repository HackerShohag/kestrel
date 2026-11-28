// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The second extended file system's on-disk format, as Linux's
//! `fs/ext2` and e2fsprogs have it. Everything is little-endian.
//!
//! | Where | What |
//! | --- | --- |
//! | byte 1024 | the superblock, 1024 bytes |
//! | the block after it | the group descriptor table, 32 bytes per group |
//! | per group | a block bitmap, an inode bitmap, the inode table, data |
//!
//! Groups 0, 1 and the powers of 3, 5 and 7 keep copies of the
//! superblock and the descriptor table (`sparse_super`; without it every
//! group does). Kestrel updates the primary copies only, as Linux does
//! between checks.
//!
//! Parsing never trusts the image: a field that points outside the file
//! system or a directory entry that does not fit its block is `EIO`, not
//! a panic.

use alloc::string::String;
use alloc::vec::Vec;

use kestrel_vfs::{Errno, FileType, Result};

pub const MAGIC: u16 = 0xEF53;
/// Where the superblock is, whatever the block size.
pub const SUPERBLOCK_OFFSET: u64 = 1024;
pub const SUPERBLOCK_SIZE: usize = 1024;
pub const GROUP_DESCRIPTOR_SIZE: usize = 32;
/// The root directory's inode.
pub const ROOT: u32 = 2;
/// Revision 0's fixed values.
pub const GOOD_OLD_FIRST_INODE: u32 = 11;
pub const GOOD_OLD_INODE_SIZE: u16 = 128;
pub const NAME_MAX: usize = 255;
/// Direct block pointers, then single, double and triple indirect.
pub const DIRECT: usize = 12;
pub const SINGLE: usize = 12;
pub const DOUBLE: usize = 13;
pub const TRIPLE: usize = 14;
/// A symbolic link shorter than this lives in the block pointers.
pub const FAST_LINK: usize = 60;
/// Most names a file may have.
pub const LINK_MAX: u16 = 32000;

/// `s_state`: cleanly unmounted.
pub const STATE_VALID: u16 = 1;

/// Feature bits Kestrel understands. An unknown incompatible feature
/// refuses the mount; an unknown read-only-compatible one makes it
/// read-only; compatible ones may be ignored.
pub const INCOMPAT_FILETYPE: u32 = 0x2;
/// An ext3 journal that has to be replayed first.
pub const INCOMPAT_RECOVER: u32 = 0x4;
pub const INCOMPAT_KNOWN: u32 = INCOMPAT_FILETYPE;
pub const RO_COMPAT_SPARSE_SUPER: u32 = 0x1;
pub const RO_COMPAT_LARGE_FILE: u32 = 0x2;
pub const RO_COMPAT_KNOWN: u32 = RO_COMPAT_SPARSE_SUPER | RO_COMPAT_LARGE_FILE;

/// `i_flags`: a directory with an htree index. The index is backward
/// compatible (its blocks read as ordinary entries); whoever changes the
/// directory without keeping the index clears the flag, as old kernels do.
pub const INDEX_FLAG: u32 = 0x1000;

/// Mode bits of the file type.
pub const S_IFMT: u16 = 0o170000;

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"))
}

fn put_u16(bytes: &mut [u8], at: usize, value: u16) {
    bytes[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

/// The superblock: what Kestrel reads of it, and the bytes it came from,
/// so that writing it back keeps what Kestrel does not know.
#[derive(Clone, Debug)]
pub struct Superblock {
    pub inodes_count: u32,
    pub blocks_count: u32,
    pub free_blocks: u32,
    pub free_inodes: u32,
    pub first_data_block: u32,
    pub log_block_size: u32,
    pub blocks_per_group: u32,
    pub inodes_per_group: u32,
    pub wtime: u32,
    pub magic: u16,
    pub state: u16,
    pub rev_level: u32,
    pub first_inode: u32,
    pub inode_size: u16,
    pub compat: u32,
    pub incompat: u32,
    pub ro_compat: u32,
    raw: Vec<u8>,
}

impl Superblock {
    /// Read and check a superblock. `EINVAL` for one that is not ext2's
    /// or has sizes Kestrel cannot use.
    pub fn parse(bytes: &[u8]) -> Result<Superblock> {
        if bytes.len() < SUPERBLOCK_SIZE {
            return Err(Errno::EINVAL);
        }
        let rev_level = u32_at(bytes, 76);
        let sb = Superblock {
            inodes_count: u32_at(bytes, 0),
            blocks_count: u32_at(bytes, 4),
            free_blocks: u32_at(bytes, 12),
            free_inodes: u32_at(bytes, 16),
            first_data_block: u32_at(bytes, 20),
            log_block_size: u32_at(bytes, 24),
            blocks_per_group: u32_at(bytes, 32),
            inodes_per_group: u32_at(bytes, 40),
            wtime: u32_at(bytes, 48),
            magic: u16_at(bytes, 56),
            state: u16_at(bytes, 58),
            rev_level,
            first_inode: if rev_level == 0 {
                GOOD_OLD_FIRST_INODE
            } else {
                u32_at(bytes, 84)
            },
            inode_size: if rev_level == 0 {
                GOOD_OLD_INODE_SIZE
            } else {
                u16_at(bytes, 88)
            },
            compat: if rev_level == 0 { 0 } else { u32_at(bytes, 92) },
            incompat: if rev_level == 0 { 0 } else { u32_at(bytes, 96) },
            ro_compat: if rev_level == 0 {
                0
            } else {
                u32_at(bytes, 100)
            },
            raw: bytes[..SUPERBLOCK_SIZE].to_vec(),
        };
        let block_size = sb.block_size();
        let sane = sb.magic == MAGIC
            && sb.log_block_size <= 2
            && sb.blocks_per_group != 0
            && sb.blocks_per_group <= 8 * block_size as u32
            && sb.inodes_per_group != 0
            && sb.inodes_per_group <= 8 * block_size as u32
            && sb.blocks_count > sb.first_data_block
            && sb.first_data_block == u32::from(block_size == 1024)
            && sb.inode_size >= 128
            && sb.inode_size.is_power_of_two()
            && usize::from(sb.inode_size) <= block_size
            && sb.first_inode > ROOT
            && sb.first_inode <= sb.inodes_count
            && u64::from(sb.inodes_count)
                <= u64::from(sb.inodes_per_group) * u64::from(sb.groups());
        if !sane {
            return Err(Errno::EINVAL);
        }
        Ok(sb)
    }

    pub fn block_size(&self) -> usize {
        1024 << self.log_block_size.min(6)
    }

    /// How many block groups there are.
    pub fn groups(&self) -> u32 {
        (self.blocks_count - self.first_data_block).div_ceil(self.blocks_per_group.max(1))
    }

    /// Whether group `group` keeps a copy of the superblock.
    pub fn has_backup(&self, group: u32) -> bool {
        if self.ro_compat & RO_COMPAT_SPARSE_SUPER == 0 || group <= 1 {
            return true;
        }
        [3u32, 5, 7].iter().any(|&base| {
            let mut power = base;
            while power < group {
                power = power.saturating_mul(base);
            }
            power == group
        })
    }

    /// The bytes to write back.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut raw = self.raw.clone();
        put_u32(&mut raw, 12, self.free_blocks);
        put_u32(&mut raw, 16, self.free_inodes);
        put_u32(&mut raw, 48, self.wtime);
        put_u16(&mut raw, 58, self.state);
        if self.rev_level != 0 {
            put_u32(&mut raw, 100, self.ro_compat);
        }
        raw
    }
}

/// One group's descriptor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Group {
    pub block_bitmap: u32,
    pub inode_bitmap: u32,
    pub inode_table: u32,
    pub free_blocks: u16,
    pub free_inodes: u16,
    pub used_dirs: u16,
}

impl Group {
    pub fn parse(bytes: &[u8]) -> Group {
        Group {
            block_bitmap: u32_at(bytes, 0),
            inode_bitmap: u32_at(bytes, 4),
            inode_table: u32_at(bytes, 8),
            free_blocks: u16_at(bytes, 12),
            free_inodes: u16_at(bytes, 14),
            used_dirs: u16_at(bytes, 16),
        }
    }

    /// Write the fields over `bytes`, the descriptor as it was.
    pub fn store(&self, bytes: &mut [u8]) {
        put_u32(bytes, 0, self.block_bitmap);
        put_u32(bytes, 4, self.inode_bitmap);
        put_u32(bytes, 8, self.inode_table);
        put_u16(bytes, 12, self.free_blocks);
        put_u16(bytes, 14, self.free_inodes);
        put_u16(bytes, 16, self.used_dirs);
    }
}

/// An inode as it is on disk; the bytes it came from are kept, so that
/// writing it back keeps what Kestrel does not know.
#[derive(Clone, Debug)]
pub struct DiskInode {
    pub mode: u16,
    pub uid: u32,
    pub size: u64,
    pub atime: u32,
    pub ctime: u32,
    pub mtime: u32,
    pub dtime: u32,
    pub gid: u32,
    pub links: u16,
    /// Space used, in 512-byte sectors, indirect blocks included.
    pub sectors: u32,
    pub flags: u32,
    pub block: [u32; 15],
    pub file_acl: u32,
    raw: Vec<u8>,
}

impl DiskInode {
    pub fn parse(bytes: &[u8]) -> DiskInode {
        let mode = u16_at(bytes, 0);
        let mut block = [0u32; 15];
        for (index, pointer) in block.iter_mut().enumerate() {
            *pointer = u32_at(bytes, 40 + 4 * index);
        }
        // The size's upper half is in `i_dir_acl` for regular files
        // (`large_file`); for directories that field is something else.
        let high = if mode & S_IFMT == 0o100000 {
            u64::from(u32_at(bytes, 108))
        } else {
            0
        };
        DiskInode {
            mode,
            uid: u32::from(u16_at(bytes, 2)) | u32::from(u16_at(bytes, 120)) << 16,
            size: u64::from(u32_at(bytes, 4)) | high << 32,
            atime: u32_at(bytes, 8),
            ctime: u32_at(bytes, 12),
            mtime: u32_at(bytes, 16),
            dtime: u32_at(bytes, 20),
            gid: u32::from(u16_at(bytes, 24)) | u32::from(u16_at(bytes, 122)) << 16,
            links: u16_at(bytes, 26),
            sectors: u32_at(bytes, 28),
            flags: u32_at(bytes, 32),
            block,
            file_acl: u32_at(bytes, 104),
            raw: bytes.to_vec(),
        }
    }

    /// A new inode of `size` bytes on disk, all zero but `mode`.
    pub fn new(size: usize, mode: u16) -> DiskInode {
        let mut inode = DiskInode::parse(&alloc::vec![0u8; size]);
        inode.mode = mode;
        inode
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut raw = self.raw.clone();
        put_u16(&mut raw, 0, self.mode);
        put_u16(&mut raw, 2, self.uid as u16);
        put_u32(&mut raw, 4, self.size as u32);
        put_u32(&mut raw, 8, self.atime);
        put_u32(&mut raw, 12, self.ctime);
        put_u32(&mut raw, 16, self.mtime);
        put_u32(&mut raw, 20, self.dtime);
        put_u16(&mut raw, 24, self.gid as u16);
        put_u16(&mut raw, 26, self.links);
        put_u32(&mut raw, 28, self.sectors);
        put_u32(&mut raw, 32, self.flags);
        for (index, pointer) in self.block.iter().enumerate() {
            put_u32(&mut raw, 40 + 4 * index, *pointer);
        }
        put_u32(&mut raw, 104, self.file_acl);
        if self.kind() == FileType::Regular {
            put_u32(&mut raw, 108, (self.size >> 32) as u32);
        }
        put_u16(&mut raw, 120, (self.uid >> 16) as u16);
        put_u16(&mut raw, 122, (self.gid >> 16) as u16);
        raw
    }

    pub fn kind(&self) -> FileType {
        kind_of_mode(self.mode)
    }

    /// The bytes of a symbolic link kept in the block pointers.
    pub fn inline_bytes(&self) -> Vec<u8> {
        self.raw[40..40 + FAST_LINK].to_vec()
    }

    /// Put `bytes` (shorter than [`FAST_LINK`]) in the block pointers.
    pub fn set_inline_bytes(&mut self, bytes: &[u8]) {
        let mut area = [0u8; FAST_LINK];
        area[..bytes.len()].copy_from_slice(bytes);
        for (index, pointer) in self.block.iter_mut().enumerate() {
            *pointer = u32_at(&area, 4 * index);
        }
    }

    /// Whether a symbolic link's target is in the block pointers: it has
    /// no data block of its own (an extended-attribute block aside).
    pub fn is_fast_link(&self, block_size: usize) -> bool {
        let acl = if self.file_acl != 0 {
            block_size as u32 / 512
        } else {
            0
        };
        self.sectors == acl
    }

    /// A device node's numbers, in the old encoding (`i_block[0]`) or the
    /// new one (`i_block[1]`) as Linux writes it for large numbers.
    pub fn rdev(&self) -> (u32, u32) {
        if self.block[0] != 0 {
            let old = self.block[0];
            (old >> 8 & 0xFF, old & 0xFF)
        } else {
            let new = self.block[1];
            (new >> 8 & 0xFFF, (new & 0xFF) | (new >> 12 & 0xF_FF00))
        }
    }

    pub fn set_rdev(&mut self, (major, minor): (u32, u32)) {
        if major < 256 && minor < 256 {
            self.block[0] = major << 8 | minor;
            self.block[1] = 0;
        } else {
            self.block[0] = 0;
            self.block[1] = (minor & 0xFF) | (major & 0xFFF) << 8 | (minor & !0xFF) << 12;
        }
    }
}

pub fn kind_of_mode(mode: u16) -> FileType {
    match mode & S_IFMT {
        0o040000 => FileType::Directory,
        0o120000 => FileType::Symlink,
        0o020000 => FileType::CharDevice,
        0o060000 => FileType::BlockDevice,
        0o010000 => FileType::Fifo,
        0o140000 => FileType::Socket,
        _ => FileType::Regular,
    }
}

pub fn mode_of_kind(kind: FileType) -> u16 {
    match kind {
        FileType::Directory => 0o040000,
        FileType::Symlink => 0o120000,
        FileType::CharDevice => 0o020000,
        FileType::BlockDevice => 0o060000,
        FileType::Fifo => 0o010000,
        FileType::Socket => 0o140000,
        FileType::Regular => 0o100000,
    }
}

/// A directory entry's file type byte (`filetype` feature).
pub fn entry_type(kind: FileType) -> u8 {
    match kind {
        FileType::Regular => 1,
        FileType::Directory => 2,
        FileType::CharDevice => 3,
        FileType::BlockDevice => 4,
        FileType::Fifo => 5,
        FileType::Socket => 6,
        FileType::Symlink => 7,
    }
}

/// One directory entry, where it is in its block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub offset: usize,
    pub inode: u32,
    pub rec_len: usize,
    pub name: String,
    pub file_type: u8,
}

/// The real length of an entry with a name of `len` bytes.
pub fn entry_len(len: usize) -> usize {
    (8 + len + 3) & !3
}

/// The entries of one directory block, free ones (inode 0) included.
/// `EIO` for entries that do not tile the block.
pub fn entries(block: &[u8]) -> Result<Vec<Entry>> {
    let mut out = Vec::new();
    let mut at = 0;
    while at < block.len() {
        if at + 8 > block.len() {
            return Err(Errno::EIO);
        }
        let inode = u32_at(block, at);
        let rec_len = usize::from(u16_at(block, at + 4));
        let name_len = usize::from(block[at + 6]);
        if rec_len < 8
            || !rec_len.is_multiple_of(4)
            || at + rec_len > block.len()
            || (inode != 0 && 8 + name_len > rec_len)
        {
            return Err(Errno::EIO);
        }
        let name = if inode != 0 {
            String::from_utf8_lossy(&block[at + 8..at + 8 + name_len]).into_owned()
        } else {
            String::new()
        };
        out.push(Entry {
            offset: at,
            inode,
            rec_len,
            name,
            file_type: block[at + 7],
        });
        at += rec_len;
    }
    Ok(out)
}

/// Write an entry at `at` in `block`.
pub fn put_entry(
    block: &mut [u8],
    at: usize,
    inode: u32,
    rec_len: usize,
    name: &str,
    file_type: u8,
) {
    put_u32(block, at, inode);
    put_u16(block, at + 4, rec_len as u16);
    block[at + 6] = name.len() as u8;
    block[at + 7] = file_type;
    block[at + 8..at + 8 + name.len()].copy_from_slice(name.as_bytes());
}

/// Whether bit `index` of `bitmap` is set.
pub fn bit(bitmap: &[u8], index: usize) -> bool {
    bitmap[index / 8] & 1 << (index % 8) != 0
}

pub fn set_bit(bitmap: &mut [u8], index: usize, on: bool) {
    if on {
        bitmap[index / 8] |= 1 << (index % 8);
    } else {
        bitmap[index / 8] &= !(1 << (index % 8));
    }
}

/// Make an empty ext2 file system in `image` (its length a multiple of
/// `block_size`), as `mke2fs -t ext2 -O ^resize_inode` would in outline:
/// revision 1, `filetype` and `sparse_super`, 128-byte inodes, one inode
/// per four blocks, a root directory and `lost+found`. For tests, and
/// for programs that want one without `mke2fs`.
pub fn make(image: &mut [u8], block_size: usize, now: u32) -> Result<()> {
    if !matches!(block_size, 1024 | 2048 | 4096) || !image.len().is_multiple_of(block_size) {
        return Err(Errno::EINVAL);
    }
    let blocks = (image.len() / block_size) as u32;
    let first_data_block = u32::from(block_size == 1024);
    let blocks_per_group = 8 * block_size as u32;
    let groups = (blocks - first_data_block).div_ceil(blocks_per_group);
    let inode_size = 128usize;
    let inodes_per_block = (block_size / inode_size) as u32;
    // One inode per four blocks, whole inode-table blocks, at least 16.
    let wanted = (blocks / 4).div_ceil(groups).max(16);
    let inodes_per_group = wanted.div_ceil(inodes_per_block) * inodes_per_block;
    let inodes_per_group = inodes_per_group.min(8 * block_size as u32);
    let table_blocks = inodes_per_group / inodes_per_block;
    let descriptor_blocks = (groups as usize * GROUP_DESCRIPTOR_SIZE).div_ceil(block_size) as u32;
    if blocks < first_data_block + 3 + descriptor_blocks + table_blocks + 2 {
        return Err(Errno::ENOSPC);
    }
    image.fill(0);
    let mut sb_raw = alloc::vec![0u8; SUPERBLOCK_SIZE];
    let probe = Superblock {
        inodes_count: 0,
        blocks_count: blocks,
        free_blocks: 0,
        free_inodes: 0,
        first_data_block,
        log_block_size: (block_size / 1024).trailing_zeros(),
        blocks_per_group,
        inodes_per_group,
        wtime: now,
        magic: MAGIC,
        state: STATE_VALID,
        rev_level: 1,
        first_inode: GOOD_OLD_FIRST_INODE,
        inode_size: inode_size as u16,
        compat: 0,
        incompat: INCOMPAT_FILETYPE,
        ro_compat: RO_COMPAT_SPARSE_SUPER,
        raw: Vec::new(),
    };
    let mut layout = Vec::new();
    let mut free_blocks = 0;
    for group in 0..groups {
        let start = first_data_block + group * blocks_per_group;
        let end = (start + blocks_per_group).min(blocks);
        let backup = if probe.has_backup(group) {
            1 + descriptor_blocks
        } else {
            0
        };
        let block_bitmap = start + backup;
        let inode_bitmap = block_bitmap + 1;
        let inode_table = inode_bitmap + 1;
        let first_free = inode_table + table_blocks;
        if first_free > end {
            return Err(Errno::ENOSPC);
        }
        layout.push((
            start,
            end,
            block_bitmap,
            inode_bitmap,
            inode_table,
            first_free,
        ));
        free_blocks += end - first_free;
    }
    let inodes_count = inodes_per_group * groups;
    let byte = |block: u32| block as usize * block_size;
    // The root directory and lost+found take a block each in group 0, and
    // the first inodes are reserved.
    let (_, _, _, _, _, first_free) = layout[0];
    let root_block = first_free;
    let found_block = first_free + 1;
    free_blocks -= 2;
    let reserved = GOOD_OLD_FIRST_INODE; // inodes 1 to 10, and 11: lost+found
    let mut groups_out = Vec::new();
    for (index, &(start, end, block_bitmap, inode_bitmap, inode_table, first_free)) in
        layout.iter().enumerate()
    {
        let mut bitmap = alloc::vec![0u8; block_size];
        let used_until = if index == 0 {
            first_free + 2
        } else {
            first_free
        };
        for block in start..used_until {
            set_bit(&mut bitmap, (block - start) as usize, true);
        }
        // Bits past the end of a short last group are set, as mke2fs does.
        for bit in (end - start) as usize..8 * block_size {
            set_bit(&mut bitmap, bit, true);
        }
        image[byte(block_bitmap)..byte(block_bitmap) + block_size].copy_from_slice(&bitmap);
        let mut inodes = alloc::vec![0u8; block_size];
        let used_inodes = if index == 0 { reserved } else { 0 };
        for inode in 0..used_inodes {
            set_bit(&mut inodes, inode as usize, true);
        }
        for bit in inodes_per_group as usize..8 * block_size {
            set_bit(&mut inodes, bit, true);
        }
        image[byte(inode_bitmap)..byte(inode_bitmap) + block_size].copy_from_slice(&inodes);
        let group_free = end - used_until;
        groups_out.push(Group {
            block_bitmap,
            inode_bitmap,
            inode_table,
            free_blocks: group_free as u16,
            free_inodes: (inodes_per_group - used_inodes) as u16,
            used_dirs: if index == 0 { 2 } else { 0 },
        });
    }
    // Inodes: the root (2) and lost+found (11).
    let inode_at = |number: u32| {
        let table = groups_out[0].inode_table;
        byte(table) + (number as usize - 1) * inode_size
    };
    for (number, block, parent_links) in [(ROOT, root_block, 3u16), (11, found_block, 2)] {
        let mut inode = DiskInode::new(
            inode_size,
            0o040000 | if number == ROOT { 0o755 } else { 0o700 },
        );
        inode.size = block_size as u64;
        inode.links = parent_links;
        inode.sectors = (block_size / 512) as u32;
        inode.block[0] = block;
        inode.atime = now;
        inode.ctime = now;
        inode.mtime = now;
        let at = inode_at(number);
        image[at..at + inode_size].copy_from_slice(&inode.to_bytes());
        let directory = &mut image[byte(block)..byte(block) + block_size];
        put_entry(directory, 0, number, 12, ".", 2);
        if number == ROOT {
            put_entry(directory, 12, ROOT, 12, "..", 2);
            put_entry(directory, 24, 11, block_size - 24, "lost+found", 2);
        } else {
            put_entry(directory, 12, ROOT, block_size - 12, "..", 2);
        }
    }
    // The superblock and descriptors, with their copies.
    put_u32(&mut sb_raw, 0, inodes_count);
    put_u32(&mut sb_raw, 4, blocks);
    put_u32(&mut sb_raw, 12, free_blocks);
    put_u32(&mut sb_raw, 16, inodes_count - reserved);
    put_u32(&mut sb_raw, 20, first_data_block);
    put_u32(&mut sb_raw, 24, probe.log_block_size);
    put_u32(&mut sb_raw, 28, probe.log_block_size);
    put_u32(&mut sb_raw, 32, blocks_per_group);
    put_u32(&mut sb_raw, 36, blocks_per_group);
    put_u32(&mut sb_raw, 40, inodes_per_group);
    put_u32(&mut sb_raw, 44, now);
    put_u32(&mut sb_raw, 48, now);
    put_u16(&mut sb_raw, 54, 0xFFFF);
    put_u16(&mut sb_raw, 56, MAGIC);
    put_u16(&mut sb_raw, 58, STATE_VALID);
    put_u16(&mut sb_raw, 60, 1);
    put_u32(&mut sb_raw, 64, now);
    put_u32(&mut sb_raw, 76, 1);
    put_u32(&mut sb_raw, 84, GOOD_OLD_FIRST_INODE);
    put_u16(&mut sb_raw, 88, inode_size as u16);
    put_u32(&mut sb_raw, 96, INCOMPAT_FILETYPE);
    put_u32(&mut sb_raw, 100, RO_COMPAT_SPARSE_SUPER);
    let mut descriptors = alloc::vec![0u8; descriptor_blocks as usize * block_size];
    for (index, group) in groups_out.iter().enumerate() {
        group.store(&mut descriptors[index * GROUP_DESCRIPTOR_SIZE..]);
    }
    for (group, &(start, ..)) in layout.iter().enumerate() {
        if !probe.has_backup(group as u32) {
            continue;
        }
        put_u16(&mut sb_raw, 90, group as u16);
        let sb_at = if group == 0 {
            SUPERBLOCK_OFFSET as usize
        } else {
            byte(start)
        };
        image[sb_at..sb_at + SUPERBLOCK_SIZE].copy_from_slice(&sb_raw);
        let descriptors_at = byte(start + 1);
        image[descriptors_at..descriptors_at + descriptors.len()].copy_from_slice(&descriptors);
    }
    Ok(())
}
