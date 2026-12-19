// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the UFS host controller core, on a simulated UFSHCI
//! controller with one logical unit behind it: registers on `io::fake`,
//! the controller's DMA through `dma::fake`, its interrupt raised from a
//! thread of its own, as hardware would.

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::boxed::Box;
use std::sync::mpsc;

use kernel::device::Core;
use kernel::dma::fake::{device_read, device_write};
use kernel::io::fake::Region;
use kernel::pci::{self, DeviceId, IrqTypes, Vendor};
use kernel::prelude::*;
use kernel::scsi::{self, opcode};
use kernel::{irq, pci_device_table};
use kestrel_blk::{BLOCK_SIZE, Disk, genhd};
use kestrel_core::sync::SpinLock;

use crate::ufshcd::{Hba, Regs, VariantOps, query_allowed};
use crate::ufshci::*;

const SECTOR: usize = 4096;
const SECTORS: usize = 64;

/// A UFS controller and device, as far as the core uses them.
pub(crate) struct Controller {
    region: Arc<Region>,
    /// Serialises the registers the controller and the driver both
    /// change (doorbell, interrupt status).
    lock: SpinLock<()>,
    image: SpinLock<Vec<u8>>,
    /// READ FLAG fDeviceInit answers "still set" this many times.
    init_busy: AtomicU32,
    device_init_set: AtomicBool,
    /// Transfer requests' transaction codes and CDB opcodes, in order.
    seen: SpinLock<Vec<(u8, u8)>>,
    /// READ(10) commands are taken and never finished.
    hang_reads: AtomicBool,
    /// ABORT TASK fails (the device's service response).
    refuse_abort: AtomicBool,
    /// Task management requests: function and task tag, in order.
    tm_seen: SpinLock<Vec<(u8, u8)>>,
    /// Times the controller was enabled.
    enables: AtomicU32,
    irq: AtomicU32,
    /// The thread that raises the interrupt.
    work: SpinLock<Option<mpsc::Sender<u32>>>,
    /// UIC commands: the command, argument 1 (the attribute) and
    /// argument 3 (the value set).
    uic: SpinLock<Vec<(u32, u32, u32)>>,
    /// The device descriptor's wManufacturerID.
    manufacturer: AtomicU32,
    /// The device's bRefClkFreq.
    ref_clk_freq: AtomicU32,
    /// Power mode changes fail.
    fail_pwr_mode: AtomicBool,
}

/// The simulated PCI functions are global, and every bus offers each of
/// them to its drivers: one test at a time.
pub(crate) static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(crate) fn reg(region: &Region, offset: usize) -> u32 {
    region.get(offset, 4) as u32
}

pub(crate) fn set_reg(region: &Region, offset: usize, value: u32) {
    region.set(offset, 4, u64::from(value))
}

impl Controller {
    /// A controller at `base` whose sector `n` is filled with `fill + n`.
    fn new(base: u64, irq: u32, fill: u8) -> Arc<Controller> {
        // The function's BAR region, replaced to give it a behaviour.
        let region = kernel::io::fake::add(base as usize, 0x1000);
        // 32 transfer slots, 8 task slots, 64-bit addressing; UFSHCI 3.0.
        set_reg(
            &region,
            REG_CONTROLLER_CAPABILITIES,
            0x1f | 7 << 16 | MASK_64_ADDRESSING_SUPPORT,
        );
        set_reg(&region, REG_UFS_VERSION, 0x300);
        let image: Vec<u8> = (0..SECTOR * SECTORS)
            .map(|at| fill + (at / SECTOR) as u8)
            .collect();
        let controller = Arc::new(Controller {
            region: region.clone(),
            lock: SpinLock::new(()),
            image: SpinLock::new(image),
            init_busy: AtomicU32::new(2),
            device_init_set: AtomicBool::new(false),
            seen: SpinLock::new(Vec::new()),
            hang_reads: AtomicBool::new(false),
            refuse_abort: AtomicBool::new(false),
            tm_seen: SpinLock::new(Vec::new()),
            enables: AtomicU32::new(0),
            irq: AtomicU32::new(irq),
            work: SpinLock::new(None),
            uic: SpinLock::new(Vec::new()),
            manufacturer: AtomicU32::new(u32::from(crate::ufs_quirks::UFS_VENDOR_SAMSUNG)),
            ref_clk_freq: AtomicU32::new(0),
            fail_pwr_mode: AtomicBool::new(false),
        });
        let (sender, receiver) = mpsc::channel::<u32>();
        *controller.work.lock() = Some(sender);
        let worker = controller.clone();
        std::thread::spawn(move || {
            while receiver.recv().is_ok() {
                irq::fake::raise(worker.irq.load(Ordering::Relaxed));
            }
        });
        let model = controller.clone();
        region.set_model(Box::new(move |region, offset, _width, write| {
            model.access(region, offset, write)
        }));
        controller
    }

    fn access(&self, region: &Region, offset: usize, write: Option<u64>) -> Option<u64> {
        let value = write? as u32;
        let guard = self.lock.lock();
        match offset {
            REG_CONTROLLER_ENABLE => {
                set_reg(region, offset, value & CONTROLLER_ENABLE);
                let status = if value & CONTROLLER_ENABLE != 0 {
                    self.enables.fetch_add(1, Ordering::Relaxed);
                    UFSHCD_STATUS_READY
                } else {
                    // In reset the controller lets go of every request.
                    for register in [
                        REG_UTP_TRANSFER_REQ_DOOR_BELL,
                        REG_UTP_TRANSFER_REQ_LIST_RUN_STOP,
                        REG_UTP_TASK_REQ_DOOR_BELL,
                        REG_UTP_TASK_REQ_LIST_RUN_STOP,
                    ] {
                        set_reg(region, register, 0);
                    }
                    0
                };
                set_reg(region, REG_CONTROLLER_STATUS, status);
            }
            REG_UTP_TASK_REQ_DOOR_BELL => {
                assert_eq!(
                    reg(region, REG_UTP_TASK_REQ_LIST_RUN_STOP),
                    1,
                    "a task request before the task list runs"
                );
                for slot in 0..8 {
                    if value & (1 << slot) != 0 {
                        self.run_task(region, slot);
                    }
                }
                let status = reg(region, REG_INTERRUPT_STATUS);
                set_reg(region, REG_INTERRUPT_STATUS, status | UTP_TASK_REQ_COMPL);
            }
            REG_UTP_TASK_REQ_LIST_CLEAR => {
                let bell = reg(region, REG_UTP_TASK_REQ_DOOR_BELL);
                set_reg(region, REG_UTP_TASK_REQ_DOOR_BELL, bell & value);
            }
            REG_INTERRUPT_STATUS => {
                let status = reg(region, offset);
                set_reg(region, offset, status & !value);
            }
            REG_UIC_COMMAND => {
                self.uic.lock().push((
                    value,
                    reg(region, REG_UIC_COMMAND_ARG_1),
                    reg(region, REG_UIC_COMMAND_ARG_3),
                ));
                if value == UIC_CMD_DME_LINK_STARTUP {
                    let status = reg(region, REG_CONTROLLER_STATUS);
                    set_reg(region, REG_CONTROLLER_STATUS, status | DEVICE_PRESENT);
                }
                // Setting PA_PWRMODE changes the power mode: done, and
                // how it went (PWR_ERROR_CAP when it fails).
                if value == UIC_CMD_DME_SET
                    && reg(region, REG_UIC_COMMAND_ARG_1) == uic_arg_mib(PA_PWRMODE)
                {
                    let result = if self.fail_pwr_mode.load(Ordering::Relaxed) {
                        0x4
                    } else {
                        PWR_LOCAL
                    };
                    let status =
                        reg(region, REG_CONTROLLER_STATUS) & !UIC_POWER_MODE_CHANGE_REQ_STATUS_MASK;
                    set_reg(region, REG_CONTROLLER_STATUS, status | result << 8);
                    let status = reg(region, REG_INTERRUPT_STATUS);
                    set_reg(region, REG_INTERRUPT_STATUS, status | UIC_POWER_MODE);
                }
                // DME_GET answers 1 for every attribute.
                set_reg(region, REG_UIC_COMMAND_ARG_2, UIC_CMD_RESULT_SUCCESS);
                set_reg(region, REG_UIC_COMMAND_ARG_3, 1);
                let status = reg(region, REG_INTERRUPT_STATUS);
                set_reg(region, REG_INTERRUPT_STATUS, status | UIC_COMMAND_COMPL);
            }
            REG_UTP_TRANSFER_REQ_DOOR_BELL => {
                assert_eq!(
                    reg(region, REG_UTP_TRANSFER_REQ_LIST_RUN_STOP),
                    1,
                    "the doorbell rings before the list runs"
                );
                let bell = reg(region, offset);
                assert_eq!(bell & value, 0, "a busy slot was rung again");
                set_reg(region, offset, bell | value);
                drop(guard);
                // The requests run now, in the driver's thread: on the
                // host, its timeouts pass at once. Only the interrupt
                // comes from another thread, as the driver holds its
                // lock while it rings.
                if self.run(value)
                    && let Some(work) = self.work.lock().as_ref()
                {
                    let _ = work.send(value);
                }
                return Some(0);
            }
            REG_UTP_TRANSFER_REQ_LIST_CLEAR => {
                let bell = reg(region, REG_UTP_TRANSFER_REQ_DOOR_BELL);
                set_reg(region, REG_UTP_TRANSFER_REQ_DOOR_BELL, bell & value);
            }
            _ => return None,
        }
        Some(0)
    }

    /// A task management request in `slot` of the task list: QUERY TASK
    /// says whether the task's transfer request is still in the
    /// controller (the model's device holds whatever its controller
    /// does); ABORT TASK leaves the request for the driver to clear.
    fn run_task(&self, region: &Region, slot: usize) {
        let list = u64::from(reg(region, REG_UTP_TASK_REQ_LIST_BASE_L))
            | u64::from(reg(region, REG_UTP_TASK_REQ_LIST_BASE_H)) << 32;
        let at = list + (slot * UTMRD_SIZE) as u64;
        let desc = device_read(at, UTMRD_SIZE).expect("the task descriptor is in DMA memory");
        assert_eq!(desc[UTRD_OCS], OCS_INVALID_COMMAND_STATUS);
        let request = &desc[UTMRD_REQUEST..UTMRD_RESPONSE];
        assert_eq!(request[UPIU_TRANSACTION_CODE], UPIU_TRANSACTION_TASK_REQ);
        let be32 = |at: usize| u32::from_be_bytes(request[at..at + 4].try_into().unwrap());
        assert_eq!(be32(UPIU_TM_INPUT_PARAM1), u32::from(request[UPIU_LUN]));
        let (function, task) = (request[UPIU_TM_FUNCTION], be32(UPIU_TM_INPUT_PARAM2) as u8);
        self.tm_seen.lock().push((function, task));
        let held = reg(region, REG_UTP_TRANSFER_REQ_DOOR_BELL) & (1 << task) != 0;
        let response = match function {
            UFS_QUERY_TASK if held => UPIU_TASK_MANAGEMENT_FUNC_SUCCEEDED,
            UFS_QUERY_TASK => UPIU_TASK_MANAGEMENT_FUNC_COMPL,
            UFS_ABORT_TASK if self.refuse_abort.load(Ordering::Relaxed) => {
                UPIU_TASK_MANAGEMENT_FUNC_FAILED
            }
            UFS_ABORT_TASK => UPIU_TASK_MANAGEMENT_FUNC_COMPL,
            _ => UPIU_TASK_MANAGEMENT_FUNC_NOT_SUPPORTED,
        };
        let mut upiu = [0u8; 32];
        upiu[UPIU_TRANSACTION_CODE] = UPIU_TRANSACTION_TASK_RSP;
        upiu[UPIU_TASK_TAG] = request[UPIU_TASK_TAG];
        upiu[UPIU_TM_OUTPUT_PARAM1 + 3] = response;
        assert!(device_write(at + UTMRD_RESPONSE as u64, &upiu));
        assert!(device_write(at + UTRD_OCS as u64, &[OCS_SUCCESS]));
    }

    /// The controller's side of a doorbell: run each request rung; true
    /// if one finished and the interrupt is to be raised.
    fn run(&self, bits: u32) -> bool {
        let mut finished = false;
        for slot in 0..32 {
            if bits & (1 << slot) != 0 && self.run_slot(slot) {
                let _guard = self.lock.lock();
                let bell = reg(&self.region, REG_UTP_TRANSFER_REQ_DOOR_BELL);
                set_reg(
                    &self.region,
                    REG_UTP_TRANSFER_REQ_DOOR_BELL,
                    bell & !(1 << slot),
                );
                let status = reg(&self.region, REG_INTERRUPT_STATUS);
                set_reg(
                    &self.region,
                    REG_INTERRUPT_STATUS,
                    status | UTP_TRANSFER_REQ_COMPL,
                );
                finished = true;
            }
        }
        finished && reg(&self.region, REG_INTERRUPT_ENABLE) & UTP_TRANSFER_REQ_COMPL != 0
    }

    /// Run the request in `slot`; false if it is left hanging.
    fn run_slot(&self, slot: usize) -> bool {
        let list = u64::from(reg(&self.region, REG_UTP_TRANSFER_REQ_LIST_BASE_L))
            | u64::from(reg(&self.region, REG_UTP_TRANSFER_REQ_LIST_BASE_H)) << 32;
        let utrd_at = list + (slot * UTRD_SIZE) as u64;
        let utrd = device_read(utrd_at, UTRD_SIZE).expect("the descriptor is in DMA memory");
        let le16 = |at: usize| usize::from(u16::from_le_bytes([utrd[at], utrd[at + 1]]));
        let ucd = u64::from_le_bytes(utrd[UTRD_UCD_BASE..UTRD_UCD_BASE + 8].try_into().unwrap());
        let response_at = ucd + 4 * le16(UTRD_RESPONSE_OFFSET) as u64;
        let prdt_at = ucd + 4 * le16(UTRD_PRDT_OFFSET) as u64;
        assert_eq!(utrd[UTRD_FLAGS] >> 4, UTP_CMD_TYPE_UFS_STORAGE);
        assert_eq!(utrd[UTRD_OCS], OCS_INVALID_COMMAND_STATUS);
        let upiu = device_read(ucd, UPIU_SIZE).unwrap();
        assert_eq!(
            usize::from(upiu[UPIU_TASK_TAG]),
            slot,
            "the task tag is the slot"
        );
        let mut response = vec![0u8; UPIU_SIZE];
        response[UPIU_TASK_TAG] = upiu[UPIU_TASK_TAG];
        let code = upiu[UPIU_TRANSACTION_CODE];
        match code {
            UPIU_TRANSACTION_NOP_OUT => {
                self.seen.lock().push((code, 0));
                response[UPIU_TRANSACTION_CODE] = UPIU_TRANSACTION_NOP_IN;
            }
            UPIU_TRANSACTION_QUERY_REQ => {
                let (op, idn) = (upiu[UPIU_QUERY_OPCODE], upiu[UPIU_QUERY_IDN]);
                self.seen.lock().push((code, op));
                if matches!(op, UPIU_QUERY_OPCODE_SET_FLAG | UPIU_QUERY_OPCODE_READ_FLAG) {
                    assert_eq!(idn, QUERY_FLAG_IDN_FDEVICEINIT);
                }
                response[UPIU_TRANSACTION_CODE] = UPIU_TRANSACTION_QUERY_RSP;
                match op {
                    UPIU_QUERY_OPCODE_READ_DESC => {
                        assert_eq!(idn, QUERY_DESC_IDN_DEVICE);
                        assert_eq!(
                            upiu[UPIU_QUERY_FUNCTION],
                            UPIU_QUERY_FUNC_STANDARD_READ_REQUEST
                        );
                        // A UFS 2.1 device descriptor: its length, and the
                        // manufacturer.
                        let mut desc = [0u8; 0x40];
                        desc[0] = 0x40;
                        let manufacturer = self.manufacturer.load(Ordering::Relaxed) as u16;
                        desc[DEVICE_DESC_PARAM_MANF_ID..DEVICE_DESC_PARAM_MANF_ID + 2]
                            .copy_from_slice(&manufacturer.to_be_bytes());
                        let asked = usize::from(u16::from_be_bytes([
                            upiu[UPIU_QUERY_LENGTH],
                            upiu[UPIU_QUERY_LENGTH + 1],
                        ]));
                        let length = desc.len().min(asked);
                        response[UPIU_QUERY_LENGTH..UPIU_QUERY_LENGTH + 2]
                            .copy_from_slice(&(length as u16).to_be_bytes());
                        response.truncate(UPIU_HEADER_SIZE);
                        response.extend_from_slice(&desc[..length]);
                    }
                    UPIU_QUERY_OPCODE_READ_ATTR => {
                        assert_eq!(idn, QUERY_ATTR_IDN_REF_CLK_FREQ);
                        let value = self.ref_clk_freq.load(Ordering::Relaxed);
                        response[UPIU_QUERY_VALUE..UPIU_QUERY_VALUE + 4]
                            .copy_from_slice(&value.to_be_bytes());
                    }
                    UPIU_QUERY_OPCODE_SET_FLAG => {
                        assert_eq!(
                            upiu[UPIU_QUERY_FUNCTION],
                            UPIU_QUERY_FUNC_STANDARD_WRITE_REQUEST
                        );
                        self.device_init_set.store(true, Ordering::Relaxed);
                    }
                    UPIU_QUERY_OPCODE_READ_FLAG => {
                        let busy = self.init_busy.load(Ordering::Relaxed);
                        let set = self.device_init_set.load(Ordering::Relaxed) && busy > 0;
                        if busy > 0 {
                            self.init_busy.store(busy - 1, Ordering::Relaxed);
                        }
                        response[UPIU_QUERY_VALUE + 3] = u8::from(set);
                    }
                    _ => panic!("query opcode {op:#x} reached the device"),
                }
            }
            UPIU_TRANSACTION_COMMAND => {
                let cdb = &upiu[UPIU_CDB..UPIU_CDB + 16];
                self.seen.lock().push((code, cdb[0]));
                if cdb[0] == opcode::READ_10 && self.hang_reads.load(Ordering::Relaxed) {
                    return false;
                }
                let len = u32::from_be_bytes(upiu[12..16].try_into().unwrap()) as usize;
                let entries = le16(UTRD_PRDT_LENGTH);
                let buffer = if entries > 0 {
                    let entry = device_read(prdt_at, PRDT_ENTRY_SIZE).unwrap();
                    let address = u64::from_le_bytes(entry[0..8].try_into().unwrap());
                    let size = u32::from_le_bytes(entry[12..16].try_into().unwrap()) as usize + 1;
                    assert_eq!(size, len, "the PRD entry covers the transfer");
                    Some(address)
                } else {
                    assert_eq!(len, 0);
                    None
                };
                response[UPIU_TRANSACTION_CODE] = UPIU_TRANSACTION_RESPONSE;
                let lun = upiu[UPIU_LUN];
                let (status, data_in) = self.scsi(lun, cdb, len, buffer, upiu[UPIU_FLAGS]);
                response[UPIU_STATUS] = status;
                if status == scsi::status::CHECK_CONDITION {
                    // Illegal request, invalid command operation code.
                    response[UPIU_SENSE_DATA_LEN + 1] = 18;
                    response[UPIU_SENSE_DATA] = 0x70;
                    response[UPIU_SENSE_DATA + 2] = scsi::sense_key::ILLEGAL_REQUEST;
                    response[UPIU_SENSE_DATA + 7] = 10;
                    response[UPIU_SENSE_DATA + 12] = 0x20;
                }
                if let (Some(address), Some(data)) = (buffer, data_in) {
                    assert!(device_write(address, &data[..len.min(data.len())]));
                }
            }
            _ => panic!("transaction {code:#x}"),
        }
        assert!(device_write(response_at, &response));
        assert!(device_write(utrd_at + UTRD_OCS as u64, &[OCS_SUCCESS]));
        true
    }

    /// A logical unit 0 of 64 sectors of 4096 bytes; nothing else.
    fn scsi(
        &self,
        lun: u8,
        cdb: &[u8],
        len: usize,
        buffer: Option<u64>,
        flags: u8,
    ) -> (u8, Option<Vec<u8>>) {
        use scsi::status::{CHECK_CONDITION, GOOD};
        let good = |data: Vec<u8>| (GOOD, Some(data));
        if lun != 0 && cdb[0] != opcode::REPORT_LUNS {
            if cdb[0] == opcode::INQUIRY {
                let mut data = vec![0u8; 36];
                data[0] = 0x7f;
                return good(data);
            }
            return (CHECK_CONDITION, None);
        }
        match cdb[0] {
            opcode::INQUIRY => {
                let mut data = vec![b' '; 36];
                data[0] = 0;
                data[1] = 0;
                data[2] = 6;
                data[3] = 2;
                data[4] = 31;
                data[5..8].fill(0);
                data[8..12].copy_from_slice(b"QEMU");
                data[16..20].copy_from_slice(b"QEMU");
                good(data)
            }
            opcode::REPORT_LUNS => {
                let mut data = vec![0u8; 16];
                data[3] = 8;
                good(data)
            }
            opcode::TEST_UNIT_READY | opcode::SYNCHRONIZE_CACHE => (GOOD, None),
            opcode::READ_CAPACITY => {
                let mut data = vec![0u8; 8];
                data[0..4].copy_from_slice(&(SECTORS as u32 - 1).to_be_bytes());
                data[4..8].copy_from_slice(&(SECTOR as u32).to_be_bytes());
                good(data)
            }
            opcode::SERVICE_ACTION_IN_16 => {
                let mut data = vec![0u8; 32];
                data[0..8].copy_from_slice(&(SECTORS as u64 - 1).to_be_bytes());
                data[8..12].copy_from_slice(&(SECTOR as u32).to_be_bytes());
                good(data)
            }
            opcode::MODE_SENSE_10 => good(vec![0u8; len]),
            opcode::READ_10 | opcode::WRITE_10 => {
                let lba = u32::from_be_bytes(cdb[2..6].try_into().unwrap()) as usize;
                let count = usize::from(u16::from_be_bytes([cdb[7], cdb[8]]));
                assert_eq!(count * SECTOR, len);
                let range = lba * SECTOR..(lba + count) * SECTOR;
                if cdb[0] == opcode::READ_10 {
                    assert_eq!(flags, UPIU_CMD_FLAGS_READ);
                    good(self.image.lock()[range].to_vec())
                } else {
                    assert_eq!(flags, UPIU_CMD_FLAGS_WRITE);
                    let data = device_read(buffer.unwrap(), len).unwrap();
                    self.image.lock()[range].copy_from_slice(&data);
                    (GOOD, None)
                }
            }
            _ => (CHECK_CONDITION, None),
        }
    }
}

/// Put a GPT on `image` (of [`SECTORS`] sectors) with one partition,
/// `name`, on sectors `first..=last`, keeping the first byte, which tells
/// the test's disks apart.
fn put_gpt(image: &mut [u8], first: u64, last: u64, name: &str) {
    use kestrel_blk::partitions::efi::efi_crc32;
    let lbas = SECTORS as u64;
    image[1..SECTOR].fill(0);
    image[446 + 4] = 0xee;
    image[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
    image[446 + 12..446 + 16].copy_from_slice(&((lbas - 1) as u32).to_le_bytes());
    image[510] = 0x55;
    image[511] = 0xaa;
    let mut array = vec![0u8; 128 * 128];
    // Linux's filesystem data type.
    array[0..16].copy_from_slice(&[
        0xaf, 0x3d, 0xc6, 0x0f, 0x83, 0x84, 0x72, 0x47, 0x8e, 0x79, 0x3d, 0x69, 0xd8, 0x47, 0x7d,
        0xe4,
    ]);
    array[16] = 1;
    array[32..40].copy_from_slice(&first.to_le_bytes());
    array[40..48].copy_from_slice(&last.to_le_bytes());
    for (unit, c) in name.encode_utf16().enumerate() {
        array[56 + 2 * unit..58 + 2 * unit].copy_from_slice(&c.to_le_bytes());
    }
    let array_lbas = (array.len() / SECTOR) as u64;
    for (my, alternate, entries) in [(1, lbas - 1, 2), (lbas - 1, 1, lbas - 1 - array_lbas)] {
        let mut h = vec![0u8; SECTOR];
        h[0..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        h[24..32].copy_from_slice(&my.to_le_bytes());
        h[32..40].copy_from_slice(&alternate.to_le_bytes());
        h[40..48].copy_from_slice(&(2 + array_lbas).to_le_bytes());
        h[48..56].copy_from_slice(&(lbas - 2 - array_lbas).to_le_bytes());
        h[72..80].copy_from_slice(&entries.to_le_bytes());
        h[80..84].copy_from_slice(&128u32.to_le_bytes());
        h[84..88].copy_from_slice(&128u32.to_le_bytes());
        h[88..92].copy_from_slice(&efi_crc32(&array).to_le_bytes());
        let crc = efi_crc32(&h[..92]);
        h[16..20].copy_from_slice(&crc.to_le_bytes());
        let at = my as usize * SECTOR;
        image[at..at + SECTOR].copy_from_slice(&h);
        let at = entries as usize * SECTOR;
        image[at..at + array.len()].copy_from_slice(&array);
    }
}

const UFS_FUNCTION: u8 = 4;
const READ_ONLY_FUNCTION: u8 = 5;

/// The interrupt of the function in slot `device` on bus 0 (the host
/// fakes' numbering for MSI-X entry 0).
fn irq_of(device: u8) -> u32 {
    0x1_0000 + (u32::from(device) << 3) * 0x800
}

/// A function with a UFS controller; `interrupt` gives it MSI-X, else it
/// has no interrupt at all.
pub(crate) fn add_function(
    device: u8,
    device_id: u16,
    fill: u8,
    interrupt: bool,
) -> Arc<Controller> {
    let base = 0x1000_0000 + u64::from(device) * 0x10_0000;
    pci::fake::add(pci::fake::Description {
        bus: 0,
        device,
        function: 0,
        vendor: 0x1b36,
        device_id,
        class: 0x010900,
        revision: 0,
        bars: [Some((base, 0x1000)), None, None, None, None, None],
        msix: usize::from(interrupt),
        msi: interrupt,
        intx: interrupt,
    });
    Controller::new(base, irq_of(device), fill)
}

/// A glue driver like the PCI one, whose variant does not say it may
/// write: the core's default.
struct ReadOnlyGlue;

struct ReadOnlyVariant;

impl VariantOps for ReadOnlyVariant {
    fn name(&self) -> &'static str {
        "read-only test"
    }
}

pub(crate) struct TestRegs(pub(crate) Arc<kernel::pci::DevresBar<0x100>>);

impl Regs for TestRegs {
    fn readl(&self, offset: usize) -> Result<u32> {
        use kernel::io::Io;
        let bar = self.0.try_access().ok_or(ENODEV)?;
        (&*bar).try_read32(offset)
    }

    fn writel(&self, value: u32, offset: usize) -> Result {
        use kernel::io::Io;
        let bar = self.0.try_access().ok_or(ENODEV)?;
        (&*bar).try_write32(value, offset)
    }
}

static READ_ONLY_HOST: SpinLock<Option<scsi::Host>> = SpinLock::new(None);

struct ReadOnlyData {
    hba: Arc<Hba>,
}

pci_device_table!(
    READ_ONLY_TABLE,
    <ReadOnlyGlue as pci::Driver>::IdInfo,
    [(DeviceId::from_id(Vendor::REDHAT, 0x00fe), ())]
);

impl pci::Driver for ReadOnlyGlue {
    type IdInfo = ();
    type Data<'bound> = ReadOnlyData;
    const ID_TABLE: pci::IdTable<()> = &READ_ONLY_TABLE;

    fn probe<'bound>(
        pdev: &'bound pci::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<ReadOnlyData, Error> + 'bound {
        kernel::init::pin_init_from_fn(move || {
            pdev.enable_device_mem()?;
            pdev.set_master();
            let bar = Arc::new(
                pdev.iomap_region_sized::<0x100>(0, c"ufs-ro")?
                    .into_devres()?,
            );
            let hba = Hba::new(
                pdev.as_ref(),
                "ufs-ro".into(),
                Arc::new(TestRegs(bar)),
                Arc::new(ReadOnlyVariant),
            )?;
            // This function has no interrupt: the driver polls.
            assert_eq!(
                pdev.alloc_irq_vectors(1, 1, IrqTypes::all()).err(),
                Some(ENOSPC)
            );
            hba.set_polled();
            hba.init()?;
            *READ_ONLY_HOST.lock() = Some(hba.add_scsi_host()?);
            Ok(ReadOnlyData { hba })
        })
    }

    fn unbind(_dev: &pci::Device<Core<'_>>, this: core::pin::Pin<&ReadOnlyData>) {
        drop(READ_ONLY_HOST.lock().take());
        let _ = this.hba.stop();
    }
}

static READ_ONLY_GLUE: pci::Adapter<ReadOnlyGlue> = pci::Adapter::new("ufs-ro");

#[test]
fn the_power_mode_is_negotiated_as_in_linux() {
    use crate::ufshcd::PaLayerAttr;
    use crate::ufshcd_pltfrm::{HostParams, negotiate_pwr_params};
    let host = HostParams::default();
    let device = |gear, lanes, pwr| PaLayerAttr {
        gear_rx: gear,
        gear_tx: gear,
        lane_rx: lanes,
        lane_tx: lanes,
        pwr_rx: pwr,
        pwr_tx: pwr,
        hs_rate: PA_HS_MODE_B,
    };
    // A device of HS-G4 on two lanes: the host's HS-G3.
    let agreed = negotiate_pwr_params(&host, &device(4, 2, FAST_MODE)).unwrap();
    assert_eq!(agreed, device(3, 2, FAST_MODE));
    assert!(agreed.is_hs());
    // A slower device on one lane sets gear and lanes.
    let agreed = negotiate_pwr_params(&host, &device(2, 1, FAST_MODE)).unwrap();
    assert_eq!(agreed, device(2, 1, FAST_MODE));
    // A device without high speed, for a host that wants it.
    assert_eq!(
        negotiate_pwr_params(&host, &device(4, 2, SLOW_MODE)),
        Err(ENOTSUPP)
    );
    // A host that wants PWM: SLOW at the lower of the PWM gears.
    let pwm = HostParams {
        desired_hs: false,
        ..host
    };
    let agreed = negotiate_pwr_params(&pwm, &device(3, 2, SLOW_MODE)).unwrap();
    assert_eq!(agreed, device(3, 2, SLOW_MODE));
    assert!(!agreed.is_hs());
    assert_eq!(
        negotiate_pwr_params(&pwm, &device(3, 2, FAST_MODE))
            .unwrap()
            .gear_rx,
        UFS_PWM_G4
    );
    assert_eq!(crate::ufshcd::bref_clk_from_hz(19_200_000), Some(0));
    assert_eq!(crate::ufshcd::bref_clk_from_hz(25_000_000), None);
}

#[test]
fn queries_and_luns_are_limited_and_mapped_as_in_linux() {
    assert!(query_allowed(UPIU_QUERY_OPCODE_READ_DESC, 0));
    assert!(query_allowed(UPIU_QUERY_OPCODE_READ_FLAG, 0x0e));
    assert!(query_allowed(
        UPIU_QUERY_OPCODE_SET_FLAG,
        QUERY_FLAG_IDN_FDEVICEINIT
    ));
    for (op, idn) in [
        (UPIU_QUERY_OPCODE_SET_FLAG, 0x0e),
        (UPIU_QUERY_OPCODE_CLEAR_FLAG, QUERY_FLAG_IDN_FDEVICEINIT),
        (UPIU_QUERY_OPCODE_TOGGLE_FLAG, 0x05),
        (UPIU_QUERY_OPCODE_WRITE_ATTR, 0x0a),
        (UPIU_QUERY_OPCODE_WRITE_DESC, 0x01),
    ] {
        assert!(!query_allowed(op, idn), "{op:#x} {idn:#x}");
    }
    assert_eq!(scsi_to_upiu_lun(3), 3);
    assert_eq!(scsi_to_upiu_lun(0xc150), 0xd0);
    assert_eq!(scsi_to_upiu_lun(0xc144), 0xc4);
}

/// Both controllers in one test: the simulated PCI functions are global,
/// and a bus offers every one of them to its drivers.
#[test]
fn a_controller_comes_up_and_its_disk_reads_and_writes() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let ufs = add_function(UFS_FUNCTION, 0x0013, 0, true);
    let read_only = add_function(READ_ONLY_FUNCTION, 0x00fe, 0x80, false);
    // A phone's disk: one partition, sectors 20..30, may be written.
    put_gpt(&mut read_only.image.lock(), 20, 29, "ufs-userdata");
    let bus: &'static pci::Bus = Box::leak(Box::new(pci::Bus::new()));
    static UFS_PCI: pci::Adapter<crate::ufshcd_pci::UfshcdPci> = pci::Adapter::new("ufshcd-pci");
    bus.register(&UFS_PCI);
    bus.register(&READ_ONLY_GLUE);
    bus.populate();
    let bound: Vec<_> = bus
        .devices()
        .into_iter()
        .filter_map(|(_, _, driver)| driver)
        .collect();
    assert!(
        bound.contains(&"ufshcd-pci") && bound.contains(&"ufs-ro"),
        "{bound:?}"
    );

    // Bring-up: NOP OUT, then fDeviceInit set and read until clear.
    let seen = ufs.seen.lock().clone();
    assert_eq!(seen[0], (UPIU_TRANSACTION_NOP_OUT, 0));
    assert_eq!(
        seen[1],
        (UPIU_TRANSACTION_QUERY_REQ, UPIU_QUERY_OPCODE_SET_FLAG)
    );
    let flag_reads = seen
        .iter()
        .filter(|s| **s == (UPIU_TRANSACTION_QUERY_REQ, UPIU_QUERY_OPCODE_READ_FLAG))
        .count();
    assert_eq!(flag_reads, 3, "read until the device cleared it");
    assert_eq!(reg(&ufs.region, REG_UTP_TRANSFER_REQ_LIST_RUN_STOP), 1);

    // Then the device descriptor (a Samsung device), the settings its
    // quirks ask for, and the change to the fastest mode both ends can
    // do. The simulated link answers 1 to every DME_GET: HS-G1 on one
    // lane, FAST both ways, rate B. The device's PA_TACTIVATE must be
    // longer than the host's 1 us: 2.
    assert!(seen.contains(&(UPIU_TRANSACTION_QUERY_REQ, UPIU_QUERY_OPCODE_READ_DESC)));
    let uic = ufs.uic.lock().clone();
    let at = |command: (u32, u32, u32)| {
        uic.iter()
            .position(|seen| *seen == command)
            .unwrap_or_else(|| panic!("{command:x?} not in {uic:x?}"))
    };
    let set = |attr: u32, value: u32| (UIC_CMD_DME_SET, uic_arg_mib(attr), value);
    let order = [
        (UIC_CMD_DME_LINK_STARTUP, 0, 0),
        (UIC_CMD_DME_PEER_SET, uic_arg_mib(PA_TACTIVATE), 2),
        set(PA_HIBERN8TIME, 2),
        set(PA_RXGEAR, 1),
        set(PA_ACTIVERXDATALANES, 1),
        set(PA_RXTERMINATION, 1),
        set(PA_TXGEAR, 1),
        set(PA_HSSERIES, PA_HS_MODE_B),
        set(PA_PWRMODEUSERDATA1, DL_TC0_REPLAY_TIMEOUT_VAL_DEFAULT),
        set(PA_PWRMODE, FAST_MODE << 4 | FAST_MODE),
    ]
    .map(at);
    assert!(order.is_sorted(), "{order:?} in {uic:x?}");
    let pwr_mode_changes = |uic: &[(u32, u32, u32)]| {
        uic.iter()
            .filter(|seen| seen.0 == UIC_CMD_DME_SET && seen.1 == uic_arg_mib(PA_PWRMODE))
            .count()
    };
    assert_eq!(pwr_mode_changes(&uic), 1);
    // No reference clock is known on PCI: bRefClkFreq is not looked at.
    assert!(!seen.contains(&(UPIU_TRANSACTION_QUERY_REQ, UPIU_QUERY_OPCODE_READ_ATTR)));

    // One disk per controller, told apart by their contents.
    let disks: Vec<_> = genhd::disks()
        .into_iter()
        .filter(|entry| entry.parent.is_none())
        .collect();
    assert_eq!(disks.len(), 2, "one disk per controller");
    let by_first_byte = |fill: u8| {
        let entry = disks
            .iter()
            .find(|entry| Disk::new(entry.device.clone()).read(0, 1).unwrap()[0] == fill)
            .expect("the disk is listed");
        (entry.name.clone(), Disk::new(entry.device.clone()))
    };

    // The QEMU controller's disk: readable and writable.
    let (name, disk) = by_first_byte(0);
    assert_eq!(disk.blocks(), SECTORS as u64);
    assert!(!disk.read_only());
    // 40 blocks of 4096 bytes: commands of at most 32 sectors.
    let data = disk.read(10, 40).unwrap();
    for (i, block) in data.chunks(BLOCK_SIZE).enumerate() {
        assert!(block.iter().all(|&b| b == 10 + i as u8), "block {i}");
    }
    let reads = ufs
        .seen
        .lock()
        .iter()
        .filter(|s| s.1 == opcode::READ_10)
        .count();
    assert!(reads >= 3, "{reads} READ(10)s");
    disk.write(3, vec![0xee; 2 * BLOCK_SIZE]).unwrap();
    assert!(
        ufs.image.lock()[3 * SECTOR..5 * SECTOR]
            .iter()
            .all(|&b| b == 0xee)
    );
    assert_eq!(disk.read(4, 1).unwrap(), vec![0xee; BLOCK_SIZE]);
    disk.flush().unwrap();
    assert!(
        ufs.seen
            .lock()
            .iter()
            .any(|s| s.1 == opcode::SYNCHRONIZE_CACHE)
    );

    // A read that never finishes is cleared from the list after its
    // timeout; the slot then works again.
    ufs.hang_reads.store(true, Ordering::Relaxed);
    assert!(disk.read(0, 1).is_err(), "a hung read fails");
    assert_eq!(
        reg(&ufs.region, REG_UTP_TRANSFER_REQ_DOOR_BELL),
        0,
        "the slot was cleared"
    );
    // The device was asked whether it held the read, then to abort it:
    // tag 0 is slot 1.
    assert_eq!(
        *ufs.tm_seen.lock(),
        [(UFS_QUERY_TASK, 1), (UFS_ABORT_TASK, 1)]
    );
    ufs.hang_reads.store(false, Ordering::Relaxed);
    assert_eq!(disk.read(4, 1).unwrap(), vec![0xee; BLOCK_SIZE]);

    // An abort the device refuses: the host is reset and restored (the
    // controller enabled again, the device greeted again with NOP OUT
    // and fDeviceInit), and the disk reads again afterwards.
    let enables = ufs.enables.load(Ordering::Relaxed);
    let nops = |seen: &[(u8, u8)]| {
        seen.iter()
            .filter(|&&(code, _)| code == UPIU_TRANSACTION_NOP_OUT)
            .count()
    };
    let nops_before = nops(&ufs.seen.lock());
    ufs.tm_seen.lock().clear();
    ufs.refuse_abort.store(true, Ordering::Relaxed);
    ufs.hang_reads.store(true, Ordering::Relaxed);
    assert!(disk.read(0, 1).is_err(), "a hung read fails");
    assert_eq!(
        *ufs.tm_seen.lock(),
        [(UFS_QUERY_TASK, 1), (UFS_ABORT_TASK, 1)]
    );
    assert_eq!(
        ufs.enables.load(Ordering::Relaxed),
        enables + 1,
        "one host reset"
    );
    assert_eq!(
        pwr_mode_changes(&ufs.uic.lock()),
        2,
        "the link went back to high speed"
    );
    assert!(
        nops(&ufs.seen.lock()) > nops_before,
        "the device was greeted again"
    );
    assert_eq!(reg(&ufs.region, REG_UTP_TRANSFER_REQ_LIST_RUN_STOP), 1);
    ufs.refuse_abort.store(false, Ordering::Relaxed);
    ufs.hang_reads.store(false, Ordering::Relaxed);
    assert_eq!(disk.read(5, 1).unwrap(), vec![5; BLOCK_SIZE]);

    // The read-only controller, which has no interrupt: its commands
    // finish by polling; its disk refuses writes, and no command that
    // writes reached the device.
    let (ro_name, ro) = by_first_byte(0x80);
    assert!(ro.read_only());
    assert_eq!(ro.read(10, 1).unwrap(), vec![0x8a; BLOCK_SIZE]);
    assert_eq!(
        ro.write(10, vec![0; BLOCK_SIZE]),
        Err(kestrel_vfs::Errno::EROFS)
    );
    let seen = read_only.seen.lock().clone();
    assert!(
        seen.iter()
            .all(|&(code, op)| code != UPIU_TRANSACTION_COMMAND
                || scsi::allowed_on_read_only(&[op, 0x10])),
        "{seen:x?}"
    );

    // Its partition opened for writes: written there and nowhere else.
    let before = read_only.image.lock().clone();
    let userdata = scsi::sd::allow_partition_writes("ufs-userdata").unwrap();
    assert_eq!(userdata, alloc::format!("{ro_name}1"));
    let part = Disk::new(genhd::find(&userdata).unwrap().device);
    assert!(!part.read_only() && ro.read_only());
    part.write(9, vec![0x77; BLOCK_SIZE]).unwrap();
    part.flush().unwrap();
    assert_eq!(ro.read(29, 1).unwrap(), vec![0x77; BLOCK_SIZE]);
    assert!(part.write(10, vec![0; BLOCK_SIZE]).is_err(), "past its end");
    assert_eq!(
        ro.write(30, vec![0; BLOCK_SIZE]),
        Err(kestrel_vfs::Errno::EROFS)
    );
    let image = read_only.image.lock().clone();
    assert_eq!(image[..29 * SECTOR], before[..29 * SECTOR]);
    assert_eq!(image[30 * SECTOR..], before[30 * SECTOR..]);
    let commands: Vec<u8> = read_only
        .seen
        .lock()
        .iter()
        .filter(|&&(code, op)| {
            code == UPIU_TRANSACTION_COMMAND && !scsi::allowed_on_read_only(&[op, 0x10])
        })
        .map(|&(_, op)| op)
        .collect();
    assert_eq!(commands, [opcode::WRITE_10, opcode::SYNCHRONIZE_CACHE]);

    // Unbinding takes the disks away and stops the controllers.
    bus.unregister("ufshcd-pci");
    bus.unregister("ufs-ro");
    assert!(genhd::find(&name).is_none() && genhd::find(&ro_name).is_none());
    assert_eq!(reg(&ufs.region, REG_CONTROLLER_ENABLE), 0);
    assert_eq!(reg(&read_only.region, REG_CONTROLLER_ENABLE), 0);
    assert!(
        disk.read(0, 1).is_err(),
        "a disk still held fails once its host is gone"
    );
}

mod qcom;
