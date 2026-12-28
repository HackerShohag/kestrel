// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Tests with a simulated USB stick.

use alloc::string::String;
use alloc::vec;
use std::sync::Once;

use kernel::usb::ch9::{CtrlRequest, DeviceDescriptor};
use kernel::usb::fake::{Function, Port, Reply};
use kestrel_blk::{BLOCK_SIZE, Disk, genhd};

use super::*;

/// How the stick misbehaves, once.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Fault {
    /// It refuses the data, and says that the command failed.
    Refuse,
    /// It sends half of the data, and says so or does not.
    Short {
        honest: bool,
    },
    /// It sends all, and says that some is missing.
    Miscount,
    /// The status is empty first, refused first, of another command, of
    /// another signature, or says that the two have lost each other.
    EmptyStatus,
    StallStatus,
    WrongTag,
    WrongSign,
    Phase,
    /// It sends the status in place of the data.
    NoData,
    /// The command fails without a reason.
    Unexplained,
}

struct Shared {
    bytes: Vec<u8>,
    /// The next read or write of the disk meets this, so many times.
    fault: Option<(Fault, u32)>,
    /// SCSI commands, but not the ones for sense data, with unit.
    commands: Vec<(u8, u8)>,
    resets: u32,
    clears: Vec<u8>,
    /// Always says that some is missing.
    miscounts: bool,
}

/// What a command is at.
enum Phase {
    Command,
    /// Data to send, or how much to take and where to put it.
    Send(Vec<u8>),
    Take(usize, usize),
    Status,
}

struct Stick {
    shared: Arc<SpinLock<Shared>>,
    /// It is a SuperSpeed device.
    fast: bool,
    max_lun: Option<u8>,
    phase: Phase,
    tag: u32,
    result: u8,
    residue: u32,
    sense: [u8; 18],
    fault: Option<Fault>,
}

impl Stick {
    fn command(&mut self, block: &[u8]) {
        assert_eq!(block.len(), 31);
        assert_eq!(&block[..4], b"USBC");
        let word = |at: usize| u32::from_le_bytes(block[at..at + 4].try_into().unwrap());
        self.tag = word(4);
        let length = word(8) as usize;
        let cdb = &block[15..15 + usize::from(block[14])];
        let mut shared = self.shared.lock();
        if cdb[0] != opcode::REQUEST_SENSE {
            shared.commands.push((block[13], cdb[0]));
        }
        let blocks = (shared.bytes.len() / 512) as u32;
        let at = || u32::from_be_bytes(cdb[2..6].try_into().unwrap()) as usize * 512;
        self.result = 0;
        self.residue = 0;
        self.fault = None;
        if matches!(cdb[0], opcode::READ_10 | opcode::WRITE_10)
            && let Some((fault, times)) = shared.fault
        {
            shared.fault = (times > 1).then_some((fault, times - 1));
            self.fault = Some(fault);
        }
        let mut data = match cdb[0] {
            opcode::TEST_UNIT_READY | opcode::SYNCHRONIZE_CACHE | opcode::START_STOP => vec![],
            opcode::INQUIRY => {
                let mut data = vec![0, 0x80, 4, 2, 31, 0, 0, 0];
                data.extend(b"Maker   USB stick       1.00");
                data
            }
            opcode::REQUEST_SENSE => self.sense.to_vec(),
            opcode::READ_CAPACITY => [blocks - 1, 512].map(u32::to_be_bytes).concat(),
            // Less than it is asked for.
            opcode::MODE_SENSE => vec![2, 0, 0],
            opcode::READ_10 => shared.bytes[at()..at() + length].to_vec(),
            opcode::WRITE_10 => {
                self.phase = Phase::Take(at(), length);
                assert_eq!(block[12], 0);
                return;
            }
            _ => {
                // Illegal request: no such command.
                self.sense = [0x70, 0, 5, 0, 0, 0, 0, 10, 0, 0, 0, 0, 0x20, 0, 0, 0, 0, 0];
                self.result = 1;
                self.phase = if length > 0 {
                    self.fault = Some(Fault::Refuse);
                    Phase::Send(vec![])
                } else {
                    Phase::Status
                };
                return;
            }
        };
        data.truncate(length);
        self.residue = (length - data.len()) as u32;
        if shared.miscounts && length > 0 {
            self.residue = length as u32;
        }
        assert_eq!(block[12], if length > 0 { 0x80 } else { block[12] });
        self.phase = if length > 0 {
            Phase::Send(data)
        } else {
            Phase::Status
        };
    }

    fn fail(&mut self, sense: [u8; 3]) {
        self.result = 1;
        self.sense = [0; 18];
        self.sense[0] = 0x70;
        self.sense[2] = sense[0];
        self.sense[12] = sense[1];
        self.sense[13] = sense[2];
    }

    fn status(&self, sign: &[u8; 4], tag: u32, status: u8) -> Vec<u8> {
        [
            &sign[..],
            &tag.to_le_bytes(),
            &self.residue.to_le_bytes(),
            &[status],
        ]
        .concat()
    }
}

impl Function for Stick {
    fn about(&self) -> DeviceDescriptor {
        DeviceDescriptor {
            bcdUSB: if self.fast { 0x0300 } else { 0x0200 },
            bMaxPacketSize0: if self.fast { 9 } else { 64 },
            ..usb::fake::about()
        }
    }

    fn interfaces(&self) -> Vec<u8> {
        let mut bytes = vec![9, 4, 0, 0, 3, 8, 6, 0x50, 0];
        // One of no use here, before the others.
        bytes.extend([7, 5, 0x83, 3, 8, 0, 10]);
        if self.fast {
            bytes.extend([6, 0x30, 0, 0, 8, 0]);
        }
        for address in [0x81, 0x02] {
            if self.fast {
                bytes.extend([7, 5, address, 2, 0, 4, 0, 6, 0x30, 0, 0, 0, 0]);
            } else {
                bytes.extend([7, 5, address, 2, 0, 2, 0]);
            }
        }
        bytes
    }

    fn control(&mut self, request: CtrlRequest, _: &[u8]) -> Result<Vec<u8>> {
        assert_eq!(request.wIndex, 0);
        match (request.bRequestType, request.bRequest) {
            (0xa1, 0xfe) => self.max_lun.map(|lun| vec![lun]).ok_or(EPIPE),
            (0x21, 0xff) => {
                self.shared.lock().resets += 1;
                self.phase = Phase::Command;
                Ok(vec![])
            }
            _ => Err(EPIPE),
        }
    }

    fn cleared(&mut self, endpoint: u8) {
        self.shared.lock().clears.push(endpoint);
    }

    fn transfer(&mut self, endpoint: u8, data: &[u8], len: usize) -> Reply {
        match (endpoint, core::mem::replace(&mut self.phase, Phase::Status)) {
            (0x02, Phase::Command) => {
                self.command(data);
                Reply::Taken(data.len())
            }
            (0x02, Phase::Take(at, length)) => {
                assert_eq!(data.len(), length);
                match self.fault {
                    Some(Fault::Refuse) => {
                        self.fail([3, 0x0c, 0]);
                        return Reply::Fail(EPIPE);
                    }
                    Some(Fault::Miscount) => self.residue = 512,
                    _ => self.shared.lock().bytes[at..at + length].copy_from_slice(data),
                }
                Reply::Taken(length)
            }
            (0x81, Phase::Send(bytes)) => match self.fault {
                Some(Fault::Refuse) => {
                    if self.result == 0 {
                        self.fail([3, 0x11, 0]);
                    }
                    Reply::Fail(EPIPE)
                }
                Some(Fault::Short { honest }) => {
                    self.residue = if honest { bytes.len() as u32 / 2 } else { 0 };
                    Reply::Data(bytes[..bytes.len() / 2].to_vec())
                }
                Some(Fault::Miscount) => {
                    self.residue = 512;
                    Reply::Data(bytes)
                }
                Some(Fault::NoData) => {
                    self.fail([2, 0x3a, 0]);
                    self.phase = Phase::Command;
                    Reply::Data(self.status(b"USBS", self.tag, 1))
                }
                _ => Reply::Data(bytes),
            },
            (0x81, Phase::Status) => {
                self.phase = Phase::Command;
                let (mut sign, mut tag, mut result) = (b"USBS", self.tag, self.result);
                match self.fault.take() {
                    Some(Fault::EmptyStatus) => {
                        self.phase = Phase::Status;
                        return Reply::Data(vec![]);
                    }
                    Some(Fault::StallStatus) => {
                        self.phase = Phase::Status;
                        return Reply::Fail(EPIPE);
                    }
                    Some(Fault::WrongTag) => tag += 1,
                    Some(Fault::WrongSign) => sign = b"USBX",
                    Some(Fault::Phase) => result = 2,
                    Some(Fault::Unexplained) => {
                        self.fail([0, 0, 0]);
                        result = 1;
                    }
                    _ => {}
                }
                assert!(len >= 13);
                Reply::Data(self.status(sign, tag, result))
            }
            (endpoint, _) => panic!("{endpoint:#x} at the wrong time"),
        }
    }
}

fn port(speed: Speed) -> Port {
    static START: Once = Once::new();
    START.call_once(|| kernel::module::init(MODULES));
    Port::new(speed)
}

fn stick(max_lun: Option<u8>, miscounts: bool) -> (Stick, Arc<SpinLock<Shared>>) {
    let shared = Arc::new(SpinLock::__new(Shared {
        bytes: vec![0; 2048 * 512],
        fault: None,
        commands: vec![],
        resets: 0,
        clears: vec![],
        miscounts,
    }));
    let stick = Stick {
        shared: shared.clone(),
        fast: false,
        max_lun,
        phase: Phase::Command,
        tag: 0,
        result: 0,
        residue: 0,
        sense: [0; 18],
        fault: None,
    };
    (stick, shared)
}

fn names() -> Vec<String> {
    genhd::disks()
        .iter()
        .map(|disk| disk.name.clone())
        .collect()
}

fn disk(name: &str) -> Disk {
    Disk::new(genhd::find(name).expect("listed").device)
}

#[test]
fn a_stick_is_a_disk_until_it_is_unplugged() {
    let port = port(Speed::High);
    let (stick, shared) = stick(None, false);
    port.plug(stick);
    assert_eq!(names(), [""; 0], "the hubs do not wait for it");
    SCAN.run_held();
    assert_eq!(names(), ["sda"]);
    // Nobody asked it for its units, which many do not survive.
    let asked = |what| {
        shared
            .lock()
            .commands
            .iter()
            .any(|command| command.1 == what)
    };
    assert!(!asked(opcode::REPORT_LUNS));
    let disk = disk("sda");
    assert_eq!(disk.blocks(), 2048 * 512 / BLOCK_SIZE as u64);

    let bytes: Vec<u8> = (0..40 * BLOCK_SIZE).map(|at| (at / 7) as u8).collect();
    disk.write(3, bytes.clone()).unwrap();
    assert_eq!(shared.lock().resets, 0);
    let start = 3 * BLOCK_SIZE;
    assert!(shared.lock().bytes[start..start + bytes.len()] == bytes);
    assert!(disk.read(3, 40).unwrap() == bytes);
    disk.flush().unwrap();

    port.unplug();
    assert_eq!(names(), [""; 0]);
    assert!(disk.read(3, 1).is_err());
}

#[test]
fn a_stick_that_is_gone_before_it_is_looked_at_is_no_disk() {
    let port = port(Speed::High);
    let (stick, shared) = stick(None, false);
    port.plug(stick);
    port.unplug();
    SCAN.run_held();
    assert_eq!(names(), [""; 0]);
    assert_eq!(shared.lock().commands, []);
}

#[test]
fn a_reader_of_cards_has_a_disk_for_each() {
    let port = port(Speed::Super);
    let (mut stick, shared) = stick(Some(1), false);
    stick.fast = true;
    port.plug(stick);
    SCAN.run_held();
    assert_eq!(names(), ["sda", "sdb"]);
    shared.lock().commands.clear();
    disk("sdb").read(0, 1).unwrap();
    assert_eq!(shared.lock().commands, [(1, opcode::READ_10)]);
}

#[test]
fn what_goes_wrong_once_is_made_good() {
    let port = port(Speed::High);
    let (stick, shared) = stick(Some(0), false);
    port.plug(stick);
    SCAN.run_held();
    let disk = disk("sda");
    let want = vec![0x5a; 2 * BLOCK_SIZE];
    disk.write(8, want.clone()).unwrap();
    // How often it is reset for each.
    let faults = [
        (Fault::Short { honest: true }, 1),
        (Fault::Short { honest: false }, 1),
        (Fault::Miscount, 1),
        (Fault::EmptyStatus, 0),
        (Fault::StallStatus, 0),
        (Fault::WrongTag, 1),
        (Fault::WrongSign, 1),
        (Fault::Phase, 1),
        (Fault::Unexplained, 1),
    ];
    for (fault, resets) in faults {
        shared.lock().resets = 0;
        shared.lock().clears.clear();
        shared.lock().fault = Some((fault, 1));
        assert!(disk.read(8, 2).unwrap() == want, "{fault:?}");
        let clears = core::mem::take(&mut shared.lock().clears);
        if resets > 0 {
            assert_eq!(clears, [0x81, 0x02], "{fault:?}");
        }
        assert_eq!(shared.lock().resets, resets, "{fault:?}");
    }
    shared.lock().fault = Some((Fault::Miscount, 1));
    disk.write(20, want.clone()).unwrap();
    let start = 20 * BLOCK_SIZE;
    assert!(shared.lock().bytes[start..start + want.len()] == want);
}

#[test]
fn what_stays_wrong_is_an_error() {
    let port = port(Speed::High);
    let (stick, shared) = stick(Some(0), false);
    port.plug(stick);
    SCAN.run_held();
    let disk = disk("sda");
    // The device says why: nothing is gained by a reset.
    shared.lock().fault = Some((Fault::Refuse, 100));
    assert!(disk.read(8, 1).is_err());
    assert!(disk.write(8, vec![1; BLOCK_SIZE]).is_err());
    assert_eq!(shared.lock().resets, 0);
    shared.lock().fault = Some((Fault::NoData, 100));
    assert!(disk.read(8, 1).is_err());
    assert_eq!(shared.lock().resets, 0);
    shared.lock().fault = Some((Fault::Phase, 100));
    assert!(disk.read(8, 1).is_err());
    assert!(shared.lock().resets >= TRIES);
    // And it goes on when it behaves again.
    shared.lock().fault = None;
    assert_eq!(disk.read(8, 1).unwrap(), vec![0; BLOCK_SIZE]);
}

#[test]
fn one_that_cannot_count_is_believed_once_it_is_known() {
    let port = port(Speed::High);
    let (stick, shared) = stick(Some(0), true);
    port.plug(stick);
    SCAN.run_held();
    assert_eq!(names(), ["sda"]);
    disk("sda").read(0, 4).unwrap();
    assert_eq!(shared.lock().resets, 0);
}

#[test]
fn what_it_says_of_its_units_is_not_believed_beyond_reason() {
    let port = port(Speed::High);
    let (stick, _shared) = stick(Some(200), false);
    port.plug(stick);
    SCAN.run_held();
    assert_eq!(names(), ["sda"]);
}

#[test]
fn a_disk_keeps_what_it_has_cached_when_the_driver_goes() {
    let port = port(Speed::High);
    let (stick, shared) = stick(None, false);
    port.plug(stick);
    SCAN.run_held();
    disk("sda").write(0, vec![1; BLOCK_SIZE]).unwrap();
    shared.lock().commands.clear();
    usb::BUS.unregister("usb-storage");
    assert_eq!(names(), [""; 0]);
    let commands = shared.lock().commands.clone();
    kernel::module::init(MODULES);
    assert_eq!(commands, [(0, opcode::SYNCHRONIZE_CACHE)]);
    SCAN.run_held();
    assert_eq!(names(), ["sda"], "it is found again");
}
