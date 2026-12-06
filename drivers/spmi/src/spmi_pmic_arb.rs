// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2012-2015, 2017, 2021, The Linux Foundation. All rights reserved.

// Translated from Linux 7.3.5's drivers/spmi/spmi-pmic-arb.c (GPL-2.0),
// onto kestrel-rfl.

//! Qualcomm's SPMI PMIC arbiter: the SPMI controller of Snapdragon chips,
//! and the interrupt controller of the PMICs' peripherals.
//!
//! The arbiter gives each execution environment (EE: the application
//! processor, the modem, ...) its own channels. A peripheral of a PMIC
//! (PPID: slave ID and peripheral number) is reached through the channel
//! the arbiter assigned to it (APID), found in a mapping table: an
//! observer channel to read it, a read/write channel to write it, and
//! only if this EE owns it. A transaction is a command word written to
//! the channel's command register, then a wait for its status register
//! to say it is done; up to 8 bytes go through its data registers.
//!
//! The PMICs' interrupts arrive on one interrupt of the GIC
//! (`periph_irq`). Its handler finds the pending channels in the
//! accumulated status registers and each channel's pending interrupts in
//! its status register, and hands them to the arbiter's interrupt domain,
//! whose numbers encode slave, peripheral, interrupt and channel. Masking,
//! acknowledging and setting the trigger of an interrupt are register
//! writes in the peripheral itself, over SPMI.
//!
//! Differences from Linux: arbiter versions 2, 3 and 5 (the SDM845's) are
//! supported; version 1 (no observer channels) and versions 7 and later
//! (several buses per arbiter, `qcom,x1e80100-spmi-pmic-arb`) are refused
//! with a message. So the arbiter has one bus and Linux's two structures
//! (`spmi_pmic_arb` and `spmi_pmic_arb_bus`) are one here. Wake-up
//! interrupts (`irq_set_wake`) and reading an interrupt's line level
//! (`irq_get_irqchip_state`) are not provided: Kestrel has no suspend and
//! nothing that asks. The channel tables have their own lock, taken
//! briefly, where Linux updates them unlocked while looking up a channel.

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

use kernel::device::Core;
use kernel::devres::Devres;
use kernel::io::Io;
use kernel::io::mem::IoMem;
use kernel::irq::domain::{
    self, IRQ_TYPE_EDGE_FALLING, IRQ_TYPE_EDGE_RISING, IRQ_TYPE_LEVEL_HIGH, IRQ_TYPE_LEVEL_LOW,
    IrqChip, IrqDomain, Xlate,
};
use kernel::irq::{self, IrqReturn};
use kernel::of;
use kernel::platform;
use kernel::prelude::*;
use kernel::spmi::{
    self, ControllerOps, SPMI_CMD_EXT_READL, SPMI_CMD_EXT_WRITEL, SPMI_CMD_RESET, SPMI_CMD_WAKEUP,
};
use kernel::sync::SpinLock;
use kernel::time::Delta;
use kernel::time::delay::udelay;

// PMIC Arbiter configuration registers.
const PMIC_ARB_VERSION: usize = 0x0000;
const PMIC_ARB_VERSION_V2_MIN: u32 = 0x2001_0000;
const PMIC_ARB_VERSION_V3_MIN: u32 = 0x3000_0000;
const PMIC_ARB_VERSION_V5_MIN: u32 = 0x5000_0000;
const PMIC_ARB_VERSION_V7_MIN: u32 = 0x7000_0000;
const PMIC_ARB_FEATURES: usize = 0x0004;
const PMIC_ARB_FEATURES_PERIPH_MASK: u32 = 0x7ff;

// PMIC Arbiter channel registers offsets.
const PMIC_ARB_CMD: usize = 0x00;
const PMIC_ARB_STATUS: usize = 0x08;
const PMIC_ARB_WDATA0: usize = 0x10;
const PMIC_ARB_WDATA1: usize = 0x14;
const PMIC_ARB_RDATA0: usize = 0x18;
const PMIC_ARB_RDATA1: usize = 0x1c;

const PMIC_ARB_MAX_PPID: usize = 1 << 13;
const PMIC_ARB_APID_VALID: u16 = 1 << 15;
const PMIC_ARB_CHAN_IS_IRQ_OWNER_MASK: u32 = 1 << 24;
const INVALID_EE: u8 = 0xff;

/// Ownership table: the EE that owns a channel.
fn spmi_ownership_periph2owner(x: u32) -> u8 {
    (x & 0x7) as u8
}

// Command opcodes.
const PMIC_ARB_OP_EXT_WRITEL: u8 = 0;
const PMIC_ARB_OP_EXT_READL: u8 = 1;
const PMIC_ARB_OP_EXT_WRITE: u8 = 2;
const PMIC_ARB_OP_EXT_READ: u8 = 13;
const PMIC_ARB_OP_WRITE: u8 = 14;
const PMIC_ARB_OP_READ: u8 = 15;
const PMIC_ARB_OP_ZERO_WRITE: u8 = 16;

/// The maximum number of supported PMIC peripherals.
const PMIC_ARB_MAX_PERIPHS: usize = 512;
const PMIC_ARB_TIMEOUT_US: u32 = 1000;
const PMIC_ARB_MAX_TRANS_BYTES: usize = 8;
const PMIC_ARB_PPID_MASK: u32 = 0xfff;

/// Interrupt enable bit.
const SPMI_PIC_ACC_ENABLE_BIT: u32 = 1 << 0;

// An interrupt's number: slave, peripheral, interrupt and channel.
const HWIRQ_SID_SHIFT: u32 = 24;
const HWIRQ_SID_MAX: u32 = 0x1f;
const HWIRQ_PID_SHIFT: u32 = 16;
const HWIRQ_PID_MAX: u32 = 0xff;
const HWIRQ_IRQID_SHIFT: u32 = 13;
const HWIRQ_IRQID_MAX: u32 = 0x7;
const HWIRQ_APID_MAX: u32 = 0x1fff;

fn spec_to_hwirq(slave_id: u32, periph_id: u32, irq_id: u32, apid: u32) -> u32 {
    (slave_id & HWIRQ_SID_MAX) << HWIRQ_SID_SHIFT
        | (periph_id & HWIRQ_PID_MAX) << HWIRQ_PID_SHIFT
        | (irq_id & HWIRQ_IRQID_MAX) << HWIRQ_IRQID_SHIFT
        | (apid & HWIRQ_APID_MAX)
}

fn hwirq_to_sid(hwirq: u32) -> u8 {
    ((hwirq >> HWIRQ_SID_SHIFT) & HWIRQ_SID_MAX) as u8
}

fn hwirq_to_per(hwirq: u32) -> u8 {
    ((hwirq >> HWIRQ_PID_SHIFT) & HWIRQ_PID_MAX) as u8
}

fn hwirq_to_irq(hwirq: u32) -> u8 {
    ((hwirq >> HWIRQ_IRQID_SHIFT) & HWIRQ_IRQID_MAX) as u8
}

fn hwirq_to_apid(hwirq: u32) -> u16 {
    (hwirq & HWIRQ_APID_MAX) as u16
}

// The interrupt registers of a PMIC peripheral.
const QPNPINT_REG_SET_TYPE: u16 = 0x11;
const QPNPINT_REG_LATCHED_CLR: u16 = 0x14;
const QPNPINT_REG_EN_SET: u16 = 0x15;
const QPNPINT_REG_EN_CLR: u16 = 0x16;

/// Which channel of a peripheral a transaction uses.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Channel {
    Rw,
    Obs,
}

/// A channel's peripheral and the EEs that own it.
#[derive(Clone, Copy, Default)]
struct ApidData {
    ppid: u16,
    write_ee: u8,
    irq_ee: u8,
}

/// The supported versions, Linux's `pmic_arb_ver_ops` tables.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Version {
    V2,
    V3,
    V5,
}

/// The register ranges: `core`, `obsrvr` (Linux's `rd_base`), `chnls`
/// (`wr_base`), `intr` and `cnfg`.
#[derive(Clone, Copy)]
enum Range {
    Core,
    Rd,
    Wr,
    Intr,
    Cnfg,
}

/// A register: its range and offset.
type Reg = (Range, usize);

impl Version {
    fn ver_str(self) -> &'static str {
        match self {
            Version::V2 => "v2",
            Version::V3 => "v3",
            Version::V5 => "v5",
        }
    }

    /// The accumulated interrupt status of channels `32 * n` to
    /// `32 * n + 31` for EE `m`.
    fn owner_acc_status(self, m: u8, n: u16) -> Reg {
        let (m, n) = (usize::from(m), usize::from(n));
        match self {
            Version::V2 => (Range::Intr, 0x100000 + 0x1000 * m + 0x4 * n),
            Version::V3 => (Range::Intr, 0x200000 + 0x1000 * m + 0x4 * n),
            Version::V5 => (Range::Intr, 0x10000 * m + 0x4 * n),
        }
    }

    fn acc_enable(self, n: u16) -> Reg {
        let n = usize::from(n);
        match self {
            Version::V2 | Version::V3 => (Range::Intr, 0x1000 * n),
            Version::V5 => (Range::Wr, 0x100 + 0x10000 * n),
        }
    }

    fn irq_status(self, n: u16) -> Reg {
        let n = usize::from(n);
        match self {
            Version::V2 | Version::V3 => (Range::Intr, 0x4 + 0x1000 * n),
            Version::V5 => (Range::Wr, 0x104 + 0x10000 * n),
        }
    }

    fn irq_clear(self, n: u16) -> Reg {
        let n = usize::from(n);
        match self {
            Version::V2 | Version::V3 => (Range::Intr, 0x8 + 0x1000 * n),
            Version::V5 => (Range::Wr, 0x108 + 0x10000 * n),
        }
    }

    /// Where channel `n`'s peripheral is in `core`.
    fn apid_map_offset(self, n: u16) -> usize {
        let n = usize::from(n);
        match self {
            Version::V2 | Version::V3 => 0x800 + 0x4 * n,
            Version::V5 => 0x900 + 0x4 * n,
        }
    }

    /// Channel `n`'s owner.
    fn apid_owner(self, n: u16) -> Reg {
        (Range::Cnfg, 0x700 + 0x4 * usize::from(n))
    }
}

/// The command word, `pmic_arb_fmt_cmd_v2`: the peripheral is implied by
/// the channel.
fn pmic_arb_fmt_cmd_v2(opc: u8, _sid: u8, addr: u16, bc: u8) -> u32 {
    u32::from(opc) << 27 | (u32::from(addr) & 0xff) << 4 | u32::from(bc) & 0x7
}

/// The channel tables.
struct Apids {
    /// The channel of each peripheral, with [`PMIC_ARB_APID_VALID`].
    ppid_to_apid: Vec<u16>,
    apid_data: Vec<ApidData>,
    last_apid: u16,
    /// The channels with a mapped interrupt are between these.
    min_apid: u16,
    max_apid: u16,
}

/// A PMIC arbiter, Linux's `spmi_pmic_arb` and its one bus.
pub struct PmicArb {
    /// The device's name, for messages.
    name: CString,
    ver: Version,
    ee: u8,
    max_periphs: usize,
    core_size: usize,
    core: Devres<IoMem<'static>>,
    rd_base: Devres<IoMem<'static>>,
    wr_base: Devres<IoMem<'static>>,
    intr: Devres<IoMem<'static>>,
    cnfg: Devres<IoMem<'static>>,
    /// One transaction at a time.
    lock: SpinLock<()>,
    apids: SpinLock<Apids>,
    /// The interrupt domain, which holds the arbiter as its chip.
    domain: SpinLock<Option<Weak<IrqDomain>>>,
}

impl PmicArb {
    fn range(&self, range: Range) -> &Devres<IoMem<'static>> {
        match range {
            Range::Core => &self.core,
            Range::Rd => &self.rd_base,
            Range::Wr => &self.wr_base,
            Range::Intr => &self.intr,
            Range::Cnfg => &self.cnfg,
        }
    }

    /// Read a register; `EINVAL` outside its range, `ENXIO` once the
    /// device is gone.
    fn readl(&self, (range, offset): Reg) -> Result<u32> {
        let regs = self.range(range).try_access().ok_or(ENXIO)?;
        (&*regs).try_read32(offset)
    }

    fn writel(&self, value: u32, (range, offset): Reg) -> Result {
        let regs = self.range(range).try_access().ok_or(ENXIO)?;
        (&*regs).try_write32(value, offset)
    }

    /// Read 1 to 4 bytes of a data register into `buf`,
    /// `pmic_arb_read_data`.
    fn read_data(&self, buf: &mut [u8], reg: usize) -> Result {
        let data = self.readl((Range::Rd, reg))?.to_le_bytes();
        let len = buf.len().min(4);
        buf[..len].copy_from_slice(&data[..len]);
        Ok(())
    }

    /// Write 1 to 4 bytes of `buf` to a data register,
    /// `pmic_arb_write_data`.
    fn write_data(&self, buf: &[u8], reg: usize) -> Result {
        let mut data = [0; 4];
        let len = buf.len().min(4);
        data[..len].copy_from_slice(&buf[..len]);
        self.writel(u32::from_le_bytes(data), (Range::Wr, reg))
    }

    /// `pmic_arb_check_chnl_status_v1`: `None` while not done.
    fn check_chnl_status(&self, status: u32, sid: u8, addr: u16, offset: usize) -> Option<Result> {
        if status & 1 << 0 == 0 {
            return None;
        }
        let name = &self.name;
        Some(if status & 1 << 1 != 0 {
            pr_err!(
                "{name}: {sid:#x} {addr:#x}: transaction failed ({status:#x}) reg: {offset:#x}\n"
            );
            Err(EIO)
        } else if status & 1 << 2 != 0 {
            pr_err!("{name}: {sid:#x} {addr:#x}: transaction denied ({status:#x})\n");
            Err(EPERM)
        } else if status & 1 << 3 != 0 {
            pr_err!("{name}: {sid:#x} {addr:#x}: transaction dropped ({status:#x})\n");
            Err(EIO)
        } else {
            Ok(())
        })
    }

    /// Wait for the transaction on the channel at `offset` of `range` to
    /// end, `pmic_arb_wait_for_done`.
    fn wait_for_done(&self, range: Range, offset: usize, sid: u8, addr: u16) -> Result {
        let offset = offset + PMIC_ARB_STATUS;
        let mut status = 0;
        for _ in 0..PMIC_ARB_TIMEOUT_US {
            status = self.readl((range, offset))?;
            if let Some(result) = self.check_chnl_status(status, sid, addr, offset) {
                return result;
            }
            udelay(Delta::from_micros(1));
        }
        pr_err!(
            "{}: {:#x} {:#x}: timeout, status {:#x}\n",
            self.name,
            sid,
            addr,
            status
        );
        Err(ETIMEDOUT)
    }

    /// `pmic_arb_fmt_read_cmd`: the command word and the channel.
    fn fmt_read_cmd(&self, opc: u8, sid: u8, addr: u16, len: usize) -> Result<(u32, usize)> {
        let offset = self.offset(sid, addr, Channel::Obs)?;
        if len == 0 || len > PMIC_ARB_MAX_TRANS_BYTES {
            pr_err!(
                "{}: pmic-arb supports 1..{} bytes per trans, but:{} requested\n",
                self.name,
                PMIC_ARB_MAX_TRANS_BYTES,
                len
            );
            return Err(EINVAL);
        }
        let opc = match opc {
            0x60..=0x7f => PMIC_ARB_OP_READ,
            0x20..=0x2f => PMIC_ARB_OP_EXT_READ,
            0x38..=0x3f => PMIC_ARB_OP_EXT_READL,
            _ => return Err(EINVAL),
        };
        Ok((pmic_arb_fmt_cmd_v2(opc, sid, addr, (len - 1) as u8), offset))
    }

    fn read_cmd_unlocked(
        &self,
        cmd: u32,
        offset: usize,
        sid: u8,
        addr: u16,
        buf: &mut [u8],
    ) -> Result {
        self.writel(cmd, (Range::Rd, offset + PMIC_ARB_CMD))?;
        self.wait_for_done(Range::Rd, offset, sid, addr)?;
        let (first, rest) = buf.split_at_mut(buf.len().min(4));
        self.read_data(first, offset + PMIC_ARB_RDATA0)?;
        if !rest.is_empty() {
            self.read_data(rest, offset + PMIC_ARB_RDATA1)?;
        }
        Ok(())
    }

    /// `pmic_arb_fmt_write_cmd`.
    fn fmt_write_cmd(&self, opc: u8, sid: u8, addr: u16, len: usize) -> Result<(u32, usize)> {
        let offset = self.offset(sid, addr, Channel::Rw)?;
        if len == 0 || len > PMIC_ARB_MAX_TRANS_BYTES {
            pr_err!(
                "{}: pmic-arb supports 1..{} bytes per trans, but:{} requested\n",
                self.name,
                PMIC_ARB_MAX_TRANS_BYTES,
                len
            );
            return Err(EINVAL);
        }
        let opc = match opc {
            0x40..=0x5f => PMIC_ARB_OP_WRITE,
            0x00..=0x0f => PMIC_ARB_OP_EXT_WRITE,
            0x30..=0x37 => PMIC_ARB_OP_EXT_WRITEL,
            0x80..=0xff => PMIC_ARB_OP_ZERO_WRITE,
            _ => return Err(EINVAL),
        };
        Ok((pmic_arb_fmt_cmd_v2(opc, sid, addr, (len - 1) as u8), offset))
    }

    fn write_cmd_unlocked(
        &self,
        cmd: u32,
        offset: usize,
        sid: u8,
        addr: u16,
        buf: &[u8],
    ) -> Result {
        // Write data to FIFOs.
        let (first, rest) = buf.split_at(buf.len().min(4));
        self.write_data(first, offset + PMIC_ARB_WDATA0)?;
        if !rest.is_empty() {
            self.write_data(rest, offset + PMIC_ARB_WDATA1)?;
        }
        // Start the transaction.
        self.writel(cmd, (Range::Wr, offset + PMIC_ARB_CMD))?;
        self.wait_for_done(Range::Wr, offset, sid, addr)
    }

    /// Change the bits of `mask` in the registers from `addr` to those
    /// of `buf`, in one locked read and write: `pmic_arb_masked_write`.
    fn masked_write(&self, sid: u8, addr: u16, buf: &[u8], mask: &[u8]) -> Result {
        let len = buf.len();
        let (read_cmd, read_offset) = self.fmt_read_cmd(SPMI_CMD_EXT_READL, sid, addr, len)?;
        let (write_cmd, write_offset) = self.fmt_write_cmd(SPMI_CMD_EXT_WRITEL, sid, addr, len)?;
        let mut temp = [0; PMIC_ARB_MAX_TRANS_BYTES];
        let temp = &mut temp[..len];
        let _guard = self.lock.lock();
        self.read_cmd_unlocked(read_cmd, read_offset, sid, addr, temp)?;
        for i in 0..len {
            temp[i] = (temp[i] & !mask[i]) | (buf[i] & mask[i]);
        }
        self.write_cmd_unlocked(write_cmd, write_offset, sid, addr, temp)
    }

    /// The channel of the peripheral at `addr` of slave `sid`, as an
    /// offset in its range: `pmic_arb_offset_v2` and `_v5`.
    fn offset(&self, sid: u8, addr: u16, ch_type: Channel) -> Result<usize> {
        let ee = usize::from(self.ee);
        let ppid = u16::from(sid) << 8 | (addr >> 8) & 0xff;
        let mut apids = self.apids.lock();
        let apid = self.ppid_to_apid(&mut apids, ppid)?;
        match self.ver {
            Version::V2 | Version::V3 => Ok(0x1000 * ee + 0x8000 * usize::from(apid)),
            Version::V5 => match ch_type {
                Channel::Obs => Ok(0x10000 * ee + 0x80 * usize::from(apid)),
                Channel::Rw => {
                    if apids.apid_data[usize::from(apid)].write_ee != self.ee {
                        pr_err!(
                            "{}: disallowed SPMI write to sid={}, addr={:#06X}\n",
                            self.name,
                            sid,
                            addr
                        );
                        return Err(EPERM);
                    }
                    Ok(0x10000 * usize::from(apid))
                }
            },
        }
    }

    /// The channel of peripheral `ppid`: `pmic_arb_ppid_to_apid_v2`, which
    /// searches the mapping table as far as needed, and `_v5`, whose table
    /// was read whole at probe.
    fn ppid_to_apid(&self, apids: &mut Apids, ppid: u16) -> Result<u16> {
        let mut apid_valid = *apids.ppid_to_apid.get(usize::from(ppid)).ok_or(ENODEV)?;
        if apid_valid & PMIC_ARB_APID_VALID == 0 && self.ver != Version::V5 {
            apid_valid = self.find_apid(apids, ppid);
        }
        if apid_valid & PMIC_ARB_APID_VALID == 0 {
            return Err(ENODEV);
        }
        Ok(apid_valid & !PMIC_ARB_APID_VALID)
    }

    /// Read the mapping table from where the last search stopped until
    /// `ppid` is found, `pmic_arb_find_apid`.
    fn find_apid(&self, apids: &mut Apids, ppid: u16) -> u16 {
        let mut apid = apids.last_apid;
        loop {
            let offset = self.ver.apid_map_offset(apid);
            // Linux stops only at the end of the core range; the channel
            // tables end earlier on some arbiters.
            if offset >= self.core_size || usize::from(apid) >= self.max_periphs {
                break;
            }
            let Ok(owner) = self.readl(self.ver.apid_owner(apid)) else {
                break;
            };
            let apidd = &mut apids.apid_data[usize::from(apid)];
            apidd.irq_ee = spmi_ownership_periph2owner(owner);
            apidd.write_ee = apidd.irq_ee;
            let Ok(regval) = self.readl((Range::Core, offset)) else {
                break;
            };
            if regval != 0 {
                let id = ((regval >> 8) & PMIC_ARB_PPID_MASK) as u16;
                apids.ppid_to_apid[usize::from(id)] = apid | PMIC_ARB_APID_VALID;
                apids.apid_data[usize::from(apid)].ppid = id;
                if id == ppid {
                    apid |= PMIC_ARB_APID_VALID;
                    break;
                }
            }
            apid += 1;
        }
        apids.last_apid = apid & !PMIC_ARB_APID_VALID;
        apid
    }

    /// Read the whole mapping table, `_pmic_arb_read_apid_map` (v5). A
    /// peripheral may have several channels, one per EE that writes it;
    /// this EE's is used, and the last one with the interrupt owner bit
    /// says who gets the peripheral's interrupts.
    fn read_apid_map_v5(&self, apids: &mut Apids, apid_count: u16) -> Result {
        for i in 0..apid_count {
            let offset = self.ver.apid_map_offset(i);
            if offset >= self.core_size {
                break;
            }
            let regval = self.readl((Range::Core, offset))?;
            if regval == 0 {
                continue;
            }
            let ppid = ((regval >> 8) & PMIC_ARB_PPID_MASK) as u16;
            let is_irq_ee = regval & PMIC_ARB_CHAN_IS_IRQ_OWNER_MASK != 0;
            let owner = self.readl(self.ver.apid_owner(i))?;
            let write_ee = spmi_ownership_periph2owner(owner);
            let irq_ee = if is_irq_ee { write_ee } else { INVALID_EE };

            let mapped = apids.ppid_to_apid[usize::from(ppid)];
            let valid = mapped & PMIC_ARB_APID_VALID != 0;
            let apid = usize::from(mapped & !PMIC_ARB_APID_VALID);
            if !valid || write_ee == self.ee {
                // First PPID mapping or one for this EE.
                apids.ppid_to_apid[usize::from(ppid)] = i | PMIC_ARB_APID_VALID;
            } else if is_irq_ee && apids.apid_data[apid].write_ee == self.ee {
                // Duplicate PPID mapping after the one for this EE;
                // override the irq owner.
                apids.apid_data[apid].irq_ee = irq_ee;
            }
            apids.apid_data[usize::from(i)] = ApidData {
                ppid,
                write_ee,
                irq_ee,
            };
            apids.last_apid = i;
        }
        Ok(())
    }

    /// `pmic_arb_init_apid_v1` (versions 2 and 3, which search the table
    /// as they go) and `_v5`.
    fn init_apid(&self) -> Result {
        let mut apids = self.apids.lock();
        // Initialize max_apid/min_apid to the opposite bounds; the
        // interrupt domain's translation updates them.
        apids.max_apid = 0;
        apids.min_apid = (self.max_periphs - 1) as u16;
        if self.ver != Version::V5 {
            return Ok(());
        }
        let apid_count =
            (self.readl((Range::Core, PMIC_ARB_FEATURES))? & PMIC_ARB_FEATURES_PERIPH_MASK) as u16;
        if usize::from(apid_count) > self.max_periphs {
            pr_err!(
                "{}: Unsupported APID count {} detected\n",
                self.name,
                apid_count
            );
            return Err(EINVAL);
        }
        self.read_apid_map_v5(&mut apids, apid_count)
            .inspect_err(|error| {
                pr_err!(
                    "{}: could not read APID->PPID mapping table, rc= {:?}\n",
                    self.name,
                    error
                )
            })
    }

    // The irqchip's accesses to a peripheral's interrupt registers.

    fn qpnpint_spmi_write(&self, hwirq: u32, reg: u16, buf: &[u8]) {
        let addr = u16::from(hwirq_to_per(hwirq)) << 8 | reg;
        if self
            .write_cmd(SPMI_CMD_EXT_WRITEL, hwirq_to_sid(hwirq), addr, buf)
            .is_err()
        {
            pr_err!(
                "{}: failed irqchip transaction on {:#x}\n",
                self.name,
                hwirq
            );
        }
    }

    fn qpnpint_spmi_read(&self, hwirq: u32, reg: u16, buf: &mut [u8]) {
        let addr = u16::from(hwirq_to_per(hwirq)) << 8 | reg;
        if self
            .read_cmd(SPMI_CMD_EXT_READL, hwirq_to_sid(hwirq), addr, buf)
            .is_err()
        {
            pr_err!(
                "{}: failed irqchip transaction on {:#x}\n",
                self.name,
                hwirq
            );
        }
    }

    fn qpnpint_spmi_masked_write(&self, hwirq: u32, reg: u16, buf: &[u8], mask: &[u8]) -> Result {
        let addr = u16::from(hwirq_to_per(hwirq)) << 8 | reg;
        self.masked_write(hwirq_to_sid(hwirq), addr, buf, mask)
            .inspect_err(|error| {
                pr_err!(
                    "{}: failed irqchip transaction on {:#x} rc={:?}\n",
                    self.name,
                    hwirq,
                    error
                )
            })
    }

    /// Clear interrupt `id` of channel `apid`, which nobody mapped.
    fn cleanup_irq(&self, apids: &Apids, apid: u16, id: u32) {
        let ppid = apids.apid_data[usize::from(apid)].ppid;
        pr_err!(
            "{}: cleanup_irq apid={} sid={:#x} per={:#x} irq={}\n",
            self.name,
            apid,
            ppid >> 8,
            ppid & 0xff,
            id
        );
        let _ = self.writel(1 << id, self.ver.irq_clear(apid));
    }

    /// Hand the pending interrupts of channel `apid` to the domain.
    fn periph_interrupt(&self, domain: &IrqDomain, apid: u16) -> u32 {
        let ppid = self.apids.lock().apid_data[usize::from(apid)].ppid;
        let sid = u32::from(ppid >> 8) & 0x1f;
        let per = u32::from(ppid) & 0xff;
        let mut handled = 0;
        let mut status = self.readl(self.ver.irq_status(apid)).unwrap_or(0);
        while status != 0 {
            let id = status.trailing_zeros();
            status &= !(1 << id);
            let hwirq = spec_to_hwirq(sid, per, id, u32::from(apid));
            if domain.find_mapping(hwirq).is_none() {
                self.cleanup_irq(&self.apids.lock(), apid, id);
                continue;
            }
            domain.handle(hwirq);
            handled += 1;
        }
        handled
    }

    /// The `periph_irq` handler, `pmic_arb_chained_irq`: the number of
    /// channels whose interrupts were handled.
    fn chained_irq(&self) -> u32 {
        let Some(domain) = self.domain.lock().as_ref().and_then(Weak::upgrade) else {
            return 0;
        };
        let (first, last) = {
            let apids = self.apids.lock();
            (apids.min_apid, apids.max_apid)
        };
        let ee = self.ee;
        let mut handled = 0;
        // Status based dispatch.
        let mut acc_valid = false;
        for i in (first >> 5)..=(last >> 5) {
            let mut status = self.readl(self.ver.owner_acc_status(ee, i)).unwrap_or(0);
            if status != 0 {
                acc_valid = true;
            }
            while status != 0 {
                let id = status.trailing_zeros();
                status &= !(1 << id);
                let apid = id as u16 + i * 32;
                if apid < first || apid > last {
                    pr_warn!(
                        "{}: spurious spmi irq received for apid={}\n",
                        self.name,
                        apid
                    );
                    continue;
                }
                let enable = self.readl(self.ver.acc_enable(apid)).unwrap_or(0);
                if enable & SPMI_PIC_ACC_ENABLE_BIT != 0
                    && self.periph_interrupt(&domain, apid) != 0
                {
                    handled += 1;
                }
            }
        }
        // ACC_STATUS is empty but IRQ fired: check IRQ_STATUS.
        if !acc_valid {
            for apid in first..=last {
                // Skip if APPS is not irq owner.
                if self.apids.lock().apid_data[usize::from(apid)].irq_ee != ee {
                    continue;
                }
                let irq_status = self.readl(self.ver.irq_status(apid)).unwrap_or(0);
                if irq_status == 0 {
                    continue;
                }
                let enable = self.readl(self.ver.acc_enable(apid)).unwrap_or(0);
                if enable & SPMI_PIC_ACC_ENABLE_BIT != 0
                    && self.periph_interrupt(&domain, apid) != 0
                {
                    handled += 1;
                }
            }
        }
        handled
    }
}

impl ControllerOps for PmicArb {
    /// Non-data commands, `pmic_arb_cmd`: version 2 and later have none.
    fn cmd(&self, opc: u8, _sid: u8) -> Result {
        if !(SPMI_CMD_RESET..=SPMI_CMD_WAKEUP).contains(&opc) {
            return Err(EINVAL);
        }
        Err(EOPNOTSUPP)
    }

    fn read_cmd(&self, opc: u8, sid: u8, addr: u16, buf: &mut [u8]) -> Result {
        let (cmd, offset) = self.fmt_read_cmd(opc, sid, addr, buf.len())?;
        let _guard = self.lock.lock();
        self.read_cmd_unlocked(cmd, offset, sid, addr, buf)
    }

    fn write_cmd(&self, opc: u8, sid: u8, addr: u16, buf: &[u8]) -> Result {
        let (cmd, offset) = self.fmt_write_cmd(opc, sid, addr, buf.len())?;
        let _guard = self.lock.lock();
        self.write_cmd_unlocked(cmd, offset, sid, addr, buf)
    }
}

impl IrqChip for PmicArb {
    fn irq_ack(&self, hwirq: u32) {
        let irq = hwirq_to_irq(hwirq);
        let _ = self.writel(1 << irq, self.ver.irq_clear(hwirq_to_apid(hwirq)));
        self.qpnpint_spmi_write(hwirq, QPNPINT_REG_LATCHED_CLR, &[1 << irq]);
    }

    fn irq_mask(&self, hwirq: u32) {
        let irq = hwirq_to_irq(hwirq);
        self.qpnpint_spmi_write(hwirq, QPNPINT_REG_EN_CLR, &[1 << irq]);
    }

    fn irq_unmask(&self, hwirq: u32) {
        let irq = hwirq_to_irq(hwirq);
        let _ = self.writel(
            SPMI_PIC_ACC_ENABLE_BIT,
            self.ver.acc_enable(hwirq_to_apid(hwirq)),
        );
        let mut buf = [0; 1];
        self.qpnpint_spmi_read(hwirq, QPNPINT_REG_EN_SET, &mut buf);
        if buf[0] & 1 << irq == 0 {
            // Since the interrupt is currently disabled, write to both the
            // LATCHED_CLR and EN_SET registers so that a spurious
            // interrupt cannot be triggered when it is enabled.
            self.qpnpint_spmi_write(hwirq, QPNPINT_REG_LATCHED_CLR, &[1 << irq, 1 << irq]);
        }
    }

    fn irq_set_type(&self, hwirq: u32, flow_type: u32) -> Result {
        let irq_bit = 1 << hwirq_to_irq(hwirq);
        // Type (1: edge), polarity high, polarity low.
        let mut type_ = [0; 3];
        if flow_type & (IRQ_TYPE_EDGE_RISING | IRQ_TYPE_EDGE_FALLING) != 0 {
            type_[0] = irq_bit;
            if flow_type & IRQ_TYPE_EDGE_RISING != 0 {
                type_[1] = irq_bit;
            }
            if flow_type & IRQ_TYPE_EDGE_FALLING != 0 {
                type_[2] = irq_bit;
            }
        } else {
            if flow_type & IRQ_TYPE_LEVEL_HIGH != 0 && flow_type & IRQ_TYPE_LEVEL_LOW != 0 {
                return Err(EINVAL);
            }
            if flow_type & IRQ_TYPE_LEVEL_HIGH != 0 {
                type_[1] = irq_bit;
            } else {
                type_[2] = irq_bit;
            }
        }
        self.qpnpint_spmi_masked_write(hwirq, QPNPINT_REG_SET_TYPE, &type_, &[irq_bit; 3])
    }

    /// `qpnpint_irq_domain_activate`: only an interrupt this EE owns can
    /// be used; it starts disabled and cleared.
    fn irq_request_resources(&self, hwirq: u32) -> Result {
        let apid = hwirq_to_apid(hwirq);
        let irq = hwirq_to_irq(hwirq);
        let irq_ee = self
            .apids
            .lock()
            .apid_data
            .get(usize::from(apid))
            .ok_or(EINVAL)?
            .irq_ee;
        if irq_ee != self.ee {
            pr_err!(
                "{}: failed to xlate sid = {:#x}, periph = {:#x}, irq = {}: ee={} but owner={}\n",
                self.name,
                hwirq_to_sid(hwirq),
                hwirq_to_per(hwirq),
                irq,
                self.ee,
                irq_ee
            );
            return Err(ENODEV);
        }
        self.qpnpint_spmi_write(hwirq, QPNPINT_REG_EN_CLR, &[1 << irq]);
        self.qpnpint_spmi_write(hwirq, QPNPINT_REG_LATCHED_CLR, &[1 << irq]);
        Ok(())
    }

    /// `qpnpint_irq_domain_translate`: `<sid peripheral irq type>`.
    fn irq_domain_translate(&self, intspec: &[u32]) -> Result<(u32, u32)> {
        let &[sid, per, irq, flow_type] = intspec else {
            return Err(EINVAL);
        };
        if sid > HWIRQ_SID_MAX || per > HWIRQ_PID_MAX || irq > HWIRQ_IRQID_MAX {
            return Err(EINVAL);
        }
        let ppid = (sid << 8 | per) as u16;
        let mut apids = self.apids.lock();
        let apid = self.ppid_to_apid(&mut apids, ppid).inspect_err(|error| {
            pr_err!(
                "{}: failed to xlate sid = {:#x}, periph = {:#x}, irq = {} rc = {:?}\n",
                self.name,
                sid,
                per,
                irq,
                error
            )
        })?;
        // Keep track of {max,min}_apid for bounding search during
        // interrupt.
        apids.max_apid = apids.max_apid.max(apid);
        apids.min_apid = apids.min_apid.min(apid);
        Ok((spec_to_hwirq(sid, per, irq, u32::from(apid)), flow_type))
    }
}

/// The `periph_irq` handler.
pub struct PeriphIrq(Arc<PmicArb>);

impl irq::Handler for PeriphIrq {
    fn handle(&self) -> IrqReturn {
        if self.0.chained_irq() == 0 {
            IrqReturn::None
        } else {
            IrqReturn::Handled
        }
    }
}

/// What a bound arbiter keeps, dropped in this order: the PMICs first,
/// whose drivers use the interrupts, then the interrupt handler and the
/// domain.
pub struct PmicArbData<'bound> {
    _spmi: spmi::Registration,
    _irq: irq::Registration<'bound, PeriphIrq>,
    _domain: domain::Registration,
}

/// Map the register range called `name`.
fn ioremap(pdev: &platform::Device<Core<'_>>, name: &CStr) -> Result<Devres<IoMem<'static>>> {
    match pdev.io_request_by_name(name) {
        Some(request) => request.iomap()?.into_devres(),
        None => {
            dev_err!(
                pdev.as_ref(),
                "{} reg region missing\n",
                name.to_str().unwrap_or("?")
            );
            Err(EINVAL)
        }
    }
}

/// `spmi_pmic_arb_probe` and `spmi_pmic_arb_bus_init`.
fn spmi_pmic_arb_probe<'bound>(
    pdev: &'bound platform::Device<Core<'_>>,
) -> Result<PmicArbData<'bound>> {
    let dev = pdev.as_ref();
    let node = dev.fwnode().ok_or(ENODEV)?.clone();

    let core = pdev.io_request_by_name(c"core").ok_or(EINVAL)?.iomap()?;
    let core_size = core.maxsize();
    let hw_ver = (&core).try_read32(PMIC_ARB_VERSION)?;
    let ver = if hw_ver < PMIC_ARB_VERSION_V2_MIN {
        dev_err!(
            dev,
            "PMIC arbiter version v1 (0x{:x}) is not supported\n",
            hw_ver
        );
        return Err(ENODEV);
    } else if hw_ver < PMIC_ARB_VERSION_V3_MIN {
        Version::V2
    } else if hw_ver < PMIC_ARB_VERSION_V5_MIN {
        Version::V3
    } else if hw_ver < PMIC_ARB_VERSION_V7_MIN {
        Version::V5
    } else {
        dev_err!(
            dev,
            "PMIC arbiter version 0x{:x} is not supported (v7 or later)\n",
            hw_ver
        );
        return Err(ENODEV);
    };
    let core = core.into_devres()?;
    // pmic_arb_get_core_resources_v2.
    let rd_base = ioremap(pdev, c"obsrvr")?;
    let wr_base = ioremap(pdev, c"chnls")?;

    dev_info!(
        dev,
        "PMIC arbiter version {} (0x{:x})\n",
        ver.ver_str(),
        hw_ver
    );

    let channel = node
        .property_read::<u32>(c"qcom,channel")
        .optional()
        .ok_or_else(|| {
            dev_err!(dev, "channel unspecified.\n");
            EINVAL
        })?;
    if channel > 5 {
        dev_err!(dev, "invalid channel ({}) specified.\n", channel);
        return Err(EINVAL);
    }
    let ee = node
        .property_read::<u32>(c"qcom,ee")
        .optional()
        .ok_or_else(|| {
            dev_err!(dev, "EE unspecified.\n");
            EINVAL
        })?;
    if ee > 5 {
        dev_err!(dev, "invalid EE ({}) specified\n", ee);
        return Err(EINVAL);
    }

    // spmi_pmic_arb_bus_init, for the one bus: the device's own node.
    let cnfg = ioremap(pdev, c"cnfg")?;
    let intr = ioremap(pdev, c"intr")?;
    let irq_request = pdev.irq_by_name(c"periph_irq")?;

    let ppid_to_apid = alloc::vec![0; PMIC_ARB_MAX_PPID];
    let apid_data = alloc::vec![ApidData::default(); PMIC_ARB_MAX_PERIPHS];
    let arb = Arc::new(PmicArb {
        name: CString::try_from_fmt(fmt!("{}", dev.name()))?,
        ver,
        ee: ee as u8,
        max_periphs: PMIC_ARB_MAX_PERIPHS,
        core_size,
        core,
        rd_base,
        wr_base,
        intr,
        cnfg,
        lock: SpinLock::__new(()),
        apids: SpinLock::__new(Apids {
            ppid_to_apid,
            apid_data,
            last_apid: 0,
            min_apid: 0,
            max_apid: 0,
        }),
        domain: SpinLock::__new(None),
    });
    arb.init_apid()?;

    let domain = domain::add_tree(&node, arb.clone(), Xlate::Chip).inspect_err(|_| {
        dev_err!(dev, "unable to create irq_domain\n");
    })?;
    *arb.domain.lock() = Some(Arc::downgrade(domain.domain()));
    let irq = irq::Registration::new(
        irq_request,
        irq::Flags::TRIGGER_NONE,
        c"pmic_arb",
        PeriphIrq(arb.clone()),
    )
    .__pinned_init()?;
    let spmi = spmi::Registration::add(pdev, arb)?;
    Ok(PmicArbData {
        _spmi: spmi,
        _irq: irq,
        _domain: domain,
    })
}

struct SpmiPmicArbDriver;

kernel::of_device_table!(
    SPMI_PMIC_ARB_MATCH_TABLE,
    (),
    [(of::DeviceId::new(c"qcom,spmi-pmic-arb"), ())]
);

impl platform::Driver for SpmiPmicArbDriver {
    type IdInfo = ();
    type Data<'bound> = PmicArbData<'bound>;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&SPMI_PMIC_ARB_MATCH_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<PmicArbData<'bound>, Error> + 'bound {
        spmi_pmic_arb_probe(pdev)
    }
}

kernel::module_platform_driver! {
    type: SpmiPmicArbDriver,
    name: "spmi_pmic_arb",
    authors: ["The Linux Foundation"],
    description: "Qualcomm MSM SPMI Controller (PMIC Arbiter) driver",
    license: "GPL v2",
}
