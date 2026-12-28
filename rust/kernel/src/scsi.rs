// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! SCSI: the midlayer between disk drivers and host adapters.
//!
//! Linux's Rust crate has no SCSI API, so this one is Kestrel's own, with
//! the shape of Linux's C midlayer: a host adapter driver implements
//! [`HostTemplate`] (`struct scsi_host_template`) and gets [`Command`]s
//! (`struct scsi_cmnd`) through [`HostTemplate::queuecommand`], which it
//! completes with [`Command::done`] (`scsi_done`), from its interrupt
//! handler or at once. [`Host::scan`] finds the logical units
//! (`scsi_scan_host`), each a [`ScsiDevice`], and binds the [`sd`] disk
//! driver to the disks among them, which lists them as `sda`, `sdb` and
//! so on in [`kestrel_blk::genhd`].
//!
//! Commands are issued with [`ScsiDevice::execute_cmd`]
//! (`scsi_execute_cmd`), which waits for the result with a timeout. A
//! command that times out is aborted through the driver
//! (`eh_abort_handler`), and if that fails the host is reset
//! (`eh_host_reset_handler`); if both fail, the command's tag stays in
//! use, so that a new command never shares a slot the hardware may still
//! be using.
//!
//! A host can be read-only ([`HostConfig::read_only`]): then only
//! commands that read pass ([`allowed_on_read_only`]) and every other
//! one fails with `EROFS` before the driver sees it, whatever asks for
//! it. The one exception is a write window opened on a unit with
//! [`ScsiDevice::allow_writes`]: WRITE commands whose every block lies in
//! one, and SYNCHRONIZE CACHE on that unit, pass too
//! ([`allowed_in_windows`]).

pub mod sd;
#[cfg(test)]
mod tests;

use core::sync::atomic::{AtomicU32, Ordering};
use rust_alloc::string::String;
use rust_alloc::sync::{Arc, Weak};
use rust_alloc::vec;
use rust_alloc::vec::Vec;

use crate::error::{Error, Result, code::*};
use crate::sync::{SpinLockGuard, WaitQueue};
use crate::time::Delta;
use kestrel_core::sync::SpinLock;

/// Operation codes (Linux's `include/scsi/scsi_proto.h`).
pub mod opcode {
    pub const TEST_UNIT_READY: u8 = 0x00;
    pub const REQUEST_SENSE: u8 = 0x03;
    pub const INQUIRY: u8 = 0x12;
    pub const MODE_SELECT: u8 = 0x15;
    pub const MODE_SENSE: u8 = 0x1a;
    pub const START_STOP: u8 = 0x1b;
    pub const READ_CAPACITY: u8 = 0x25;
    pub const READ_10: u8 = 0x28;
    pub const WRITE_10: u8 = 0x2a;
    pub const SYNCHRONIZE_CACHE: u8 = 0x35;
    pub const WRITE_BUFFER: u8 = 0x3b;
    pub const READ_BUFFER: u8 = 0x3c;
    pub const UNMAP: u8 = 0x42;
    pub const MODE_SELECT_10: u8 = 0x55;
    pub const MODE_SENSE_10: u8 = 0x5a;
    pub const READ_16: u8 = 0x88;
    pub const WRITE_16: u8 = 0x8a;
    pub const SYNCHRONIZE_CACHE_16: u8 = 0x91;
    pub const SERVICE_ACTION_IN_16: u8 = 0x9e;
    pub const REPORT_LUNS: u8 = 0xa0;
    pub const SECURITY_PROTOCOL_IN: u8 = 0xa2;
    pub const SECURITY_PROTOCOL_OUT: u8 = 0xb5;

    /// The service action of SERVICE ACTION IN(16) that reads the
    /// capacity.
    pub const SAI_READ_CAPACITY_16: u8 = 0x10;
}

/// Status bytes (SAM).
pub mod status {
    pub const GOOD: u8 = 0x00;
    pub const CHECK_CONDITION: u8 = 0x02;
    pub const CONDITION_MET: u8 = 0x04;
    pub const BUSY: u8 = 0x08;
    pub const RESERVATION_CONFLICT: u8 = 0x18;
    pub const TASK_SET_FULL: u8 = 0x28;
    pub const ACA_ACTIVE: u8 = 0x30;
    pub const TASK_ABORTED: u8 = 0x40;
}

/// Sense keys.
pub mod sense_key {
    pub const NO_SENSE: u8 = 0x00;
    pub const RECOVERED_ERROR: u8 = 0x01;
    pub const NOT_READY: u8 = 0x02;
    pub const MEDIUM_ERROR: u8 = 0x03;
    pub const HARDWARE_ERROR: u8 = 0x04;
    pub const ILLEGAL_REQUEST: u8 = 0x05;
    pub const UNIT_ATTENTION: u8 = 0x06;
    pub const DATA_PROTECT: u8 = 0x07;
    pub const ABORTED_COMMAND: u8 = 0x0b;
}

/// Peripheral device types (INQUIRY byte 0).
pub const TYPE_DISK: u8 = 0x00;
pub const TYPE_RBC: u8 = 0x0e;
pub const TYPE_WLUN: u8 = 0x1e;
pub const TYPE_NO_LUN: u8 = 0x7f;

/// How much sense data a command keeps (Linux's `SCSI_SENSE_BUFFERSIZE`).
pub const SCSI_SENSE_BUFFERSIZE: usize = 96;

/// The most commands a host may have outstanding here: tags are bits of
/// a `u64`.
pub const MAX_CAN_QUEUE: u32 = 64;

/// Which way a command's data goes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DataDirection {
    None,
    ToDevice,
    FromDevice,
}

/// What a command transfers, from the caller's side.
pub enum Data<'a> {
    None,
    /// Send these bytes.
    ToDevice(&'a [u8]),
    /// Fill this buffer, as far as the device sends.
    FromDevice(&'a mut [u8]),
}

/// Sense data, decoded (Linux's `struct scsi_sense_hdr`).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct SenseHeader {
    pub response_code: u8,
    pub sense_key: u8,
    pub asc: u8,
    pub ascq: u8,
}

impl SenseHeader {
    /// Linux's `scsi_normalize_sense`: decode fixed (0x70, 0x71) or
    /// descriptor (0x72, 0x73) sense data; `None` if it is neither.
    pub fn normalize(sense: &[u8]) -> Option<SenseHeader> {
        let response_code = sense.first()? & 0x7f;
        if response_code & 0x70 != 0x70 {
            return None;
        }
        let byte = |at: usize, len: usize| if at < len { sense[at] } else { 0 };
        if response_code >= 0x72 {
            let len = sense.len();
            Some(SenseHeader {
                response_code,
                sense_key: byte(1, len) & 0xf,
                asc: byte(2, len),
                ascq: byte(3, len),
            })
        } else {
            // The additional length in byte 7 bounds what is meaningful.
            let len = if sense.len() > 7 {
                sense.len().min(usize::from(sense[7]) + 8)
            } else {
                sense.len()
            };
            Some(SenseHeader {
                response_code,
                sense_key: byte(2, len) & 0xf,
                asc: byte(12, len),
                ascq: byte(13, len),
            })
        }
    }
}

/// How a command ended at the device: its status byte and, after CHECK
/// CONDITION, the sense data.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Outcome {
    pub status: u8,
    pub sense: Option<SenseHeader>,
}

impl Outcome {
    /// Whether the device said GOOD (or CONDITION MET).
    pub fn is_good(&self) -> bool {
        matches!(self.status, status::GOOD | status::CONDITION_MET)
    }

    /// Whether the device said CHECK CONDITION.
    pub fn is_check_condition(&self) -> bool {
        self.status == status::CHECK_CONDITION
    }

    /// The sense key, asc and ascq, if sense data came back.
    pub fn sense_is(&self, key: u8, asc: Option<u8>, ascq: Option<u8>) -> bool {
        self.sense.is_some_and(|sense| {
            sense.sense_key == key
                && asc.is_none_or(|asc| asc == sense.asc)
                && ascq.is_none_or(|ascq| ascq == sense.ascq)
        })
    }
}

/// Whether a read-only host passes `cdb` to its driver. These commands
/// read data or describe the unit; START STOP UNIT changes its power
/// state, not what it stores. Everything else (writes, MODE SELECT,
/// UNMAP, SYNCHRONIZE CACHE, buffer and security commands, and any
/// opcode not known here) is refused.
pub fn allowed_on_read_only(cdb: &[u8]) -> bool {
    use opcode::*;
    match cdb.first() {
        Some(
            &(TEST_UNIT_READY | REQUEST_SENSE | INQUIRY | MODE_SENSE | MODE_SENSE_10 | START_STOP
            | READ_CAPACITY | READ_10 | READ_16 | REPORT_LUNS),
        ) => true,
        Some(&SERVICE_ACTION_IN_16) => {
            cdb.get(1).map(|action| action & 0x1f) == Some(SAI_READ_CAPACITY_16)
        }
        _ => false,
    }
}

/// The blocks a WRITE(10) or WRITE(16) writes, `(first, count)`; `None`
/// for any other command, a short CDB or one that asks for write
/// protection information to be checked or sent (WRPROTECT).
fn write_range(cdb: &[u8]) -> Option<(u64, u64)> {
    match *cdb.first()? {
        opcode::WRITE_10 if cdb.len() >= 10 && cdb[1] & 0xe0 == 0 => Some((
            u64::from(u32::from_be_bytes(cdb[2..6].try_into().ok()?)),
            u64::from(u16::from_be_bytes(cdb[7..9].try_into().ok()?)),
        )),
        opcode::WRITE_16 if cdb.len() >= 16 && cdb[1] & 0xe0 == 0 => Some((
            u64::from_be_bytes(cdb[2..10].try_into().ok()?),
            u64::from(u32::from_be_bytes(cdb[10..14].try_into().ok()?)),
        )),
        _ => None,
    }
}

/// Whether a read-only host passes `cdb` to a unit with the write
/// windows `windows` (`first..end` in logical blocks): a WRITE of at least
/// one block that lies wholly in one window, or SYNCHRONIZE CACHE, which
/// stores nothing new, if the unit has a window at all.
pub fn allowed_in_windows(cdb: &[u8], windows: &[(u64, u64)]) -> bool {
    if cdb.first() == Some(&opcode::SYNCHRONIZE_CACHE) {
        return !windows.is_empty();
    }
    write_range(cdb).is_some_and(|(first, count)| in_windows(first, count, windows))
}

/// Whether the `count` blocks from `first` on are at least one and lie
/// wholly in one of `windows`.
fn in_windows(first: u64, count: u64, windows: &[(u64, u64)]) -> bool {
    first.checked_add(count).is_some_and(|end| {
        count > 0
            && windows
                .iter()
                .any(|&(start, stop)| first >= start && end <= stop)
    })
}

/// One command, as the host driver sees it (Linux's `struct scsi_cmnd`).
pub struct Command {
    host: Weak<Shared>,
    lun: u64,
    cdb: [u8; 16],
    cdb_len: usize,
    direction: DataDirection,
    tag: u32,
    data: SpinLock<Vec<u8>>,
    sense: SpinLock<Vec<u8>>,
    result: SpinLock<Option<Result<u8>>>,
}

impl Command {
    /// The logical unit, in Linux's numbering (`scsilun_to_int`).
    pub fn lun(&self) -> u64 {
        self.lun
    }

    /// The command descriptor block.
    pub fn cdb(&self) -> &[u8] {
        &self.cdb[..self.cdb_len]
    }

    pub fn data_direction(&self) -> DataDirection {
        self.direction
    }

    /// How many bytes go to or come from the device at most.
    pub fn transfer_len(&self) -> usize {
        self.data.lock().len()
    }

    /// Its tag, below the host's `can_queue`, unique among the host's
    /// outstanding commands (`scsi_cmd_to_rq(cmd)->tag`).
    pub fn tag(&self) -> u32 {
        self.tag
    }

    /// The data: what to send, or the buffer to fill, of
    /// [`transfer_len`](Command::transfer_len) bytes.
    pub fn data(&self) -> SpinLockGuard<'_, Vec<u8>> {
        self.data.lock()
    }

    /// Keep the sense data the device returned, up to
    /// [`SCSI_SENSE_BUFFERSIZE`] bytes.
    pub fn set_sense(&self, sense: &[u8]) {
        let len = sense.len().min(SCSI_SENSE_BUFFERSIZE);
        *self.sense.lock() = sense[..len].to_vec();
    }

    /// Linux's `scsi_done`: the command has finished, with the status
    /// byte the device returned, or with an error if the transport failed
    /// (Linux's host byte). Only the first call counts; after a timeout the
    /// midlayer has already made one.
    pub fn done(&self, result: Result<u8>) {
        {
            let mut slot = self.result.lock();
            if slot.is_some() {
                return;
            }
            *slot = Some(result);
        }
        if let Some(host) = self.host.upgrade() {
            host.waiters.wake_all();
        }
    }

    /// Whether [`done`](Command::done) was called.
    pub fn is_done(&self) -> bool {
        self.result.lock().is_some()
    }
}

/// A host adapter driver (Linux's `struct scsi_host_template`).
pub trait HostTemplate: Send + Sync {
    /// Start `cmd`, and call [`Command::done`] when it finishes, perhaps
    /// before returning. `EBUSY` means the host cannot take it now
    /// (`SCSI_MLQUEUE_HOST_BUSY`) and the midlayer tries again shortly;
    /// any other error fails the command.
    fn queuecommand(&self, cmd: Arc<Command>) -> Result;

    /// Abort `cmd`, which timed out. `Ok` promises that the hardware no
    /// longer uses its tag.
    fn eh_abort_handler(&self, _cmd: &Command) -> Result {
        Err(EOPNOTSUPP)
    }

    /// Reset the host after an abort failed. `Ok` promises that no
    /// command is outstanding in the hardware any more.
    fn eh_host_reset_handler(&self) -> Result {
        Err(EOPNOTSUPP)
    }

    /// Linux's `mq_poll`: finish what the hardware has finished, for a
    /// host without an interrupt ([`HostConfig::polled`]). Returns how
    /// many commands it finished.
    fn mq_poll(&self) -> usize {
        0
    }
}

/// What a host adapter can do (the limits of `struct Scsi_Host`).
#[derive(Clone, Debug)]
pub struct HostConfig {
    /// The driver's name, for messages (`proc_name`).
    pub name: &'static str,
    /// How many commands may be outstanding, at most [`MAX_CAN_QUEUE`].
    pub can_queue: u32,
    /// LUNs at or above this are not scanned.
    pub max_lun: u64,
    /// The largest transfer, in 512-byte sectors (`max_sectors`).
    pub max_sectors: u32,
    /// The longest CDB, 16 at most.
    pub max_cmd_len: usize,
    /// Use MODE SENSE(10), never MODE SENSE(6) (`use_10_for_ms`).
    pub use_10_for_ms: bool,
    /// Ask for the capacity with READ CAPACITY(10) first, whatever version the
    /// unit claims: many a USB stick stumbles over (16) (`try_rc_10_first`).
    pub try_rc_10_first: bool,
    /// Ask for all mode pages with 192 bytes, as Windows does
    /// (`use_192_bytes_for_3f`).
    pub use_192_bytes_for_3f: bool,
    /// Read a block before asking for mode pages: some say what they are only
    /// after the medium was used (`read_before_ms`).
    pub read_before_ms: bool,
    /// Access the last sectors one at a time: some card readers cannot read
    /// them otherwise (`last_sector_bug`).
    pub last_sector_bug: bool,
    /// Try again after a hardware error: bridges from USB to a disk report
    /// any trouble as one (`retry_hwerror`).
    pub retry_hwerror: bool,
    /// Refuse every command that changes what the units store.
    pub read_only: bool,
    /// The host has no interrupt: commands are waited for by calling
    /// [`HostTemplate::mq_poll`], as Linux's polled queues are.
    pub polled: bool,
}

impl Default for HostConfig {
    fn default() -> HostConfig {
        HostConfig {
            name: "scsi",
            can_queue: 1,
            max_lun: 8,
            max_sectors: 1024,
            max_cmd_len: 16,
            use_10_for_ms: false,
            try_rc_10_first: false,
            use_192_bytes_for_3f: false,
            read_before_ms: false,
            last_sector_bug: false,
            retry_hwerror: false,
            read_only: false,
            polled: false,
        }
    }
}

/// What a host's devices and commands share.
struct Shared {
    number: u32,
    config: HostConfig,
    /// The driver, until the host is removed.
    template: SpinLock<Option<Arc<dyn HostTemplate>>>,
    /// Tags in use, one bit each.
    tags: SpinLock<u64>,
    /// Woken when a command finishes, a tag is freed or the host goes.
    waiters: WaitQueue,
    /// On a read-only host, the blocks each unit still takes writes to:
    /// `(lun, first, end)`.
    windows: SpinLock<Vec<(u64, u64, u64)>>,
}

/// Host numbers are not reused, so that messages stay unambiguous.
static NEXT_HOST: AtomicU32 = AtomicU32::new(0);

/// Print a line as Linux's `sdev_printk` does, with its own prefix.
pub(crate) fn log(level: crate::print::Level, args: core::fmt::Arguments<'_>) {
    crate::print::print(level, "", args);
}

impl Shared {
    fn template(&self) -> Result<Arc<dyn HostTemplate>> {
        self.template.lock().clone().ok_or(ENODEV)
    }

    fn is_gone(&self) -> bool {
        self.template.lock().is_none()
    }

    /// The write windows of `lun`.
    fn windows_of(&self, lun: u64) -> Vec<(u64, u64)> {
        self.windows
            .lock()
            .iter()
            .filter(|window| window.0 == lun)
            .map(|window| (window.1, window.2))
            .collect()
    }

    fn try_get_tag(&self) -> Option<u32> {
        let mut tags = self.tags.lock();
        let free = (0..self.config.can_queue).find(|tag| *tags & (1 << tag) == 0)?;
        *tags |= 1 << free;
        Some(free)
    }

    fn put_tag(&self, tag: u32) {
        *self.tags.lock() &= !(1u64 << tag);
        self.waiters.wake_all();
    }

    /// Issue one command and wait for it: Linux's `scsi_execute_cmd`
    /// without retries.
    fn execute(
        self: &Arc<Self>,
        lun: u64,
        cdb: &[u8],
        data: Data<'_>,
        timeout: Delta,
    ) -> Result<Outcome> {
        if cdb.is_empty() || cdb.len() > self.config.max_cmd_len.min(16) {
            return Err(EINVAL);
        }
        if self.config.read_only
            && !allowed_on_read_only(cdb)
            && !allowed_in_windows(cdb, &self.windows_of(lun))
        {
            log(
                crate::print::Level::Warning,
                format_args!(
                    "scsi {}:0:0:{lun}: opcode 0x{:02x} refused: the host is read-only",
                    self.number, cdb[0]
                ),
            );
            return Err(EROFS);
        }
        let (direction, buffer) = match &data {
            Data::None => (DataDirection::None, Vec::new()),
            Data::ToDevice(bytes) => (DataDirection::ToDevice, bytes.to_vec()),
            Data::FromDevice(buffer) => (DataDirection::FromDevice, vec![0; buffer.len()]),
        };
        let tag = self
            .waiters
            .wait_until_timeout(timeout, || {
                if self.is_gone() {
                    Some(Err(ENODEV))
                } else {
                    self.try_get_tag().map(Ok)
                }
            })
            .ok_or(ETIMEDOUT)??;
        let mut cdb_bytes = [0; 16];
        cdb_bytes[..cdb.len()].copy_from_slice(cdb);
        let cmd = Arc::new(Command {
            host: Arc::downgrade(self),
            lun,
            cdb: cdb_bytes,
            cdb_len: cdb.len(),
            direction,
            tag,
            data: SpinLock::new(buffer),
            sense: SpinLock::new(Vec::new()),
            result: SpinLock::new(None),
        });
        let template = match self.queue(&cmd, timeout) {
            Ok(template) => template,
            Err(error) => {
                self.put_tag(tag);
                return Err(error);
            }
        };
        let finished_or_gone = || {
            if let Some(result) = *cmd.result.lock() {
                Some(result)
            } else if self.is_gone() {
                Some(Err(ENODEV))
            } else {
                None
            }
        };
        let finished = if self.config.polled {
            poll_until(timeout, || {
                template.mq_poll();
                finished_or_gone()
            })
        } else {
            self.waiters.wait_until_timeout(timeout, finished_or_gone)
        };
        let Some(result) = finished else {
            self.time_out(&cmd, template);
            return Err(ETIMEDOUT);
        };
        if result == Err(ENODEV) && !cmd.is_done() {
            // The host went away under the command; its hardware is gone
            // with the driver, and so is the tag.
            return Err(ENODEV);
        }
        self.put_tag(tag);
        let status = result?;
        if let Data::FromDevice(out) = data {
            let got = cmd.data.lock();
            out.copy_from_slice(&got[..out.len()]);
        }
        let sense = if status == status::CHECK_CONDITION {
            SenseHeader::normalize(&cmd.sense.lock())
        } else {
            None
        };
        Ok(Outcome { status, sense })
    }

    /// Hand `cmd` to the driver, retrying while it says it is busy.
    fn queue(&self, cmd: &Arc<Command>, timeout: Delta) -> Result<Arc<dyn HostTemplate>> {
        let tries = timeout.as_nanos().max(0) / 1_000_000 + 1;
        for _ in 0..tries {
            let template = self.template()?;
            match template.queuecommand(cmd.clone()) {
                Ok(()) => return Ok(template),
                Err(error) if error == EBUSY => crate::time::delay::msleep(1),
                Err(error) => return Err(error),
            }
        }
        Err(ETIMEDOUT)
    }

    /// Linux's error handler, for one command: abort it, else reset the
    /// host, and free its tag only if one of them worked.
    fn time_out(&self, cmd: &Command, template: Arc<dyn HostTemplate>) {
        log(
            crate::print::Level::Err,
            format_args!(
                "scsi {}:0:0:{}: opcode 0x{:02x} (tag {}) timed out, aborting",
                self.number, cmd.lun, cmd.cdb[0], cmd.tag
            ),
        );
        let recovered = match template.eh_abort_handler(cmd) {
            Ok(()) => true,
            Err(_) => {
                let reset = template.eh_host_reset_handler();
                log(
                    crate::print::Level::Err,
                    format_args!(
                        "scsi {}:0:0:{}: abort failed; host reset {}",
                        self.number,
                        cmd.lun,
                        if reset.is_ok() { "done" } else { "failed" }
                    ),
                );
                reset.is_ok()
            }
        };
        // A late completion from the driver is ignored from here on.
        cmd.done(Err(ETIMEDOUT));
        if recovered {
            self.put_tag(cmd.tag);
        } else {
            log(
                crate::print::Level::Err,
                format_args!(
                    "scsi {}:0:0:{}: tag {} stays busy",
                    self.number, cmd.lun, cmd.tag
                ),
            );
        }
    }
}

/// Call `condition` until it gives something or `timeout` has passed:
/// every 10 microseconds for the first millisecond, then every
/// millisecond, sleeping.
fn poll_until<R>(timeout: Delta, mut condition: impl FnMut() -> Option<R>) -> Option<R> {
    use crate::time::delay::{fsleep, udelay};
    const SPINS: i64 = 100;
    let millis = (timeout.as_nanos().max(0) / 1_000_000).max(1);
    for _ in 0..SPINS {
        if let Some(result) = condition() {
            return Some(result);
        }
        udelay(Delta::from_micros(10));
    }
    for _ in 0..millis {
        if let Some(result) = condition() {
            return Some(result);
        }
        fsleep(Delta::from_millis(1));
    }
    condition()
}

/// What INQUIRY said about a logical unit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Inquiry {
    pub qualifier: u8,
    pub device_type: u8,
    pub removable: bool,
    /// The version byte (`scsi_level - 1` in Linux's terms).
    pub version: u8,
    pub vendor: String,
    pub model: String,
    pub revision: String,
}

impl Inquiry {
    /// Decode standard INQUIRY data; `None` if it is too short.
    pub fn parse(data: &[u8]) -> Option<Inquiry> {
        if data.len() < 36 {
            return None;
        }
        let text = |bytes: &[u8]| {
            bytes
                .iter()
                .map(|&b| {
                    if (0x20..0x7f).contains(&b) {
                        b as char
                    } else {
                        ' '
                    }
                })
                .collect::<String>()
        };
        Some(Inquiry {
            qualifier: data[0] >> 5,
            device_type: data[0] & 0x1f,
            removable: data[1] & 0x80 != 0,
            version: data[2],
            vendor: text(&data[8..16]),
            model: text(&data[16..32]),
            revision: text(&data[32..36]),
        })
    }
}

/// Linux's `scsi_device_type`: the name of a peripheral device type,
/// padded as `scsi_add_lun` prints it.
pub fn device_type_name(device_type: u8) -> &'static str {
    match device_type {
        0x00 => "Direct-Access    ",
        0x01 => "Sequential-Access",
        0x05 => "CD-ROM           ",
        0x07 => "Optical Device   ",
        0x0c => "RAID             ",
        0x0d => "Enclosure        ",
        0x0e => "Direct-Access-RBC",
        0x14 => "Host Managed Zoned Block Device",
        TYPE_WLUN => "Well-known LUN   ",
        TYPE_NO_LUN => "No Device        ",
        _ => "Unknown          ",
    }
}

/// Linux's `scsilun_to_int`: the eight bytes of a REPORT LUNS entry as
/// one number, the first level in the low bits.
pub fn scsilun_to_int(lun: &[u8; 8]) -> u64 {
    (0..8).step_by(2).fold(0, |value, i| {
        value | (u64::from(lun[i]) << ((i + 1) * 8)) | (u64::from(lun[i + 1]) << (i * 8))
    })
}

/// The timeout of the commands the midlayer and `sd` issue (`SD_TIMEOUT`).
pub const SD_TIMEOUT: Delta = Delta::from_secs(30);

/// A logical unit (Linux's `struct scsi_device`).
pub struct ScsiDevice {
    host: Arc<Shared>,
    lun: u64,
    inquiry: Inquiry,
}

impl ScsiDevice {
    /// `host:channel:id:lun`, as Linux prints it.
    pub fn name(&self) -> String {
        rust_alloc::format!("{}:0:0:{}", self.host.number, self.lun)
    }

    pub fn lun(&self) -> u64 {
        self.lun
    }

    pub fn inquiry(&self) -> &Inquiry {
        &self.inquiry
    }

    /// The host's limits.
    pub fn host_config(&self) -> &HostConfig {
        &self.host.config
    }

    /// Let writes to the `count` logical blocks from `first` on through,
    /// though the host is read-only: the one way a read-only unit is
    /// written, meant for one partition that may be lost (a phone's user
    /// data) on a unit whose other blocks must not be. `EINVAL` for an
    /// empty range or one past the end of the unit's `capacity`, which
    /// the caller has read.
    pub fn allow_writes(&self, first: u64, count: u64, capacity: u64) -> Result {
        let end = first.checked_add(count).ok_or(EINVAL)?;
        if count == 0 || end > capacity {
            return Err(EINVAL);
        }
        let mut windows = self.host.windows.lock();
        if !windows.contains(&(self.lun, first, end)) {
            windows.push((self.lun, first, end));
        }
        Ok(())
    }

    /// Whether the host passes a write of the `count` logical blocks from
    /// `first` on.
    pub fn writable(&self, first: u64, count: u64) -> bool {
        !self.host.config.read_only || in_windows(first, count, &self.host.windows_of(self.lun))
    }

    /// Issue `cdb` once and wait at most `timeout` for it.
    pub fn execute(&self, cdb: &[u8], data: Data<'_>, timeout: Delta) -> Result<Outcome> {
        self.host.execute(self.lun, cdb, data, timeout)
    }

    /// Linux's `scsi_execute_cmd` with the midlayer's usual retries: up to
    /// `retries` more tries while the unit is busy, reports a unit
    /// attention other than a missing medium, is becoming ready or
    /// aborted the command.
    pub fn execute_cmd(
        &self,
        cdb: &[u8],
        mut data: Data<'_>,
        timeout: Delta,
        retries: u32,
    ) -> Result<Outcome> {
        let mut tries = 0;
        loop {
            let reborrowed = match &mut data {
                Data::None => Data::None,
                Data::ToDevice(bytes) => Data::ToDevice(bytes),
                Data::FromDevice(buffer) => Data::FromDevice(buffer),
            };
            let outcome = self.execute(cdb, reborrowed, timeout)?;
            let again = match outcome.status {
                status::BUSY | status::TASK_SET_FULL => true,
                status::CHECK_CONDITION => {
                    (outcome.sense_is(sense_key::UNIT_ATTENTION, None, None)
                        && !outcome.sense_is(sense_key::UNIT_ATTENTION, Some(0x3a), None))
                        || outcome.sense_is(sense_key::NOT_READY, Some(0x04), Some(0x01))
                        || outcome.sense_is(sense_key::ABORTED_COMMAND, None, None)
                        || (self.host_config().retry_hwerror
                            && outcome.sense_is(sense_key::HARDWARE_ERROR, None, None))
                }
                _ => false,
            };
            if !again || tries >= retries {
                return Ok(outcome);
            }
            tries += 1;
            if outcome.status != status::CHECK_CONDITION {
                crate::time::delay::msleep(10);
            }
        }
    }
}

/// A logical unit and the disk driver bound to it.
struct Attached {
    device: Arc<ScsiDevice>,
    disk: Option<sd::ScsiDisk>,
}

/// A host adapter (Linux's `struct Scsi_Host`), owned by its driver.
/// Dropping it takes its disks away and fails what is still waiting with
/// `ENODEV`.
pub struct Host {
    shared: Arc<Shared>,
    devices: SpinLock<Vec<Attached>>,
}

impl Host {
    /// `scsi_host_alloc` and `scsi_add_host`: a host driven by
    /// `template`.
    pub fn new(template: Arc<dyn HostTemplate>, config: HostConfig) -> Result<Host> {
        if config.can_queue == 0 || config.can_queue > MAX_CAN_QUEUE || config.max_cmd_len < 6 {
            return Err(EINVAL);
        }
        let number = NEXT_HOST.fetch_add(1, Ordering::Relaxed);
        log(
            crate::print::Level::Info,
            format_args!(
                "scsi host{number}: {}{}",
                config.name,
                if config.read_only { " (read-only)" } else { "" }
            ),
        );
        Ok(Host {
            shared: Arc::new(Shared {
                number,
                config,
                template: SpinLock::new(Some(template)),
                tags: SpinLock::new(0),
                waiters: WaitQueue::new(),
                windows: SpinLock::new(Vec::new()),
            }),
            devices: SpinLock::new(Vec::new()),
        })
    }

    /// Its number, as in `host0`.
    pub fn number(&self) -> u32 {
        self.shared.number
    }

    /// The logical units found so far.
    pub fn devices(&self) -> Vec<Arc<ScsiDevice>> {
        self.devices
            .lock()
            .iter()
            .map(|attached| attached.device.clone())
            .collect()
    }

    /// The disk names `sd` gave this host's units, in LUN order of
    /// discovery.
    pub fn disk_names(&self) -> Vec<String> {
        self.devices
            .lock()
            .iter()
            .filter_map(|attached| attached.disk.as_ref().map(|disk| disk.name().into()))
            .collect()
    }

    /// `scsi_scan_host`: find the logical units of target 0 by REPORT
    /// LUNS on LUN 0, or one by one up to `max_lun` if the target does not
    /// answer it, and attach each.
    pub fn scan(&self) -> Result {
        let mut buffer = vec![0u8; 8 + 8 * 64];
        let cdb = report_luns_cdb(buffer.len() as u32);
        let probe = ScsiDevice {
            host: self.shared.clone(),
            lun: 0,
            inquiry: Inquiry::parse(&[0; 36]).ok_or(EINVAL)?,
        };
        let luns: Vec<u64> =
            match probe.execute_cmd(&cdb, Data::FromDevice(&mut buffer), SD_TIMEOUT, 3) {
                Ok(outcome) if outcome.is_good() => {
                    let len =
                        u32::from_be_bytes([buffer[0], buffer[1], buffer[2], buffer[3]]) as usize;
                    let (entries, _) = buffer[8..].as_chunks::<8>();
                    entries.iter().take(len / 8).map(scsilun_to_int).collect()
                }
                _ => (0..self.shared.config.max_lun.min(8)).collect(),
            };
        let mut luns: Vec<u64> = luns
            .into_iter()
            .filter(|&lun| lun < self.shared.config.max_lun)
            .collect();
        if !luns.contains(&0) {
            luns.insert(0, 0);
        }
        for lun in luns {
            if self
                .devices
                .lock()
                .iter()
                .any(|attached| attached.device.lun == lun)
            {
                continue;
            }
            // A LUN that does not answer is skipped, as Linux does.
            let _ = self.add_device(lun);
        }
        Ok(())
    }

    /// `__scsi_add_device`: probe `lun` (a well-known LUN, for instance)
    /// with INQUIRY and attach it.
    pub fn add_device(&self, lun: u64) -> Result<Arc<ScsiDevice>> {
        let mut data = [0u8; 36];
        let mut probe = ScsiDevice {
            host: self.shared.clone(),
            lun,
            inquiry: Inquiry::parse(&[0; 36]).ok_or(EINVAL)?,
        };
        let cdb = [opcode::INQUIRY, 0, 0, 0, data.len() as u8, 0];
        let outcome = probe.execute_cmd(&cdb, Data::FromDevice(&mut data), SD_TIMEOUT, 3)?;
        if !outcome.is_good() {
            return Err(EIO);
        }
        let inquiry = Inquiry::parse(&data).ok_or(EIO)?;
        // Qualifier 3: no unit here; 1: not connected now.
        if inquiry.qualifier != 0 {
            return Err(ENODEV);
        }
        log(
            crate::print::Level::Notice,
            format_args!(
                "scsi {}: {} {} {} {} PQ: {} ANSI: {}",
                probe.name(),
                device_type_name(inquiry.device_type),
                inquiry.vendor,
                inquiry.model,
                inquiry.revision,
                inquiry.qualifier,
                inquiry.version
            ),
        );
        probe.inquiry = inquiry;
        let device = Arc::new(probe);
        let disk = if matches!(device.inquiry.device_type, TYPE_DISK | TYPE_RBC) {
            match sd::ScsiDisk::probe(device.clone()) {
                Ok(disk) => Some(disk),
                Err(error) => {
                    log(
                        crate::print::Level::Err,
                        format_args!("sd {}: not attached: {error:?}", device.name()),
                    );
                    None
                }
            }
        } else {
            None
        };
        self.devices.lock().push(Attached {
            device: device.clone(),
            disk,
        });
        Ok(device)
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        // The disks first, while the driver can still finish commands. Not
        // under the locks: a disk writes its cache back, which waits.
        let devices = core::mem::take(&mut *self.devices.lock());
        drop(devices);
        let template = self.shared.template.lock().take();
        drop(template);
        self.shared.waiters.wake_all();
    }
}

/// A REPORT LUNS command asking for `len` bytes of every LUN.
fn report_luns_cdb(len: u32) -> [u8; 12] {
    let mut cdb = [0u8; 12];
    cdb[0] = opcode::REPORT_LUNS;
    cdb[6..10].copy_from_slice(&len.to_be_bytes());
    cdb
}

/// An error of the block layer as an error here.
pub(crate) fn from_errno(errno: kestrel_vfs::Errno) -> Error {
    Error::from_errno(-i32::from(errno.0))
}

/// An error here as one of the block layer.
pub(crate) fn to_errno(error: Error) -> kestrel_vfs::Errno {
    kestrel_vfs::Errno((-error.to_errno()) as u16)
}
