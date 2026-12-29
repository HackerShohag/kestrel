// SPDX-License-Identifier: GPL-2.0-only

// sd.c Copyright (C) 1992 Drew Eckhardt
//      Copyright (C) 1993, 1994, 1995, 1999 Eric Youngdale

// Translated in part from Linux 7.3.5's drivers/scsi/sd.c (GPL-2.0-only,
// by Drew Eckhardt, Eric Youngdale and others): the disk names, spinning
// a disk up, reading its capacity and write protection, and building
// READ and WRITE commands. The rest is Kestrel's block layer.

//! SCSI disks: a [`ScsiDevice`] of type disk as a Kestrel block device.
//!
//! [`ScsiDisk::probe`] spins the unit up, reads its capacity and whether
//! it is write-protected, and lists it in [`kestrel_blk::genhd`] as
//! `sda`, `sdb`, ... with its partitions. A write-protected unit, or any
//! unit of a read-only host, is a read-only block device: the block layer
//! refuses writes to it before they become commands, and the host would
//! refuse them again.
//!
//! Requests are issued as READ/WRITE(10), or (16) on a disk beyond 2^32
//! sectors, split at the host's transfer limit, one after another from
//! the submitter's thread, each with [`SD_TIMEOUT`].
//!
//! [`allow_partition_writes`] opens one partition of a disk on a
//! read-only host for writes: it becomes a writable block device, the
//! rest of the disk stays read-only, and the host still refuses every
//! write outside it.

use rust_alloc::string::String;
use rust_alloc::sync::{Arc, Weak};
use rust_alloc::vec::Vec;

use kestrel_blk::genhd::{self, DiskHandle};
use kestrel_blk::{BLOCK_SIZE, Completion, Operation, Request};

use super::{Data, Outcome, SD_TIMEOUT, ScsiDevice, log, opcode, sense_key, to_errno};
use crate::error::{Result, code::*};
use crate::print::Level;
use kestrel_core::sync::SpinLock;

/// How often a command is tried again (`SD_MAX_RETRIES`).
const SD_MAX_RETRIES: u32 = 5;

/// How much READ CAPACITY(16) returns (`RC16_LEN`).
const RC16_LEN: usize = 32;

/// Which `sd` indices are taken (Linux's `sd_index_ida`).
static INDICES: SpinLock<Vec<bool>> = SpinLock::new(Vec::new());

/// The disks `sd` made, for [`allow_partition_writes`].
static DISKS: SpinLock<Vec<Weak<Disk>>> = SpinLock::new(Vec::new());

/// Open the partition labelled `name` for writes, though its disk's host
/// is read-only, and only it: no other blocks of the disk become
/// writable. The label has to name exactly one partition among all disks
/// (`ENOENT` if none, `EINVAL` if more than one), on a disk of `sd`'s
/// (`ENODEV` otherwise). Returns the partition's device name, `sda17` for
/// example.
pub fn allow_partition_writes(name: &str) -> Result<String> {
    let mut found = genhd::disks()
        .into_iter()
        .filter(|entry| entry.partition.as_ref().is_some_and(|p| p.name == name));
    let entry = found.next().ok_or(ENOENT)?;
    if found.next().is_some() {
        return Err(EINVAL);
    }
    let (Some(partition), Some(parent)) = (&entry.partition, &entry.parent) else {
        return Err(EINVAL);
    };
    let disk = {
        let mut disks = DISKS.lock();
        disks.retain(|disk| disk.strong_count() > 0);
        disks
            .iter()
            .filter_map(Weak::upgrade)
            .find(|disk| &disk.name == parent)
            .ok_or(ENODEV)?
    };
    if disk.write_protect {
        return Err(EROFS);
    }
    // A partition's start and length count the disk's logical blocks.
    disk.device
        .allow_writes(partition.start, partition.len, disk.capacity)?;
    log(
        Level::Notice,
        format_args!(
            "sd {}: [{}] {} ({name}) opened for writes: sectors {}..{}",
            disk.device.name(),
            disk.name,
            entry.name,
            partition.start,
            partition.start + partition.len
        ),
    );
    Ok(entry.name)
}

/// The number of a disk, taken until this is dropped.
struct Index(usize);

impl Index {
    /// The first that is free.
    fn take() -> Index {
        let mut taken = INDICES.lock();
        let index = taken.iter().position(|&used| !used).unwrap_or(taken.len());
        if index == taken.len() {
            taken.push(true);
        } else {
            taken[index] = true;
        }
        Index(index)
    }
}

impl Drop for Index {
    fn drop(&mut self) {
        if let Some(used) = INDICES.lock().get_mut(self.0) {
            *used = false;
        }
    }
}

/// Linux's `sd_format_disk_name`: `sda` for 0, `sdz` for 25, `sdaa` for
/// 26: counting in base 26 with an extra nil digit from the second digit
/// on.
pub fn format_disk_name(prefix: &str, index: usize) -> String {
    const BASE: usize = 26;
    let mut letters = Vec::new();
    let mut index = index as isize;
    loop {
        letters.push(b'a' + (index as usize % BASE) as u8);
        index = (index / BASE as isize) - 1;
        if index < 0 {
            break;
        }
    }
    let mut name = String::from(prefix);
    name.extend(letters.iter().rev().map(|&b| b as char));
    name
}

/// Linux's `string_get_size`, without rounding: `bytes` in the largest
/// unit below 1000 (or 1024) of it, to three significant digits.
fn size_string(bytes: u128, binary: bool) -> String {
    let (base, units): (u128, [&str; 9]) = if binary {
        (
            1024,
            ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB", "ZiB", "YiB"],
        )
    } else {
        (1000, ["B", "kB", "MB", "GB", "TB", "PB", "EB", "ZB", "YB"])
    };
    let (mut whole, mut rest, mut unit) = (bytes, 0, 0);
    while whole >= base && unit + 1 < units.len() {
        rest = whole % base;
        whole /= base;
        unit += 1;
    }
    let hundredths = rest * 100 / base;
    let unit = units[unit];
    if whole >= 100 || unit == "B" {
        rust_alloc::format!("{whole} {unit}")
    } else if whole >= 10 {
        rust_alloc::format!("{whole}.{} {unit}", hundredths / 10)
    } else {
        rust_alloc::format!("{whole}.{hundredths:02} {unit}")
    }
}

/// `SD_LAST_BUGGY_SECTORS`: how many sectors at the end `last_sector_bug` is
/// about.
const LAST_BUGGY_SECTORS: u64 = 8;

/// The block device `sd` makes of a unit.
struct Disk {
    device: Arc<ScsiDevice>,
    name: String,
    /// In logical blocks (sectors).
    capacity: u64,
    sector_size: usize,
    write_protect: bool,
    use_16_for_rw: bool,
    /// The most sectors one command transfers.
    max_sectors: usize,
}

/// A unit bound to `sd`: dropping it takes the disk away again.
pub struct ScsiDisk {
    disk: Arc<Disk>,
    _handle: DiskHandle,
    /// After the handle, for fields are dropped in this order: the next disk
    /// gets the number as soon as it is free, and with it the name, which
    /// must not be listed any more.
    _index: Index,
}

impl ScsiDisk {
    /// `sd_probe` and `sd_revalidate_disk`: make `device` a disk.
    pub fn probe(device: Arc<ScsiDevice>) -> Result<ScsiDisk> {
        let index = Index::take();
        let name = format_disk_name("sd", index.0);
        let prefix = rust_alloc::format!("sd {}: [{name}]", device.name());
        spinup_disk(&device, &prefix);
        let (capacity, sector_size) = read_capacity(&device, &prefix)?;
        if capacity == 0 {
            return Err(ENOMEDIUM);
        }
        print_capacity(&prefix, capacity, sector_size);
        if device.host_config().read_before_ms {
            read_block_zero(&device, sector_size);
        }
        let write_protect = read_write_protect_flag(&device, &prefix);
        let config = device.host_config();
        let use_16_for_rw = capacity > 0xffff_ffff;
        let max_bytes = (config.max_sectors as usize * 512).max(sector_size);
        let mut max_sectors = max_bytes / sector_size;
        if !use_16_for_rw {
            max_sectors = max_sectors.min(0xffff);
        }
        let disk = Arc::new(Disk {
            device,
            name: name.clone(),
            capacity,
            sector_size,
            write_protect,
            use_16_for_rw,
            max_sectors,
        });
        let (handle, warnings) = genhd::add_disk(&name, disk.clone()).map_err(super::from_errno)?;
        DISKS.lock().push(Arc::downgrade(&disk));
        for warning in warnings {
            log(Level::Warning, format_args!("{prefix} {warning}"));
        }
        let mut partitions = String::new();
        for entry in genhd::disks() {
            if entry.parent.as_deref() == Some(name.as_str()) {
                partitions.push(' ');
                partitions.push_str(&entry.name);
            }
        }
        log(Level::Info, format_args!(" {name}:{partitions}"));
        log(
            Level::Notice,
            format_args!(
                "{prefix} Attached SCSI {}disk",
                if disk.device.inquiry().removable {
                    "removable "
                } else {
                    ""
                }
            ),
        );
        Ok(ScsiDisk {
            disk,
            _handle: handle,
            _index: index,
        })
    }

    /// The disk's name, `sda` for example.
    pub fn name(&self) -> &str {
        &self.disk.name
    }

    /// Its size in logical blocks.
    pub fn capacity(&self) -> u64 {
        self.disk.capacity
    }

    /// The size of its logical blocks.
    pub fn sector_size(&self) -> usize {
        self.disk.sector_size
    }

    /// Whether it refuses writes.
    pub fn read_only(&self) -> bool {
        self.disk.read_only()
    }
}

impl Drop for ScsiDisk {
    fn drop(&mut self) {
        // `sd_shutdown`: what the unit has cached is kept, if it is still
        // there.
        if !self.disk.read_only() {
            let _ = self.disk.synchronize_cache();
        }
    }
}

/// Linux's `media_not_present`.
fn media_not_present(outcome: &Outcome) -> bool {
    outcome.sense.is_some_and(|sense| {
        matches!(
            sense.sense_key,
            sense_key::UNIT_ATTENTION | sense_key::NOT_READY
        ) && sense.asc == 0x3a
    })
}

/// Linux's `sd_spinup_disk`: wait for the unit to become ready, and
/// start it if it says it needs a START STOP UNIT.
fn spinup_disk(device: &ScsiDevice, prefix: &str) {
    let tur = [opcode::TEST_UNIT_READY, 0, 0, 0, 0, 0];
    let mut spinning: Option<u32> = None;
    let mut last: Option<Outcome>;
    loop {
        // Up to three tries while the status is not good, but not for a
        // missing medium.
        let mut outcome = None;
        for _ in 0..3 {
            match device.execute_cmd(&tur, Data::None, SD_TIMEOUT, SD_MAX_RETRIES) {
                Ok(result) => {
                    outcome = Some(result);
                    if result.is_good() || media_not_present(&result) {
                        break;
                    }
                }
                Err(error) => {
                    log(
                        Level::Notice,
                        format_args!("{prefix} Test Unit Ready failed: {error:?}"),
                    );
                    return;
                }
            }
        }
        let Some(outcome) = outcome else { return };
        last = Some(outcome);
        if media_not_present(&outcome) {
            return;
        }
        if !outcome.is_check_condition() {
            if spinning.is_none() && !outcome.is_good() {
                log(
                    Level::Notice,
                    format_args!(
                        "{prefix} Test Unit Ready failed: status 0x{:02x}",
                        outcome.status
                    ),
                );
            }
            break;
        }
        let sense = outcome.sense;
        match sense {
            Some(sense) if sense.sense_key == sense_key::NOT_READY => {
                // Manual intervention, standby, unavailable, sanitize or
                // depopulation in progress: starting would not help.
                if sense.asc == 4 && matches!(sense.ascq, 0x03 | 0x0b | 0x0c | 0x1b | 0x24 | 0x25) {
                    break;
                }
                if spinning.is_none() {
                    log(Level::Notice, format_args!("{prefix} Spinning up disk..."));
                    let start = [opcode::START_STOP, 1, 0, 0, 1, 0];
                    let _ = device.execute_cmd(&start, Data::None, SD_TIMEOUT, SD_MAX_RETRIES);
                    spinning = Some(100);
                }
            }
            // Slow USB flash firmware reports this while it starts.
            Some(sense) if sense.sense_key == sense_key::UNIT_ATTENTION && sense.asc == 0x28 => {
                if spinning.is_none() {
                    spinning = Some(5);
                }
            }
            _ => {
                if spinning.is_none() {
                    log(
                        Level::Notice,
                        format_args!("{prefix} Unit Not Ready: sense {sense:?}"),
                    );
                }
                break;
            }
        }
        match &mut spinning {
            Some(0) => break,
            Some(left) => *left -= 1,
            None => break,
        }
        crate::time::delay::msleep(1000);
    }
    if spinning.is_some() {
        let ready = last.is_some_and(|outcome| outcome.is_good());
        log(
            Level::Notice,
            format_args!(
                "{prefix} {}",
                if ready { "ready" } else { "not responding..." }
            ),
        );
    }
}

/// Linux's `sd_read_block_zero`, whose only purpose is that the unit was read.
fn read_block_zero(device: &ScsiDevice, sector_size: usize) {
    let mut buffer = rust_alloc::vec![0; sector_size];
    let data = Data::FromDevice(&mut buffer);
    let _ = device.execute_cmd(&rw10(false, 0, 1), data, SD_TIMEOUT, SD_MAX_RETRIES);
}

/// Linux's `sd_read_capacity`: READ CAPACITY(16) first if the host takes
/// 16-byte commands and the unit claims SPC-3 or later, else (10), and
/// (16) after it if (10) says the disk is larger than 2^32 sectors.
/// Returns the number of sectors and their size.
fn read_capacity(device: &ScsiDevice, prefix: &str) -> Result<(u64, usize)> {
    let config = device.host_config();
    let try_16 =
        config.max_cmd_len >= 16 && !config.try_rc_10_first && device.inquiry().version > 4;
    let (capacity, sector_size) = if try_16 {
        match read_capacity_16(device) {
            Ok(found) => found,
            Err(error) if error == ENODEV => return Err(error),
            Err(_) => read_capacity_10(device, prefix)?,
        }
    } else {
        let (capacity, sector_size) = read_capacity_10(device, prefix)?;
        if capacity > 0xffff_ffff {
            log(
                Level::Notice,
                format_args!("{prefix} Very big device. Trying to use READ CAPACITY(16)."),
            );
            read_capacity_16(device).unwrap_or_else(|_| {
                log(
                    Level::Notice,
                    format_args!("{prefix} Using 0xffffffff as device size"),
                );
                (1 + 0xffff_ffff, sector_size)
            })
        } else {
            (capacity, sector_size)
        }
    };
    let sector_size = if sector_size == 0 {
        log(
            Level::Notice,
            format_args!("{prefix} Sector size 0 reported, assuming 512."),
        );
        512
    } else {
        sector_size
    };
    // The block layer counts in 4096-byte blocks, which have to be whole
    // sectors.
    if !(512..=BLOCK_SIZE).contains(&sector_size) || !sector_size.is_power_of_two() {
        log(
            Level::Notice,
            format_args!("{prefix} Unsupported sector size {sector_size}."),
        );
        return Err(EINVAL);
    }
    Ok((capacity, sector_size))
}

/// Linux's `read_capacity_16`. `ENODEV` if there is no medium, `EINVAL`
/// if the unit does not know the command.
fn read_capacity_16(device: &ScsiDevice) -> Result<(u64, usize)> {
    let mut cdb = [0u8; 16];
    cdb[0] = opcode::SERVICE_ACTION_IN_16;
    cdb[1] = opcode::SAI_READ_CAPACITY_16;
    cdb[13] = RC16_LEN as u8;
    let mut buffer = [0u8; RC16_LEN];
    let mut resets = 3;
    let mut tries = 3;
    loop {
        buffer.fill(0);
        let outcome = device.execute_cmd(
            &cdb,
            Data::FromDevice(&mut buffer),
            SD_TIMEOUT,
            SD_MAX_RETRIES,
        )?;
        if outcome.is_good() {
            break;
        }
        if media_not_present(&outcome) {
            return Err(ENODEV);
        }
        if let Some(sense) = outcome.sense {
            if sense.sense_key == sense_key::ILLEGAL_REQUEST
                && matches!(sense.asc, 0x20 | 0x24)
                && sense.ascq == 0
            {
                return Err(EINVAL);
            }
            if sense.sense_key == sense_key::UNIT_ATTENTION && sense.asc == 0x29 && sense.ascq == 0
            {
                resets -= 1;
                if resets > 0 {
                    continue;
                }
            }
        }
        tries -= 1;
        if tries == 0 {
            return Err(EINVAL);
        }
    }
    let sector_size = u32::from_be_bytes(buffer[8..12].try_into().expect("four bytes"));
    let lba = u64::from_be_bytes(buffer[0..8].try_into().expect("eight bytes"));
    // Protection information (P_TYPE in byte 12) is not supported: a
    // formatted disk with it would need 520-byte sectors.
    if buffer[12] & 1 != 0 {
        return Err(ENODEV);
    }
    Ok((lba.saturating_add(1), sector_size as usize))
}

/// Linux's `read_capacity_10`.
fn read_capacity_10(device: &ScsiDevice, prefix: &str) -> Result<(u64, usize)> {
    let cdb = [opcode::READ_CAPACITY, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    let mut buffer = [0u8; 8];
    let outcome = device.execute_cmd(
        &cdb,
        Data::FromDevice(&mut buffer),
        SD_TIMEOUT,
        SD_MAX_RETRIES,
    )?;
    if media_not_present(&outcome) {
        return Err(ENODEV);
    }
    if !outcome.is_good() {
        log(
            Level::Notice,
            format_args!(
                "{prefix} Read Capacity(10) failed: status 0x{:02x}, sense {:?}",
                outcome.status, outcome.sense
            ),
        );
        return Err(EINVAL);
    }
    let sector_size = u32::from_be_bytes(buffer[4..8].try_into().expect("four bytes"));
    let lba = u32::from_be_bytes(buffer[0..4].try_into().expect("four bytes"));
    Ok((u64::from(lba) + 1, sector_size as usize))
}

/// Linux's `sd_print_capacity`.
fn print_capacity(prefix: &str, capacity: u64, sector_size: usize) {
    let bytes = u128::from(capacity) * sector_size as u128;
    log(
        Level::Notice,
        format_args!(
            "{prefix} {capacity} {sector_size}-byte logical blocks: ({}/{})",
            size_string(bytes, false),
            size_string(bytes, true)
        ),
    );
}

/// Linux's `sd_read_write_protect_flag`: MODE SENSE for all pages with
/// four bytes, then page 0, then all pages with 255 bytes (or only once, with
/// 192, if the host wants it so); the WP bit of the device-specific parameter. A unit that answers none of them is
/// taken to be writable (the host may still be read-only).
fn read_write_protect_flag(device: &ScsiDevice, prefix: &str) -> bool {
    let attempts: &[(u8, usize)] = if device.host_config().use_192_bytes_for_3f {
        &[(0x3f, 192)]
    } else {
        &[(0x3f, 4), (0, 4), (0x3f, 255)]
    };
    for &(page, len) in attempts {
        if let Some(device_specific) = mode_sense_device_specific(device, page, len) {
            let protected = device_specific & 0x80 != 0;
            log(
                Level::Notice,
                format_args!(
                    "{prefix} Write Protect is {}",
                    if protected { "on" } else { "off" }
                ),
            );
            return protected;
        }
    }
    log(
        Level::Warning,
        format_args!("{prefix} Test WP failed, assume Write Enabled"),
    );
    false
}

/// Linux's `scsi_mode_sense`, for the header's device-specific byte.
fn mode_sense_device_specific(device: &ScsiDevice, page: u8, len: usize) -> Option<u8> {
    let use_10 = device.host_config().use_10_for_ms;
    let mut buffer = Vec::new();
    let outcome = if use_10 {
        let len = len.max(8);
        buffer.resize(len, 0);
        let cdb = [
            opcode::MODE_SENSE_10,
            0,
            page,
            0,
            0,
            0,
            0,
            (len >> 8) as u8,
            len as u8,
            0,
        ];
        device.execute_cmd(
            &cdb,
            Data::FromDevice(&mut buffer),
            SD_TIMEOUT,
            SD_MAX_RETRIES,
        )
    } else {
        buffer.resize(len, 0);
        let cdb = [opcode::MODE_SENSE, 0, page, 0, len as u8, 0];
        device.execute_cmd(
            &cdb,
            Data::FromDevice(&mut buffer),
            SD_TIMEOUT,
            SD_MAX_RETRIES,
        )
    }
    .ok()?;
    if !outcome.is_good() {
        return None;
    }
    Some(if use_10 { buffer[3] } else { buffer[2] })
}

/// Linux's `sd_setup_rw10_cmnd`.
fn rw10(write: bool, lba: u64, sectors: usize) -> [u8; 10] {
    let mut cdb = [0u8; 10];
    cdb[0] = if write {
        opcode::WRITE_10
    } else {
        opcode::READ_10
    };
    cdb[2..6].copy_from_slice(&(lba as u32).to_be_bytes());
    cdb[7..9].copy_from_slice(&(sectors as u16).to_be_bytes());
    cdb
}

/// Linux's `sd_setup_rw16_cmnd`.
fn rw16(write: bool, lba: u64, sectors: usize) -> [u8; 16] {
    let mut cdb = [0u8; 16];
    cdb[0] = if write {
        opcode::WRITE_16
    } else {
        opcode::READ_16
    };
    cdb[2..10].copy_from_slice(&lba.to_be_bytes());
    cdb[10..14].copy_from_slice(&(sectors as u32).to_be_bytes());
    cdb
}

impl Disk {
    fn read_only(&self) -> bool {
        self.write_protect || self.device.host_config().read_only
    }

    /// Whether a write of `blocks` blocks of the block layer from `block`
    /// on would pass the host.
    fn writable(&self, block: u64, blocks: u64) -> bool {
        let per_block = (BLOCK_SIZE / self.sector_size) as u64;
        match (block.checked_mul(per_block), blocks.checked_mul(per_block)) {
            (Some(lba), Some(count)) => !self.write_protect && self.device.writable(lba, count),
            _ => false,
        }
    }

    /// How many of `sectors` from `lba` on one command may transfer.
    fn at_once(&self, lba: u64, sectors: usize) -> usize {
        let sectors = sectors.min(self.max_sectors);
        let buggy = self.capacity.saturating_sub(LAST_BUGGY_SECTORS);
        if !self.device.host_config().last_sector_bug || lba + sectors as u64 <= buggy {
            sectors
        } else if lba < buggy {
            (buggy - lba) as usize
        } else {
            1
        }
    }

    /// Transfer `data` from sector `lba` on, in commands of at most
    /// `max_sectors`.
    fn transfer(&self, write: bool, lba: u64, data: &mut [u8]) -> Result {
        let mut rest = data;
        let mut next = lba;
        while !rest.is_empty() {
            let lba = next;
            let sectors = self.at_once(lba, rest.len() / self.sector_size);
            let (piece, after) =
                core::mem::take(&mut rest).split_at_mut(sectors * self.sector_size);
            rest = after;
            next += sectors as u64;
            let cdb16;
            let cdb10;
            let cdb: &[u8] = if self.use_16_for_rw {
                cdb16 = rw16(write, lba, sectors);
                &cdb16
            } else {
                cdb10 = rw10(write, lba, sectors);
                &cdb10
            };
            let data = if write {
                Data::ToDevice(piece)
            } else {
                Data::FromDevice(piece)
            };
            let outcome = self
                .device
                .execute_cmd(cdb, data, SD_TIMEOUT, SD_MAX_RETRIES)?;
            if !outcome.is_good() {
                log(
                    Level::Err,
                    format_args!(
                        "sd {}: [{}] {} of {sectors} sectors at {lba} failed: status 0x{:02x}, sense {:?}",
                        self.device.name(),
                        self.name,
                        if write { "write" } else { "read" },
                        outcome.status,
                        outcome.sense
                    ),
                );
                return Err(if outcome.sense_is(sense_key::DATA_PROTECT, None, None) {
                    EROFS
                } else {
                    EIO
                });
            }
        }
        Ok(())
    }

    /// SYNCHRONIZE CACHE(10) for the whole disk; a unit without a cache
    /// that refuses it has nothing to flush.
    fn synchronize_cache(&self) -> Result {
        let cdb = [opcode::SYNCHRONIZE_CACHE, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let outcome = self
            .device
            .execute_cmd(&cdb, Data::None, SD_TIMEOUT, SD_MAX_RETRIES)?;
        if outcome.is_good() || outcome.sense_is(sense_key::ILLEGAL_REQUEST, None, None) {
            Ok(())
        } else {
            Err(EIO)
        }
    }
}

impl kestrel_blk::Device for Disk {
    fn blocks(&self) -> u64 {
        self.capacity * self.sector_size as u64 / BLOCK_SIZE as u64
    }

    fn read_only(&self) -> bool {
        Disk::read_only(self)
    }

    fn writable(&self, block: u64, blocks: u64) -> bool {
        Disk::writable(self, block, blocks)
    }

    fn logical_block_size(&self) -> usize {
        self.sector_size
    }

    fn submit(&self, _queue: usize, mut request: Request, done: Completion) {
        let lba = request.block * (BLOCK_SIZE / self.sector_size) as u64;
        let result = match request.operation {
            Operation::Read => self.transfer(false, lba, &mut request.data),
            Operation::Write => self.transfer(true, lba, &mut request.data),
            Operation::Flush => self.synchronize_cache(),
            // Never asked: the disk says it has neither (it would be a
            // write the phone's disk must not get outside userdata, and
            // UNMAP and WRITE SAME are not translated).
            Operation::Discard { .. } | Operation::WriteZeroes { .. } => {
                return done.complete(Err(kestrel_vfs::Errno::EOPNOTSUPP));
            }
        };
        done.complete(result.map(|()| request.data).map_err(to_errno));
    }
}
