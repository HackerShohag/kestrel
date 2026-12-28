// SPDX-License-Identifier: GPL-2.0-only

// (c) 1999-2002 Matthew Dharm (mdharm-usb@one-eyed-alien.net)
// (c) 2000 David L. Brown, Jr. (usb-storage@davidb.org)
// (c) 2000 Stephen J. Gowdy (SGowdy@lbl.gov)
// (c) 2002 Alan Stern <stern@rowland.org>
// (c) 1999 Michael Gee (michael@linuxspecific.com)

// Translated in part from Linux 7.3.5's drivers/usb/storage/transport.c,
// usb.c and scsiglue.c (GPL-2.0-or-later).

//! USB sticks and disks: SCSI commands over the bulk-only transport, for the
//! disk driver of `kernel::scsi`.
//!
//! A command goes to the device as a block of 31 bytes, then its data
//! follows on the same or the other bulk endpoint, and at the end the device
//! sends 13 bytes that say how it went. One command at a time.
//!
//! Not translated: the older transports of floppy drives and the like, the
//! list of devices with quirks, and UAS.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use kernel::device::Core;
use kernel::prelude::*;
use kernel::scsi::{Command, DataDirection, Host, HostConfig, HostTemplate, opcode, status};
use kernel::sync::{Mutex, SpinLock};
use kernel::time::{Delta, delay};
use kernel::usb::ch9::{Speed, USB_ENDPOINT_XFER_BULK, USB_RECIP_INTERFACE, USB_TYPE_CLASS};
use kernel::usb::device::UsbDevice;
use kernel::usb::hcd::Buffer;
use kernel::usb::{self, Interface};
use kernel::workqueue::Queue;

#[cfg(test)]
mod tests;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[&THIS_MODULE];

/// `US_BULK_CB_SIGN` and `US_BULK_CS_SIGN`.
const COMMAND_SIGN: u32 = 0x4342_5355;
const STATUS_SIGN: u32 = 0x5342_5355;
const COMMAND_LEN: usize = 31;
const STATUS_LEN: usize = 13;
/// `US_BULK_FLAG_IN`.
const FLAG_IN: u8 = 1 << 7;
/// `US_BULK_RESET_REQUEST` and `US_BULK_GET_MAX_LUN`.
const RESET: u8 = 0xff;
const GET_MAX_LUN: u8 = 0xfe;
const MAX_LUN: u8 = 15;

/// How long the device may take for a part of a command. Linux waits
/// without end and has the SCSI layer give up, after 30 s for a disk.
const TIMEOUT: Delta = Delta::from_secs(30);
/// `US_SENSE_SIZE`: some hang when asked for more.
const SENSE_LEN: usize = 18;
/// How often a command is tried when the device loses its way. In Linux
/// the disk driver tries again.
const TRIES: u32 = 3;
/// Linux's `max_sectors` for most devices, and what a SuperSpeed one gets
/// here: half of what it does in Linux, as the memory has to be in one piece.
const SECTORS: u32 = 240;
const SUPER_SECTORS: u32 = 2048;

/// Linux's `delay_use`, in milliseconds: how long a device has before it is
/// looked at.
static DELAY_USE: AtomicU32 = AtomicU32::new(1000);

/// Set `delay_use`, for the devices that come from now on.
pub fn set_delay_use(millis: u32) {
    DELAY_USE.store(millis, Ordering::Relaxed);
}

/// Looking for disks takes seconds, and the hubs must not wait for it.
static SCAN: Queue = Queue::new("usb-stor-scan");

/// What a command came to (`USB_STOR_TRANSPORT_*`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Verdict {
    Good,
    /// The device knows why.
    Failed,
}

/// What a command uses.
struct Pipes {
    /// For the blocks around the data, and for the data.
    small: Buffer,
    large: Buffer,
    tag: u32,
    /// How the device signs its answers: some do it wrong.
    signature: Option<u32>,
    /// It says that something is missing when nothing is
    /// (`US_FL_IGNORE_RESIDUE`).
    miscounts: bool,
}

/// A device (`struct us_data`).
struct Storage {
    device: Arc<UsbDevice>,
    interface: u16,
    bulk_in: u8,
    bulk_out: u8,
    max_lun: u8,
    /// Held for a command.
    pipes: Mutex<Pipes>,
    /// The driver no longer has the interface.
    stopped: AtomicBool,
}

/// The block that starts a command (`struct bulk_cb_wrap`).
fn command_block(tag: u32, length: u32, dir_in: bool, lun: u8, cdb: &[u8]) -> [u8; COMMAND_LEN] {
    let mut block = [0; COMMAND_LEN];
    block[..4].copy_from_slice(&COMMAND_SIGN.to_le_bytes());
    block[4..8].copy_from_slice(&tag.to_le_bytes());
    block[8..12].copy_from_slice(&length.to_le_bytes());
    block[12] = if dir_in { FLAG_IN } else { 0 };
    block[13] = lun;
    block[14] = cdb.len() as u8;
    block[15..15 + cdb.len()].copy_from_slice(cdb);
    block
}

/// Whether less than asked for is an answer too. For what is on the disk, and
/// for how large it is, it is not.
fn may_be_short(operation: u8) -> bool {
    !matches!(
        operation,
        opcode::READ_10
            | opcode::READ_16
            | opcode::WRITE_10
            | opcode::WRITE_16
            | opcode::READ_CAPACITY
    )
}

/// What the device says at the end (`struct bulk_cs_wrap`).
struct Status {
    signature: u32,
    tag: u32,
    residue: u32,
    status: u8,
}

impl Status {
    fn read(bytes: &[u8]) -> Option<Status> {
        let bytes: &[u8; STATUS_LEN] = bytes.try_into().ok()?;
        let word = |at: usize| u32::from_le_bytes([0, 1, 2, 3].map(|byte| bytes[at + byte]));
        Some(Status {
            signature: word(0),
            tag: word(4),
            residue: word(8),
            status: bytes[12],
        })
    }
}

impl Storage {
    /// Transfer `len` bytes. `Ok(None)`: the device refused, and its
    /// endpoint goes on (`usb_stor_bulk_transfer_buf`).
    fn bulk(&self, endpoint: u8, buffer: &Buffer, len: usize) -> Result<Option<usize>> {
        match self.device.transfer(endpoint, buffer, len as u32, TIMEOUT) {
            Ok(got) => Ok(Some(got as usize)),
            Err(EPIPE) => self.device.clear_halt(endpoint).map(|()| None),
            Err(error) => Err(error),
        }
    }

    /// Read how the command went.
    fn read_status(&self, pipes: &Pipes) -> Result<Status> {
        // Some send an empty packet after the data, and one that refuses
        // has to be asked again.
        for _ in 0..2 {
            match self.bulk(self.bulk_in, &pipes.small, STATUS_LEN)? {
                Some(0) | None => {}
                Some(got) => {
                    let mut bytes = [0; STATUS_LEN];
                    pipes.small.read_slice(0, &mut bytes)?;
                    return Status::read(&bytes[..got.min(STATUS_LEN)]).ok_or(EIO);
                }
            }
        }
        Err(EIO)
    }

    /// One command with its data, `dir_in` for data from the device
    /// (`usb_stor_Bulk_transport`). An error: the device has lost its way.
    fn transport(
        &self,
        pipes: &mut Pipes,
        lun: u8,
        cdb: &[u8],
        dir_in: bool,
        data: &mut [u8],
    ) -> Result<Verdict> {
        let length = data.len();
        if length > pipes.large.size() || cdb.len() > 16 {
            return Err(EINVAL);
        }
        pipes.tag = pipes.tag.wrapping_add(1);
        let block = command_block(pipes.tag, length as u32, dir_in, lun, cdb);
        pipes.small.write_slice(0, &block)?;
        if self.bulk(self.bulk_out, &pipes.small, COMMAND_LEN)? != Some(COMMAND_LEN) {
            return Err(EIO);
        }
        let mut moved = 0;
        let mut early = None;
        if length > 0 {
            let endpoint = if dir_in { self.bulk_in } else { self.bulk_out };
            if !dir_in {
                pipes.large.write_slice(0, data)?;
            }
            moved = self.bulk(endpoint, &pipes.large, length)?.unwrap_or(0);
            if dir_in {
                pipes.large.read_slice(0, &mut data[..moved])?;
                if moved == STATUS_LEN && length != STATUS_LEN {
                    // Some leave out the data, and send this at once.
                    early = Status::read(&data[..moved])
                        .filter(|status| status.signature == STATUS_SIGN);
                }
                if early.is_some() {
                    data[..moved].fill(0);
                    moved = 0;
                }
            }
        }
        let status = match early {
            Some(status) => status,
            None => self.read_status(pipes)?,
        };
        if status.tag != pipes.tag {
            return Err(EIO);
        }
        if *pipes.signature.get_or_insert(status.signature) != status.signature {
            return Err(EIO);
        }
        match status.status {
            0 => {}
            1 => return Ok(Verdict::Failed),
            // `US_BULK_STAT_PHASE`.
            _ => return Err(EIO),
        }
        let mut missing = length - moved;
        let residue = (status.residue as usize).min(length);
        if residue > 0 && !pipes.miscounts {
            // Nobody sends all of these and means that it was less.
            let whole = matches!(
                (cdb[0], length),
                (opcode::INQUIRY, 36) | (opcode::READ_CAPACITY, 8)
            );
            if missing == 0 && whole {
                pipes.miscounts = true;
            } else {
                missing = missing.max(residue);
            }
        }
        if missing > 0 && !may_be_short(cdb[0]) {
            // The disk driver does not learn how much it was, and would take
            // the rest for data.
            return Err(EIO);
        }
        Ok(Verdict::Good)
    }

    /// Bring the device back to where it waits for a command
    /// (`usb_stor_Bulk_reset`).
    fn reset(&self) -> Result {
        let kind = USB_TYPE_CLASS | USB_RECIP_INTERFACE;
        self.device
            .control_out(kind, RESET, 0, self.interface, &[])?;
        // Linux waits up to 6 s for it, but goes on when it is unplugged.
        for _ in 0..60 {
            if self.device.is_gone() {
                return Err(ENODEV);
            }
            delay::msleep(100);
        }
        self.device.clear_halt(self.bulk_in)?;
        self.device.clear_halt(self.bulk_out)
    }

    /// A command, and what the device says about it if it fails
    /// (`usb_stor_invoke_transport`): the status, and the sense data.
    fn invoke(
        &self,
        pipes: &mut Pipes,
        lun: u8,
        cdb: &[u8],
        dir_in: bool,
        data: &mut [u8],
    ) -> Result<(u8, Vec<u8>)> {
        if self.transport(pipes, lun, cdb, dir_in, data)? == Verdict::Good {
            return Ok((status::GOOD, Vec::new()));
        }
        let mut sense = alloc::vec![0; SENSE_LEN];
        let ask = [opcode::REQUEST_SENSE, 0, 0, 0, SENSE_LEN as u8, 0];
        if self.transport(pipes, lun, &ask, true, &mut sense)? != Verdict::Good {
            return Err(EIO);
        }
        // It failed, and says that nothing is wrong.
        if sense[2] & 0x0f == 0 && sense[12] == 0 && sense[13] == 0 {
            return Err(EIO);
        }
        Ok((status::CHECK_CONDITION, sense))
    }

    /// Do `cmd` (`usb_stor_control_thread`).
    fn run(&self, cmd: &Command) -> Result<u8> {
        let lun = u8::try_from(cmd.lun()).map_err(|_| ENODEV)?;
        let mut pipes = self.pipes.lock();
        // Not under its lock: this waits.
        let mut data = core::mem::take(&mut *cmd.data());
        let result = self.try_run(&mut pipes, lun, cmd, &mut data);
        *cmd.data() = data;
        let (status, sense) = result?;
        cmd.set_sense(&sense);
        Ok(status)
    }

    fn try_run(
        &self,
        pipes: &mut Pipes,
        lun: u8,
        cmd: &Command,
        data: &mut [u8],
    ) -> Result<(u8, Vec<u8>)> {
        if cmd.cdb()[0] == opcode::REPORT_LUNS {
            // Many hang on it, and they have said how many they have.
            return Ok((self.report_luns(data), Vec::new()));
        }
        let dir_in = cmd.data_direction() == DataDirection::FromDevice;
        let mut tries = 0;
        loop {
            if self.stopped.load(Ordering::Acquire) || self.device.is_gone() {
                return Err(ENODEV);
            }
            let error = match self.invoke(pipes, lun, cmd.cdb(), dir_in, data) {
                Ok(answer) => return Ok(answer),
                Err(error) => error,
            };
            if self.device.is_gone() {
                return Err(ENODEV);
            }
            pr_warn!("usb-storage: {:?}, resetting the device\n", error);
            self.reset()?;
            tries += 1;
            if tries == TRIES {
                return Err(EIO);
            }
        }
    }

    /// The answer to REPORT LUNS.
    fn report_luns(&self, data: &mut [u8]) -> u8 {
        let mut answer = alloc::vec![0; 8];
        answer[3] = (self.max_lun + 1) * 8;
        for lun in 0..=self.max_lun {
            answer.extend([0, lun, 0, 0, 0, 0, 0, 0]);
        }
        let len = answer.len().min(data.len());
        data[..len].copy_from_slice(&answer[..len]);
        status::GOOD
    }
}

/// What the SCSI layer calls.
struct Template(Arc<Storage>);

impl HostTemplate for Template {
    fn queuecommand(&self, cmd: Arc<Command>) -> Result {
        cmd.done(self.0.run(&cmd));
        Ok(())
    }
}

/// The driver.
pub struct UsbStorage;

/// What it keeps for a bound interface.
pub struct Bound {
    storage: Arc<Storage>,
    /// Gone when the driver no longer has the interface.
    host: Arc<SpinLock<Option<Arc<Host>>>>,
}

kernel::usb_device_table!(
    USB_TABLE,
    <UsbStorage as usb::Driver>::IdInfo,
    // `USB_CLASS_MASS_STORAGE`, `USB_SC_SCSI`, `USB_PR_BULK`.
    [(usb::DeviceId::from_interface_info(8, 6, 0x50), ())]
);

/// The address of the first bulk endpoint of each direction, in and out
/// (`get_pipes`).
fn endpoints(interface: &Interface<Core<'_>>) -> Result<(u8, u8)> {
    let find = |dir_in: bool| {
        interface.settings()[0]
            .endpoints
            .iter()
            .map(|endpoint| endpoint.desc)
            .find(|desc| desc.xfer_type() == USB_ENDPOINT_XFER_BULK && desc.dir_in() == dir_in)
            .map(|desc| desc.bEndpointAddress)
            .ok_or(ENODEV)
    };
    Ok((find(true)?, find(false)?))
}

/// The highest unit a device has (`usb_stor_Bulk_max_lun`). One that has only
/// one may refuse to say.
fn max_lun(device: &UsbDevice, interface: u16) -> u8 {
    let kind = USB_TYPE_CLASS | USB_RECIP_INTERFACE;
    match device
        .control_in(kind, GET_MAX_LUN, 0, interface, 1)
        .as_deref()
    {
        Ok(&[lun]) if lun <= MAX_LUN => lun,
        _ => 0,
    }
}

impl usb::Driver for UsbStorage {
    type IdInfo = ();
    type Data<'bound> = Bound;
    const ID_TABLE: usb::IdTable<()> = &USB_TABLE;

    /// `storage_probe`.
    fn probe<'bound>(
        interface: &'bound Interface<Core<'_>>,
        _id: &usb::DeviceId,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<Bound, Error> + 'bound {
        kernel::init::pin_init_from_fn(move || {
            let (bulk_in, bulk_out) = endpoints(interface)?;
            let device = interface.usb_device().clone();
            let number = interface.settings()[0].desc.bInterfaceNumber.into();
            let sectors = if device.speed() == Speed::Super {
                SUPER_SECTORS
            } else {
                SECTORS
            };
            let max_lun = max_lun(&device, number);
            let pipes = Pipes {
                small: device.hcd.buffer(COMMAND_LEN)?,
                large: device.hcd.buffer(sectors as usize * 512)?,
                tag: 0,
                signature: None,
                miscounts: false,
            };
            let storage = Arc::new(Storage {
                device,
                interface: number,
                bulk_in,
                bulk_out,
                max_lun,
                pipes: Mutex::__new(pipes),
                stopped: AtomicBool::new(false),
            });
            let config = HostConfig {
                name: "usb-storage",
                can_queue: 1,
                max_lun: u64::from(max_lun) + 1,
                max_sectors: sectors,
                // What `sdev_configure` asks for every disk.
                try_rc_10_first: true,
                use_192_bytes_for_3f: true,
                read_before_ms: true,
                last_sector_bug: true,
                retry_hwerror: true,
                ..HostConfig::default()
            };
            let host = Arc::new(Host::new(Arc::new(Template(storage.clone())), config)?);
            let slot = Arc::new(SpinLock::__new(Some(host)));
            let scanned = slot.clone();
            SCAN.try_spawn(GFP_KERNEL, move || {
                // Some are not ready at once.
                delay::msleep(DELAY_USE.load(Ordering::Relaxed));
                // The disks go with the last user of the host: this one, if
                // the device is unplugged meanwhile.
                let host = scanned.lock().clone();
                if let Some(host) = host
                    && let Err(error) = host.scan()
                {
                    pr_err!("usb-storage: no disks: {:?}\n", error);
                }
            })?;
            Ok(Bound {
                storage,
                host: slot,
            })
        })
    }

    /// `usb_stor_disconnect`.
    fn disconnect(_: &Interface<Core<'_>>, bound: Pin<&Bound>) {
        // With the device still there, what it has cached is kept first.
        let host = bound.host.lock().take();
        drop(host);
        // Somebody may still be looking for disks.
        bound.storage.stopped.store(true, Ordering::Release);
        // The command that runs is the last.
        drop(bound.storage.pipes.lock());
    }
}

kernel::module_usb_driver! {
    type: UsbStorage,
    name: "usb-storage",
    authors: ["Matthew Dharm <mdharm-usb@one-eyed-alien.net>"],
    description: "USB Mass Storage driver for Linux",
    license: "GPL",
}
