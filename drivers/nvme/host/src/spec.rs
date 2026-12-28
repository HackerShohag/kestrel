// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2011-2014, Intel Corporation.

// Translated in part from Linux 7.3.5's include/linux/nvme.h
// (GPL-2.0-only).

//! Definitions for the NVM Express interface.

use kernel::error::Error;
use kernel::error::code::{EILSEQ, EIO, ENODATA, ENOLINK, ENOSPC, EOPNOTSUPP, EREMOTEIO};

/// The page size the driver tells the controller (`NVME_CTRL_PAGE_SIZE`).
pub const CTRL_PAGE_SIZE: usize = 4096;
/// Its shift (`NVME_CTRL_PAGE_SHIFT`).
pub const CTRL_PAGE_SHIFT: u32 = 12;

/// Offsets of the controller's registers in BAR 0.
pub mod reg {
    /// Controller Capabilities.
    pub const CAP: usize = 0x00;
    /// Version.
    pub const VS: usize = 0x08;
    /// Controller Configuration.
    pub const CC: usize = 0x14;
    /// Controller Status.
    pub const CSTS: usize = 0x1c;
    /// Admin Queue Attributes.
    pub const AQA: usize = 0x24;
    /// Admin Submission Queue Base Address.
    pub const ASQ: usize = 0x28;
    /// Admin Completion Queue Base Address.
    pub const ACQ: usize = 0x30;
    /// Controller Ready Timeouts.
    pub const CRTO: usize = 0x68;
    /// Submission Queue 0 Tail Doorbell.
    pub const DBS: usize = 0x1000;
}

/// Fields of the Controller Capabilities.
pub mod cap {
    /// The command sets named one by one (`NVME_CAP_CSS_CSI`).
    pub const CSS_CSI: u64 = 1 << 6;
    /// Ready with the media ready is supported (`NVME_CAP_CRMS_CRWMS`).
    pub const CRMS_CRWMS: u64 = 1 << 59;

    /// The most entries of a queue, less one.
    pub fn mqes(cap: u64) -> u32 {
        (cap & 0xffff) as u32
    }
    /// How long to wait for the controller, in half seconds.
    pub fn timeout(cap: u64) -> u32 {
        (cap >> 24 & 0xff) as u32
    }
    /// How far the doorbells are apart, as a shift of 4 bytes.
    pub fn stride(cap: u64) -> u32 {
        (cap >> 32 & 0xf) as u32
    }
    /// The command sets supported.
    pub fn css(cap: u64) -> u64 {
        cap >> 37 & 0xff
    }
    /// The smallest page size, as a shift of 4 KiB.
    pub fn mpsmin(cap: u64) -> u32 {
        (cap >> 48 & 0xf) as u32
    }
}

/// Fields of the Controller Configuration.
pub mod cc {
    pub const ENABLE: u32 = 1 << 0;
    pub const CSS_NVM: u32 = 0 << 4;
    pub const CSS_CSI: u32 = 6 << 4;
    pub const MPS_SHIFT: u32 = 7;
    pub const SHN_MASK: u32 = 3 << 14;
    pub const SHN_NORMAL: u32 = 1 << 14;
    /// Submission queue entries of 64 bytes.
    pub const IOSQES: u32 = 6 << 16;
    /// Completion queue entries of 16 bytes.
    pub const IOCQES: u32 = 4 << 20;
}

/// Fields of the Controller Status.
pub mod csts {
    pub const RDY: u32 = 1 << 0;
    pub const SHST_CMPLT: u32 = 2 << 2;
    pub const SHST_MASK: u32 = 3 << 2;
}

/// A version as the register has it (`NVME_VS`).
pub const fn vs(major: u32, minor: u32, tertiary: u32) -> u32 {
    major << 16 | minor << 8 | tertiary
}

/// Opcodes of admin commands.
pub mod admin_op {
    pub const DELETE_SQ: u8 = 0x00;
    pub const CREATE_SQ: u8 = 0x01;
    pub const GET_LOG_PAGE: u8 = 0x02;
    pub const DELETE_CQ: u8 = 0x04;
    pub const CREATE_CQ: u8 = 0x05;
    pub const IDENTIFY: u8 = 0x06;
    pub const SET_FEATURES: u8 = 0x09;
    pub const ASYNC_EVENT: u8 = 0x0c;
    pub const DBBUF: u8 = 0x7c;
}

/// Opcodes of the commands of the NVM command set.
pub mod nvm_op {
    pub const FLUSH: u8 = 0x00;
    pub const WRITE: u8 = 0x01;
    pub const READ: u8 = 0x02;
    pub const WRITE_ZEROES: u8 = 0x08;
    pub const DSM: u8 = 0x09;
}

/// What Identify gives (`NVME_ID_CNS_*`).
pub mod cns {
    pub const NS: u8 = 0x00;
    pub const CTRL: u8 = 0x01;
    pub const NS_ACTIVE_LIST: u8 = 0x02;
    pub const NS_DESC_LIST: u8 = 0x03;
    pub const CS_CTRL: u8 = 0x06;
}

/// Features (`NVME_FEAT_*`).
pub mod feature {
    pub const NUM_QUEUES: u32 = 0x07;
    pub const ASYNC_EVENT: u32 = 0x0b;
}

/// The log of changed namespaces (`NVME_LOG_CHANGED_NS`).
pub const LOG_CHANGED_NS: u8 = 0x04;
/// Every namespace (`NVME_NSID_ALL`).
pub const NSID_ALL: u32 = 0xffff_ffff;

/// Asynchronous events: their type is in bits 0 to 2 of the result, what
/// happened in bits 8 to 15.
pub mod aer {
    pub const ERROR: u32 = 0;
    pub const SMART: u32 = 1;
    pub const NOTICE: u32 = 2;
    pub const NOTICE_NS_CHANGED: u32 = 0x00;
    /// Asks for notices of changed namespaces (`NVME_AEN_CFG_NS_ATTR`).
    pub const CFG_NS_ATTR: u32 = 1 << 8;
}

/// Flags of the commands that make queues.
pub mod queue_flag {
    pub const PHYS_CONTIG: u16 = 1 << 0;
    pub const CQ_IRQ_ENABLED: u16 = 1 << 1;
    pub const SQ_PRIO_MEDIUM: u16 = 2 << 1;
}

/// The data pointer is a scatter gather list (`NVME_CMD_SGL_METABUF`).
const CMD_SGL_METABUF: u8 = 1 << 6;
/// Deallocate (`NVME_DSMGMT_AD`).
pub const DSMGMT_AD: u32 = 1 << 2;
/// Deallocate what is zeroed (`NVME_WZ_DEAC`).
pub const WZ_DEAC: u16 = 1 << 9;
/// `struct nvme_dsm_range`: attributes, blocks, first block.
pub const DSM_RANGE_LEN: usize = 16;

/// A command, 64 bytes, little-endian (`struct nvme_command`).
#[derive(Clone, Copy)]
pub struct Command(pub [u8; 64]);

impl Command {
    /// The command `opcode` for namespace `nsid`, or 0.
    pub fn new(opcode: u8, nsid: u32) -> Command {
        let mut command = Command([0; 64]);
        command.0[0] = opcode;
        command.set32(4, nsid);
        command
    }

    /// Its opcode.
    pub fn opcode(&self) -> u8 {
        self.0[0]
    }

    fn set16(&mut self, at: usize, value: u16) {
        self.0[at..at + 2].copy_from_slice(&value.to_le_bytes());
    }

    fn set32(&mut self, at: usize, value: u32) {
        self.0[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }

    fn set64(&mut self, at: usize, value: u64) {
        self.0[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }

    /// The identifier its completion will have.
    pub fn set_id(&mut self, id: u16) {
        self.set16(2, id);
    }

    /// The data as one or two pages, or a page and a list of the others.
    pub fn set_prps(&mut self, prp1: u64, prp2: u64) {
        self.set64(24, prp1);
        self.set64(32, prp2);
    }

    /// The data as one piece (`NVME_SGL_FMT_DATA_DESC`).
    pub fn set_sgl(&mut self, address: u64, len: u32) {
        self.0[1] = CMD_SGL_METABUF;
        self.set64(24, address);
        self.set32(32, len);
        self.0[39] = 0x00 << 4;
    }

    /// `nvme_identify`: `cns` of namespace `nsid`, for command set `csi`.
    pub fn identify(cns: u8, nsid: u32, csi: u8) -> Command {
        let mut command = Command::new(admin_op::IDENTIFY, nsid);
        command.0[40] = cns;
        command.0[47] = csi;
        command
    }

    /// `nvme_features`, without data.
    pub fn set_features(feature: u32, value: u32) -> Command {
        let mut command = Command::new(admin_op::SET_FEATURES, 0);
        command.set32(40, feature);
        command.set32(44, value);
        command
    }

    /// `nvme_get_log`: the first `len` bytes of `page`.
    pub fn get_log_page(page: u8, nsid: u32, len: usize) -> Command {
        let dwords = (len / 4 - 1) as u32;
        let mut command = Command::new(admin_op::GET_LOG_PAGE, nsid);
        command.0[40] = page;
        command.set16(42, dwords as u16);
        command.set16(44, (dwords >> 16) as u16);
        command
    }

    /// `adapter_alloc_cq`.
    pub fn create_cq(qid: u16, depth: u16, address: u64, vector: u16) -> Command {
        let mut command = Command::new(admin_op::CREATE_CQ, 0);
        command.set64(24, address);
        command.set16(40, qid);
        command.set16(42, depth - 1);
        command.set16(44, queue_flag::PHYS_CONTIG | queue_flag::CQ_IRQ_ENABLED);
        command.set16(46, vector);
        command
    }

    /// `adapter_alloc_sq`, whose completions go to completion queue `qid`.
    pub fn create_sq(qid: u16, depth: u16, address: u64, flags: u16) -> Command {
        let mut command = Command::new(admin_op::CREATE_SQ, 0);
        command.set64(24, address);
        command.set16(40, qid);
        command.set16(42, depth - 1);
        command.set16(44, queue_flag::PHYS_CONTIG | flags);
        command.set16(46, qid);
        command
    }

    /// `adapter_delete_queue`.
    pub fn delete_queue(opcode: u8, qid: u16) -> Command {
        let mut command = Command::new(opcode, 0);
        command.set16(40, qid);
        command
    }

    /// `nvme_setup_rw`: `blocks` blocks from `lba` on.
    pub fn rw(opcode: u8, nsid: u32, lba: u64, blocks: u32) -> Command {
        let mut command = Command::new(opcode, nsid);
        command.set64(40, lba);
        command.set16(48, (blocks - 1) as u16);
        command
    }

    /// `nvme_setup_write_zeroes`.
    pub fn write_zeroes(nsid: u32, lba: u64, blocks: u32, control: u16) -> Command {
        let mut command = Command::rw(nvm_op::WRITE_ZEROES, nsid, lba, blocks);
        command.set16(50, control);
        command
    }

    /// `nvme_setup_discard`, with one range as data.
    pub fn deallocate(nsid: u32) -> Command {
        let mut command = Command::new(nvm_op::DSM, nsid);
        command.set32(44, DSMGMT_AD);
        command
    }
}

/// A completion (`struct nvme_completion`).
#[derive(Clone, Copy, Debug)]
pub struct Completion {
    /// What the command answers with.
    pub result: u32,
    /// The command's identifier.
    pub id: u16,
    /// How it went.
    pub status: Status,
}

/// The size of a completion.
pub const CQE_LEN: usize = 16;
/// The size of a command.
pub const SQE_LEN: usize = 64;

impl Completion {
    /// The completion in the bytes the controller wrote.
    pub fn parse(bytes: &[u8; CQE_LEN]) -> Completion {
        Completion {
            result: le32(bytes, 0),
            id: le16(bytes, 12),
            // Without the phase.
            status: Status(le16(bytes, 14) >> 1),
        }
    }
}

/// The status of a completed command: its code and type, and flags.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status(pub u16);

impl Status {
    pub const SUCCESS: Status = Status(0);
    /// Do Not Retry (`NVME_STATUS_DNR`).
    pub const DNR: u16 = 0x4000;
    const SCT_SC_MASK: u16 = 0x07ff;

    /// Whether the command was carried out.
    pub fn is_ok(self) -> bool {
        self.0 & Status::SCT_SC_MASK == 0
    }

    /// Whether it may work when it is tried again.
    pub fn may_retry(self) -> bool {
        self.0 & Status::DNR == 0
    }

    /// `nvme_error_status`, with `blk_status_to_errno`.
    pub fn error(self) -> Error {
        match self.0 & Status::SCT_SC_MASK {
            // Capacity exceeded.
            0x81 => ENOSPC,
            // LBA out of range, command interrupted, namespace not ready.
            0x80 | 0x21 | 0x82 => EREMOTEIO,
            // Bad attributes, invalid opcode, field or namespace.
            0x180 | 0x01 | 0x02 | 0x0b => EOPNOTSUPP,
            // Write fault, read error, unwritten block, access denied,
            // read only, compare failed.
            0x280 | 0x281 | 0x287 | 0x286 | 0x182 | 0x285 => ENODATA,
            // Guard, application tag, reference tag, invalid protection.
            0x282 | 0x283 | 0x284 | 0x181 => EILSEQ,
            // Host path error.
            0x370 => ENOLINK,
            _ => EIO,
        }
    }
}

/// The little-endian number at `at`.
pub fn le16(bytes: &[u8], at: usize) -> u16 {
    u16::from(bytes[at]) | u16::from(bytes[at + 1]) << 8
}

/// The little-endian number at `at`.
pub fn le32(bytes: &[u8], at: usize) -> u32 {
    u32::from(le16(bytes, at)) | u32::from(le16(bytes, at + 2)) << 16
}

/// The little-endian number at `at`.
pub fn le64(bytes: &[u8], at: usize) -> u64 {
    u64::from(le32(bytes, at)) | u64::from(le32(bytes, at + 4)) << 32
}

/// How long the data of Identify is.
pub const IDENTIFY_LEN: usize = 4096;

/// What the driver uses of `struct nvme_id_ctrl`.
#[derive(Clone, Debug, Default)]
pub struct IdCtrl {
    /// The largest transfer as a power of two of the smallest page, or 0.
    pub mdts: u8,
    /// Asynchronous events it can tell of.
    pub oaes: u32,
    /// How long a shutdown takes, in microseconds.
    pub rtd3e: u32,
    /// Optional admin commands.
    pub oacs: u16,
    /// How many namespaces there can be.
    pub nn: u32,
    /// Optional commands of the NVM command set.
    pub oncs: u16,
    /// Whether it has a volatile write cache.
    pub vwc: u8,
    /// Scatter gather lists.
    pub sgls: u32,
}

impl IdCtrl {
    /// `oacs`: shadow doorbells (`NVME_CTRL_OACS_DBBUF_SUPP`).
    pub const OACS_DBBUF: u16 = 1 << 8;
    /// `oncs`: dataset management.
    pub const ONCS_DSM: u16 = 1 << 2;
    /// `oncs`: write zeroes.
    pub const ONCS_WRITE_ZEROES: u16 = 1 << 3;
    /// `vwc`: there is one.
    pub const VWC_PRESENT: u8 = 1 << 0;

    /// From the data of Identify.
    pub fn parse(data: &[u8]) -> IdCtrl {
        IdCtrl {
            mdts: data[77],
            rtd3e: le32(data, 88),
            oaes: le32(data, 92),
            oacs: le16(data, 256),
            nn: le32(data, 516),
            oncs: le16(data, 520),
            vwc: data[525],
            sgls: le32(data, 536),
        }
    }

    /// `nvme_ctrl_sgl_supported`: byte or dword aligned lists.
    pub fn has_sgls(&self) -> bool {
        matches!(self.sgls & 3, 1 | 2)
    }
}

/// What the driver uses of `struct nvme_id_ns`.
#[derive(Clone, Debug, Default)]
pub struct IdNs {
    /// Size in blocks.
    pub nsze: u64,
    /// Capacity in blocks: 0 if there is no such namespace.
    pub ncap: u64,
    /// What reads of deallocated blocks give.
    pub dlfeat: u8,
    /// Features.
    pub nsfeat: u8,
    /// Preferred write granularity, less one.
    pub npwg: u16,
    /// Preferred deallocate granularity and alignment, less one.
    pub npdg: u16,
    pub npda: u16,
    /// Atomic write unit, less one, over a power failure.
    pub nawupf: u16,
    /// Attributes.
    pub nsattr: u8,
    /// Metadata bytes per block in the format in use.
    pub metadata: u16,
    /// Its block size as a power of two.
    pub block_shift: u8,
}

impl IdNs {
    /// From the data of Identify.
    pub fn parse(data: &[u8]) -> IdNs {
        // `nvme_lbaf_index`.
        let flbas = data[26];
        let format = 128 + 4 * usize::from(flbas & 0xf | (flbas & 0x60) >> 1);
        IdNs {
            nsze: le64(data, 0),
            ncap: le64(data, 8),
            nsfeat: data[24],
            dlfeat: data[33],
            nawupf: le16(data, 36),
            npwg: le16(data, 64),
            npdg: le16(data, 68),
            npda: le16(data, 70),
            nsattr: data[99],
            metadata: le16(data, format),
            block_shift: data[format + 2],
        }
    }

    /// Whether the namespace is write protected (`NVME_NS_ATTR_RO`).
    pub fn is_read_only(&self) -> bool {
        self.nsattr & 1 != 0
    }

    /// Whether deallocated blocks read as zeroes, and zeroing may
    /// deallocate.
    pub fn zeroing_may_deallocate(&self) -> bool {
        self.dlfeat & 0x7 == 0x1 && self.dlfeat & (1 << 3) != 0
    }
}
