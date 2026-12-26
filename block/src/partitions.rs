// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Partitions: what a disk's partition table says, and each partition as
//! a device of its own, a window on the disk.
//!
//! [`scan`] reads the table as Linux's `check_partition` does, with the
//! one format Kestrel knows so far, GPT ([`efi`]). A partition that does
//! not start and end on a block of the block layer (a disk with 512-byte
//! sectors and a partition at an odd sector) is skipped with a warning,
//! since requests are whole blocks. A partition is read-only if its disk
//! is.

pub mod efi;

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt::Write;

use crate::{BLOCK_SIZE, Completion, Device, Disk, Operation, Request, Transfer};
use kestrel_vfs::{Errno, Result};

/// One entry of a partition table. Start and length are in the disk's
/// logical blocks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Partition {
    /// Its number: the table entry's, from 1 (`sda3` is number 3).
    pub number: u32,
    pub start: u64,
    pub len: u64,
    pub type_guid: [u8; 16],
    pub uuid: [u8; 16],
    pub attributes: u64,
    /// Its label, in ASCII.
    pub name: String,
}

/// A GUID as Linux prints it (`%pUl`): the first three fields from
/// little-endian.
pub fn guid_to_string(guid: &[u8; 16]) -> String {
    let mut text = String::new();
    let order = [3, 2, 1, 0, 5, 4, 7, 6, 8, 9, 10, 11, 12, 13, 14, 15];
    for (at, &index) in order.iter().enumerate() {
        if matches!(at, 4 | 6 | 8 | 10) {
            text.push('-');
        }
        let _ = write!(text, "{:02x}", guid[index]);
    }
    text
}

/// What [`scan`] found.
pub struct Table {
    pub partitions: Vec<Partition>,
    /// What Linux would warn about, and partitions skipped.
    pub warnings: Vec<String>,
}

/// Reads a disk's logical blocks through whole blocks of the block layer.
struct DiskReader<'a> {
    disk: &'a Disk,
    lba_size: usize,
}

impl efi::Reader for DiskReader<'_> {
    fn read_lba(&mut self, lba: u64, count: usize) -> Option<Vec<u8>> {
        let start = lba.checked_mul(self.lba_size as u64)?;
        let end = start.checked_add(count as u64)?;
        let first = start / BLOCK_SIZE as u64;
        let last = end.div_ceil(BLOCK_SIZE as u64).min(self.disk.blocks());
        if first >= last {
            return None;
        }
        let blocks = self.disk.read(first, (last - first) as usize).ok()?;
        let from = (start - first * BLOCK_SIZE as u64) as usize;
        let to = (from + count).min(blocks.len());
        Some(blocks[from..to].to_vec())
    }
}

/// Read `device`'s partition table. `Ok` with no partitions if it has
/// none Kestrel knows; an error if the disk cannot be read at all.
pub fn scan(device: &Arc<dyn Device>, force_gpt: bool) -> Result<Table> {
    let disk = Disk::new(device.clone());
    let lba_size = device.logical_block_size();
    if lba_size == 0 || !BLOCK_SIZE.is_multiple_of(lba_size) {
        return Err(Errno::EINVAL);
    }
    disk.read(0, 1)?;
    let total_lbas = disk.blocks() * (BLOCK_SIZE / lba_size) as u64;
    let mut reader = DiskReader {
        disk: &disk,
        lba_size,
    };
    let Some(found) = efi::efi_partition(&mut reader, lba_size, total_lbas, force_gpt) else {
        return Ok(Table {
            partitions: Vec::new(),
            warnings: Vec::new(),
        });
    };
    let mut warnings: Vec<String> = found.warnings.iter().map(|&text| text.into()).collect();
    let per_block = (BLOCK_SIZE / lba_size) as u64;
    let partitions = found
        .partitions
        .into_iter()
        .filter(|partition| {
            let aligned = partition.start.is_multiple_of(per_block)
                && partition.len.is_multiple_of(per_block);
            if !aligned {
                warnings.push(alloc::format!(
                    "partition {} is not aligned to {} bytes; skipped",
                    partition.number,
                    BLOCK_SIZE
                ));
            }
            aligned
        })
        .collect();
    Ok(Table {
        partitions,
        warnings,
    })
}

/// A partition as a device: requests go to its disk, moved by its start.
pub struct PartitionDevice {
    disk: Arc<dyn Device>,
    /// Where it starts and how long it is, in blocks of the block layer.
    start: u64,
    blocks: u64,
    partition: Partition,
}

impl PartitionDevice {
    /// The device for `partition` of `disk`. `EINVAL` if it lies outside
    /// the disk or off the block layer's blocks.
    pub fn new(disk: Arc<dyn Device>, partition: Partition) -> Result<PartitionDevice> {
        let per_block = (BLOCK_SIZE / disk.logical_block_size().max(1)) as u64;
        if per_block == 0
            || !partition.start.is_multiple_of(per_block)
            || !partition.len.is_multiple_of(per_block)
        {
            return Err(Errno::EINVAL);
        }
        let start = partition.start / per_block;
        let blocks = partition.len / per_block;
        let end = start.checked_add(blocks).ok_or(Errno::EINVAL)?;
        if blocks == 0 || end > disk.blocks() {
            return Err(Errno::EINVAL);
        }
        Ok(PartitionDevice {
            disk,
            start,
            blocks,
            partition,
        })
    }

    /// The table entry it was made from.
    pub fn partition(&self) -> &Partition {
        &self.partition
    }
}

impl Device for PartitionDevice {
    fn blocks(&self) -> u64 {
        self.blocks
    }

    fn queues(&self) -> usize {
        self.disk.queues()
    }

    /// Read-only unless its disk takes writes everywhere in it: a
    /// partition is opened for writes as a whole or not at all.
    fn read_only(&self) -> bool {
        !self.disk.writable(self.start, self.blocks)
    }

    fn writable(&self, block: u64, blocks: u64) -> bool {
        block
            .checked_add(blocks)
            .is_some_and(|end| end <= self.blocks)
            && self.disk.writable(self.start + block, blocks)
    }

    fn logical_block_size(&self) -> usize {
        self.disk.logical_block_size()
    }

    fn max_blocks(&self) -> usize {
        self.disk.max_blocks()
    }

    fn max_blocks_in_place(&self) -> usize {
        self.disk.max_blocks_in_place()
    }

    fn max_discard_sectors(&self) -> u32 {
        self.disk.max_discard_sectors()
    }

    fn discard_granularity(&self) -> u32 {
        self.disk.discard_granularity()
    }

    fn max_write_zeroes_sectors(&self) -> u32 {
        self.disk.max_write_zeroes_sectors()
    }

    fn start_sector(&self) -> u64 {
        self.disk.start_sector() + self.start * (BLOCK_SIZE as u64 / crate::SECTOR_SIZE)
    }

    fn submit(&self, queue: usize, mut request: Request, done: Completion) {
        // The partition's `Disk` checked the request against its length,
        // and `new` checked the partition against its disk.
        request.block += self.start;
        let offset = self.start * (BLOCK_SIZE as u64 / crate::SECTOR_SIZE);
        match &mut request.operation {
            Operation::Discard { sector, .. } | Operation::WriteZeroes { sector, .. } => {
                *sector += offset;
            }
            _ => {}
        }
        self.disk.submit(queue, request, done);
    }

    fn submit_in_place(&self, queue: usize, mut transfer: Transfer, done: Completion) {
        transfer.block += self.start;
        self.disk.submit_in_place(queue, transfer, done);
    }
}

#[cfg(test)]
pub(crate) mod tests;
