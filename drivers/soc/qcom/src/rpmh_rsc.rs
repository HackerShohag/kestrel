// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2016-2018, The Linux Foundation. All rights reserved.

// Translated from Linux 7.3.5's drivers/soc/qcom/rpmh-rsc.c,
// rpmh-internal.h, include/soc/qcom/tcs.h and
// include/dt-bindings/soc/qcom,rpmh-rsc.h (GPL-2.0), onto kestrel-rfl.

//! The RPMh Resource State Coordinator (RSC): the hardware through which
//! the application processors send votes to RPMh, the always-on
//! processor that manages the chip's shared clocks, power rails and
//! buses.
//!
//! The RSC has Trigger Command Sets (TCSes), each with room for a few
//! commands (an address and data). Active TCSes send their commands as
//! soon as they are triggered and interrupt when RPMh has taken them;
//! sleep and wake TCSes hold commands that the hardware sends when the
//! processors' power domain goes down and comes back up.
//!
//! Left out, with what they depend on: flushing the sleep and wake sets
//! when the CPUs' power domain goes down (`rpmh_rsc_cpu_pm_callback`,
//! `rpmh_rsc_pd_callback`, `rpmh_rsc_write_next_wakeup`). Kestrel idles
//! its CPUs with WFI and never powers the cluster down, so the sets
//! would never be used; requests for them are still cached and written
//! (`rpmh::rpmh_flush` can send them).

use core::sync::atomic::{AtomicU32, Ordering};

use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::device::Core;
use kernel::io::Io;
use kernel::io::mem::{DevresIoMem, IoMem};
use kernel::prelude::*;
use kernel::revocable::RevocableGuard;
use kernel::sync::{Completion, SpinLock, WaitQueue};
use kernel::time::Delta;
use kernel::time::delay::udelay;
use kernel::{irq, of, platform};

use crate::cmd_db;

// include/dt-bindings/soc/qcom,rpmh-rsc.h
pub const SLEEP_TCS: usize = 0;
pub const WAKE_TCS: usize = 1;
pub const ACTIVE_TCS: usize = 2;
pub const CONTROL_TCS: usize = 3;

// include/soc/qcom/tcs.h
pub const MAX_RPMH_PAYLOAD: usize = 16;

/// State for the request, Linux's `enum rpmh_state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RpmhState {
    /// State of the resource when the processor subsystem is powered
    /// down. There is no client using the resource actively.
    Sleep,
    /// Resume resource state to the value previously requested before
    /// the processor was powered down.
    WakeOnly,
    /// Active or AMC mode requests. Resource state is aggregated
    /// immediately.
    ActiveOnly,
}

/// An individual request to RPMh, Linux's `struct tcs_cmd`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TcsCmd {
    /// The address of the resource: slv_id 18:16 | offset 15:0.
    pub addr: u32,
    /// The resource state request.
    pub data: u32,
    /// Ensure that this command is complete before returning.
    pub wait: bool,
}

/// A set of `TcsCmd`s sent together in a TCS, Linux's
/// `struct tcs_request`.
#[derive(Clone, Debug)]
pub struct TcsRequest {
    pub state: RpmhState,
    pub is_read: bool,
    /// Wait until we get a response from the h/w accelerator.
    pub wait_for_compl: bool,
    pub cmds: Vec<TcsCmd>,
}

/// A request in flight, Linux's `struct rpmh_request`: what the
/// interrupt handler completes, and a read's answer.
pub struct RpmhRequest {
    pub msg: TcsRequest,
    pub completion: Option<Completion>,
    /// What a read request got back.
    pub response: AtomicU32,
}

// BCM_TCS_CMD: a Bus Clock Manager (BCM) specific TCS command.
pub const BCM_TCS_CMD_COMMIT_MASK: u32 = 1 << 30;
pub const BCM_TCS_CMD_VALID_MASK: u32 = 1 << 29;
pub const BCM_TCS_CMD_VOTE_MASK: u32 = 0x3fff;

/// Construct a Bus Clock Manager (BCM) specific TCS command.
pub const fn bcm_tcs_cmd(commit: bool, valid: bool, vote_x: u32, vote_y: u32) -> u32 {
    (commit as u32) << 30 | (valid as u32) << 29 | (vote_x & 0x3fff) << 14 | (vote_y & 0x3fff)
}

const TCS_TYPE_NR: usize = 4;
const MAX_CMDS_PER_TCS: usize = 16;
const MAX_TCS_PER_TYPE: usize = 3;
const MAX_TCS_SLOTS: usize = MAX_CMDS_PER_TCS * MAX_TCS_PER_TYPE;

const RSC_DRV_ID: usize = 0;

const MAJOR_VER_MASK: u32 = 0xff;
const MAJOR_VER_SHIFT: u32 = 16;
const MINOR_VER_MASK: u32 = 0xff;
const MINOR_VER_SHIFT: u32 = 8;

// The registers, as indices into the per-version offset tables.
const RSC_DRV_TCS_OFFSET: usize = 0;
const RSC_DRV_CMD_OFFSET: usize = 1;
#[allow(dead_code)] // Only the power-down flush, left out, reads it.
const DRV_SOLVER_CONFIG: usize = 2;
const DRV_PRNT_CHLD_CONFIG: usize = 3;
const RSC_DRV_IRQ_ENABLE: usize = 4;
const RSC_DRV_IRQ_STATUS: usize = 5;
const RSC_DRV_IRQ_CLEAR: usize = 6;
#[allow(dead_code)] // Kept with its neighbours, as in Linux; unused there too.
const RSC_DRV_CMD_WAIT_FOR_CMPL: usize = 7;
const RSC_DRV_CONTROL: usize = 8;
#[allow(dead_code)] // Kept with its neighbours, as in Linux; unused there too.
const RSC_DRV_STATUS: usize = 9;
const RSC_DRV_CMD_ENABLE: usize = 10;
const RSC_DRV_CMD_MSGID: usize = 11;
const RSC_DRV_CMD_ADDR: usize = 12;
const RSC_DRV_CMD_DATA: usize = 13;
#[allow(dead_code)] // Kept with its neighbours, as in Linux; unused there too.
const RSC_DRV_CMD_STATUS: usize = 14;
const RSC_DRV_CMD_RESP_DATA: usize = 15;

// DRV TCS Configuration Information Register.
const DRV_NUM_TCS_MASK: u32 = 0x3f;
const DRV_NUM_TCS_SHIFT: u32 = 6;
const DRV_NCPT_MASK: u32 = 0x1f;
const DRV_NCPT_SHIFT: u32 = 27;

const TCS_AMC_MODE_ENABLE: u32 = 1 << 16;
const TCS_AMC_MODE_TRIGGER: u32 = 1 << 24;

// TCS CMD register bit mask.
const CMD_MSGID_LEN: u32 = 8;
const CMD_MSGID_RESP_REQ: u32 = 1 << 8;
const CMD_MSGID_WRITE: u32 = 1 << 16;

static RPMH_RSC_REG_OFFSET_VER_2_7: [usize; 16] = [
    672,  // RSC_DRV_TCS_OFFSET
    20,   // RSC_DRV_CMD_OFFSET
    0x04, // DRV_SOLVER_CONFIG
    0x0c, // DRV_PRNT_CHLD_CONFIG
    0x00, // RSC_DRV_IRQ_ENABLE
    0x04, // RSC_DRV_IRQ_STATUS
    0x08, // RSC_DRV_IRQ_CLEAR
    0x10, // RSC_DRV_CMD_WAIT_FOR_CMPL
    0x14, // RSC_DRV_CONTROL
    0x18, // RSC_DRV_STATUS
    0x1c, // RSC_DRV_CMD_ENABLE
    0x30, // RSC_DRV_CMD_MSGID
    0x34, // RSC_DRV_CMD_ADDR
    0x38, // RSC_DRV_CMD_DATA
    0x3c, // RSC_DRV_CMD_STATUS
    0x40, // RSC_DRV_CMD_RESP_DATA
];

static RPMH_RSC_REG_OFFSET_VER_3_0: [usize; 16] = [
    672,  // RSC_DRV_TCS_OFFSET
    24,   // RSC_DRV_CMD_OFFSET
    0x04, // DRV_SOLVER_CONFIG
    0x0c, // DRV_PRNT_CHLD_CONFIG
    0x00, // RSC_DRV_IRQ_ENABLE
    0x04, // RSC_DRV_IRQ_STATUS
    0x08, // RSC_DRV_IRQ_CLEAR
    0x20, // RSC_DRV_CMD_WAIT_FOR_CMPL
    0x24, // RSC_DRV_CONTROL
    0x28, // RSC_DRV_STATUS
    0x2c, // RSC_DRV_CMD_ENABLE
    0x34, // RSC_DRV_CMD_MSGID
    0x38, // RSC_DRV_CMD_ADDR
    0x3c, // RSC_DRV_CMD_DATA
    0x40, // RSC_DRV_CMD_STATUS
    0x44, // RSC_DRV_CMD_RESP_DATA
];

/// A group of TCSes of one type, Linux's `struct tcs_group`.
#[derive(Default)]
struct TcsGroup {
    /// The TCSes of the group, as a bit mask of TCS ids.
    mask: u32,
    /// The first TCS id of the group.
    offset: usize,
    num_tcs: usize,
    /// Commands per TCS.
    ncpt: usize,
    /// The requests in flight, per TCS of the group.
    req: [Option<Arc<RpmhRequest>>; MAX_TCS_PER_TYPE],
    /// The sleep and wake command slots in use.
    slots: u64,
}

/// What the lock protects.
struct RscState {
    tcs: [TcsGroup; TCS_TYPE_NR],
    tcs_in_use: u32,
}

/// The RSC's version, Linux's `struct rsc_ver`.
#[derive(Clone, Copy, Debug)]
pub struct RscVer {
    pub major: u32,
    pub minor: u32,
}

/// A cached vote, for the sleep and wake sets (rpmh.c's `cache_req`).
pub(crate) struct CacheReq {
    pub(crate) addr: u32,
    pub(crate) sleep_val: u32,
    pub(crate) wake_val: u32,
}

/// The client side of the controller, Linux's `struct rpmh_ctrlr`.
pub(crate) struct RpmhCtrlr {
    pub(crate) cache: Vec<CacheReq>,
    pub(crate) dirty: bool,
    pub(crate) batch_cache: Vec<Vec<TcsRequest>>,
}

/// An RSC driver instance, Linux's `struct rsc_drv`.
pub struct RscDrv {
    pub(crate) name: CString,
    base: Arc<DevresIoMem>,
    /// Where the TCSes' registers start in `base`.
    tcs_base: usize,
    id: u32,
    num_tcs: usize,
    regs: &'static [usize; 16],
    pub ver: RscVer,
    lock: SpinLock<RscState>,
    tcs_wait: WaitQueue,
    pub(crate) client: SpinLock<RpmhCtrlr>,
}

type Regs<'a> = RevocableGuard<'a, IoMem<'static>>;

impl RscDrv {
    fn io(&self) -> Result<Regs<'_>> {
        self.base.try_access().ok_or(ENXIO)
    }

    fn tcs_reg_addr(&self, reg: usize, tcs_id: usize) -> usize {
        self.tcs_base + self.regs[RSC_DRV_TCS_OFFSET] * tcs_id + reg
    }

    fn tcs_cmd_addr(&self, reg: usize, tcs_id: usize, cmd_id: usize) -> usize {
        self.tcs_reg_addr(reg, tcs_id) + self.regs[RSC_DRV_CMD_OFFSET] * cmd_id
    }

    fn read_tcs_cmd(&self, io: &Regs<'_>, reg: usize, tcs_id: usize, cmd_id: usize) -> u32 {
        (&**io).read32(self.tcs_cmd_addr(reg, tcs_id, cmd_id))
    }

    fn read_tcs_reg(&self, io: &Regs<'_>, reg: usize, tcs_id: usize) -> u32 {
        (&**io).read32(self.tcs_reg_addr(reg, tcs_id))
    }

    fn write_tcs_cmd(&self, io: &Regs<'_>, reg: usize, tcs_id: usize, cmd_id: usize, data: u32) {
        (&**io).write32(data, self.tcs_cmd_addr(reg, tcs_id, cmd_id))
    }

    fn write_tcs_reg(&self, io: &Regs<'_>, reg: usize, tcs_id: usize, data: u32) {
        (&**io).write32(data, self.tcs_reg_addr(reg, tcs_id))
    }

    fn write_tcs_reg_sync(&self, io: &Regs<'_>, reg: usize, tcs_id: usize, data: u32) {
        (&**io).write32(data, self.tcs_reg_addr(reg, tcs_id));

        // Wait until we read back the same value. Use a counter rather
        // than ktime for timeout since this may be called after
        // timekeeping stops.
        for _ in 0..1_000_000 {
            if (&**io).read32(self.tcs_reg_addr(reg, tcs_id)) == data {
                return;
            }
            udelay(Delta::from_micros(1));
        }
        pr_err!(
            "{}: error writing {:#x} to {}:{:#x}\n",
            &*self.name,
            data,
            tcs_id,
            reg
        );
    }

    /// Invalidate the sleep or wake TCSes.
    fn tcs_invalidate(&self, state: &mut RscState, io: &Regs<'_>, type_: usize) {
        let tcs = &mut state.tcs[type_];

        if tcs.slots == 0 {
            return;
        }

        for m in tcs.offset..tcs.offset + tcs.num_tcs {
            self.write_tcs_reg_sync(io, self.regs[RSC_DRV_CMD_ENABLE], m, 0);
        }
        tcs.slots = 0;
    }

    /// Invalidate sleep and wake TCSes.
    pub fn rpmh_rsc_invalidate(&self) -> Result {
        let io = self.io()?;
        let mut state = self.lock.lock();
        self.tcs_invalidate(&mut state, &io, SLEEP_TCS);
        self.tcs_invalidate(&mut state, &io, WAKE_TCS);
        Ok(())
    }

    /// Get the TCS group used to handle `msg`.
    fn get_tcs_for_msg(state: &RscState, msg: &TcsRequest) -> usize {
        let type_ = match msg.state {
            RpmhState::ActiveOnly => ACTIVE_TCS,
            RpmhState::WakeOnly => WAKE_TCS,
            RpmhState::Sleep => SLEEP_TCS,
        };

        // If we are making an active request on a RSC that does not have
        // a dedicated TCS for active state use, then re-purpose a wake
        // TCS to send active votes. This is safe because we ensure any
        // active-only transfers have finished before we use it (maybe by
        // running from the last CPU in PM code).
        if msg.state == RpmhState::ActiveOnly && state.tcs[type_].num_tcs == 0 {
            return WAKE_TCS;
        }
        type_
    }

    /// The request a TCS is working on, if any.
    fn get_req_from_tcs(state: &RscState, tcs_id: usize) -> Option<Arc<RpmhRequest>> {
        state
            .tcs
            .iter()
            .find(|tcs| tcs.mask & (1 << tcs_id) != 0)
            .and_then(|tcs| tcs.req[tcs_id - tcs.offset].clone())
    }

    /// Set or clear the trigger of a TCS.
    fn tcs_set_trigger(&self, io: &Regs<'_>, tcs_id: usize, trigger: bool) {
        let reg = self.regs[RSC_DRV_CONTROL];

        // HW req: Clear the DRV_CONTROL and enable TCS again. While
        // clearing ensure that the AMC mode trigger is cleared and then
        // the mode enable is cleared.
        let mut enable = self.read_tcs_reg(io, reg, tcs_id);
        enable &= !TCS_AMC_MODE_TRIGGER;
        self.write_tcs_reg_sync(io, reg, tcs_id, enable);
        enable &= !TCS_AMC_MODE_ENABLE;
        self.write_tcs_reg_sync(io, reg, tcs_id, enable);

        if trigger {
            // Enable the AMC mode on the TCS and then trigger the TCS.
            enable = TCS_AMC_MODE_ENABLE;
            self.write_tcs_reg_sync(io, reg, tcs_id, enable);
            enable |= TCS_AMC_MODE_TRIGGER;
            self.write_tcs_reg(io, reg, tcs_id, enable);
        }
    }

    /// Enable or disable the TCS done interrupt of a TCS.
    fn enable_tcs_irq(&self, io: &Regs<'_>, tcs_id: usize, enable: bool) {
        let reg = self.tcs_base + self.regs[RSC_DRV_IRQ_ENABLE];
        let mut data = (&**io).read32(reg);
        if enable {
            data |= 1 << tcs_id;
        } else {
            data &= !(1 << tcs_id);
        }
        (&**io).write32(data, reg);
    }

    /// The TX Done handler: RPMh has taken what an active TCS sent.
    fn tcs_tx_done(&self) -> irq::IrqReturn {
        let Ok(io) = self.io() else {
            return irq::IrqReturn::None;
        };
        let irq_status = (&*io).read32(self.tcs_base + self.regs[RSC_DRV_IRQ_STATUS]);

        for i in (0..32).filter(|i| irq_status & (1 << i) != 0) {
            let req = Self::get_req_from_tcs(&self.lock.lock(), i);
            if let Some(req) = &req {
                if req.msg.is_read {
                    let reg = self.regs[RSC_DRV_CMD_RESP_DATA];
                    req.response
                        .store(self.read_tcs_reg(&io, reg, i), Ordering::Release);
                }

                // Clear AMC trigger & enable modes and disable interrupt
                // for this TCS.
                self.tcs_set_trigger(&io, i, false);
            } else {
                pr_warn!("{}: TCS {} done without a request\n", &*self.name, i);
            }
            // Reclaim the TCS.
            self.write_tcs_reg(&io, self.regs[RSC_DRV_CMD_ENABLE], i, 0);
            (&*io).write32(1 << i, self.tcs_base + self.regs[RSC_DRV_IRQ_CLEAR]);
            {
                let mut state = self.lock.lock();
                state.tcs_in_use &= !(1 << i);
                // Disable interrupt for WAKE TCS to avoid being spammed
                // with interrupts coming when the solver sends its wake
                // votes.
                if state.tcs[ACTIVE_TCS].num_tcs == 0 {
                    self.enable_tcs_irq(&io, i, false);
                }
            }
            self.tcs_wait.wake_all();
            if let Some(req) = req {
                crate::rpmh::rpmh_tx_done(&req);
            }
        }

        irq::IrqReturn::Handled
    }

    /// Write a request's commands into a TCS, from command `cmd_id` on.
    fn tcs_buffer_write(&self, io: &Regs<'_>, tcs_id: usize, cmd_id: usize, msg: &TcsRequest) {
        let mut cmd_msgid = CMD_MSGID_LEN;
        let mut cmd_enable = 0;

        // Convert all commands to RR when the request has wait_for_compl
        // set.
        if msg.wait_for_compl {
            cmd_msgid |= CMD_MSGID_RESP_REQ;
        }
        if !msg.is_read {
            cmd_msgid |= CMD_MSGID_WRITE;
        }

        for (i, cmd) in msg.cmds.iter().enumerate() {
            let j = cmd_id + i;
            cmd_enable |= 1 << j;
            let mut msgid = cmd_msgid;
            // Additionally, if the cmd->wait is set, make the command
            // response reqd even if the overall request was fire-n-forget.
            if cmd.wait {
                msgid |= CMD_MSGID_RESP_REQ;
            }

            self.write_tcs_cmd(io, self.regs[RSC_DRV_CMD_MSGID], tcs_id, j, msgid);
            self.write_tcs_cmd(io, self.regs[RSC_DRV_CMD_ADDR], tcs_id, j, cmd.addr);
            if !msg.is_read {
                self.write_tcs_cmd(io, self.regs[RSC_DRV_CMD_DATA], tcs_id, j, cmd.data);
            }
        }

        cmd_enable |= self.read_tcs_reg(io, self.regs[RSC_DRV_CMD_ENABLE], tcs_id);
        self.write_tcs_reg(io, self.regs[RSC_DRV_CMD_ENABLE], tcs_id, cmd_enable);
    }

    /// Check whether a request for the same resources is in flight in the
    /// group: then `EBUSY`.
    fn check_for_req_inflight(
        &self,
        state: &RscState,
        io: &Regs<'_>,
        group: usize,
        msg: &TcsRequest,
    ) -> Result {
        let tcs = &state.tcs[group];
        for i in tcs.offset..tcs.offset + tcs.num_tcs {
            if state.tcs_in_use & (1 << i) == 0 {
                continue;
            }
            let curr_enabled = self.read_tcs_reg(io, self.regs[RSC_DRV_CMD_ENABLE], i);
            for j in (0..MAX_CMDS_PER_TCS).filter(|j| curr_enabled & (1 << j) != 0) {
                let addr = self.read_tcs_cmd(io, self.regs[RSC_DRV_CMD_ADDR], i, j);
                if msg
                    .cmds
                    .iter()
                    .any(|cmd| cmd_db::cmd_db_match_resource_addr(cmd.addr, addr))
                {
                    return Err(EBUSY);
                }
            }
        }
        Ok(())
    }

    /// A free TCS of the group, or `EBUSY`.
    fn find_free_tcs(state: &RscState, group: usize) -> Result<usize> {
        let tcs = &state.tcs[group];
        (tcs.offset..tcs.offset + tcs.num_tcs)
            .find(|i| state.tcs_in_use & (1 << i) == 0)
            .ok_or(EBUSY)
    }

    /// Claim a TCS for `msg`, if none of its resources is in flight.
    fn claim_tcs_for_req(
        &self,
        state: &RscState,
        io: &Regs<'_>,
        group: usize,
        msg: &TcsRequest,
    ) -> Result<usize> {
        // The h/w does not like if we send a request to the same address,
        // when one is already in-flight or being processed.
        self.check_for_req_inflight(state, io, group, msg)?;
        Self::find_free_tcs(state, group)
    }

    /// Write / trigger active-only message, Linux's `rpmh_rsc_send_data`.
    /// Waits, forever, for a free TCS.
    pub fn rpmh_rsc_send_data(&self, req: &Arc<RpmhRequest>) -> Result {
        let msg = &req.msg;
        let io = self.io()?;
        let tcs_id = self.tcs_wait.wait_until(|| {
            let mut state = self.lock.lock();
            let group = Self::get_tcs_for_msg(&state, msg);
            let tcs_id = self.claim_tcs_for_req(&state, &io, group, msg).ok()?;
            let offset = state.tcs[group].offset;
            state.tcs[group].req[tcs_id - offset] = Some(req.clone());
            state.tcs_in_use |= 1 << tcs_id;

            // Clear previously programmed WAKE commands in selected
            // repurposed TCS to avoid triggering them. tcs->slots will be
            // cleaned from rpmh_flush() by invoking rpmh_rsc_invalidate().
            if msg.state == RpmhState::ActiveOnly && group != ACTIVE_TCS {
                self.write_tcs_reg_sync(&io, self.regs[RSC_DRV_CMD_ENABLE], tcs_id, 0);
                self.enable_tcs_irq(&io, tcs_id, true);
            }
            Some(tcs_id)
        });

        // These two can be done after the lock is released because:
        // - We marked "tcs_in_use" under lock.
        // - Once "tcs_in_use" has been marked nobody else could be writing
        //   to these registers until the interrupt goes off.
        // - The interrupt can't go off until we trigger w/ the last line
        //   of tcs_set_trigger() below.
        self.tcs_buffer_write(&io, tcs_id, 0, msg);
        self.tcs_set_trigger(&io, tcs_id, true);

        Ok(())
    }

    /// Find room for `msg` in the sleep or wake TCSes.
    fn find_slots(tcs: &mut TcsGroup, msg: &TcsRequest) -> Result<(usize, usize)> {
        let n = msg.cmds.len();
        let mut i = 0;
        // Do over, until we can fit the full payload in a single TCS.
        let slot = loop {
            let slot = (i..MAX_TCS_SLOTS)
                .find(|&start| {
                    start + n <= MAX_TCS_SLOTS
                        && (start..start + n).all(|bit| tcs.slots & (1 << bit) == 0)
                })
                .unwrap_or(MAX_TCS_SLOTS);
            if slot >= tcs.num_tcs * tcs.ncpt {
                return Err(ENOMEM);
            }
            i += tcs.ncpt;
            if slot + n - 1 < i {
                break slot;
            }
        };

        for bit in slot..slot + n {
            tcs.slots |= 1 << bit;
        }

        let offset = slot / tcs.ncpt;
        Ok((offset + tcs.offset, slot % tcs.ncpt))
    }

    /// Write a request to the sleep or wake TCSes, Linux's
    /// `rpmh_rsc_write_ctrl_data`.
    pub fn rpmh_rsc_write_ctrl_data(&self, msg: &TcsRequest) -> Result {
        let io = self.io()?;
        let (tcs_id, cmd_id) = {
            let mut state = self.lock.lock();
            let group = Self::get_tcs_for_msg(&state, msg);
            Self::find_slots(&mut state.tcs[group], msg)?
        };
        self.tcs_buffer_write(&io, tcs_id, cmd_id, msg);
        Ok(())
    }

    /// Read the TCS configuration from the hardware and the device tree,
    /// Linux's `rpmh_probe_tcs_config`.
    fn probe_tcs_config(
        io: &IoMem<'_>,
        regs: &[usize; 16],
        id: u32,
        config_cells: &[u32],
    ) -> Result<(RscState, usize)> {
        let config = io.read32(regs[DRV_PRNT_CHLD_CONFIG]);

        let max_tcs = (config >> (DRV_NUM_TCS_SHIFT * id)) & DRV_NUM_TCS_MASK;
        let ncpt = (config >> DRV_NCPT_SHIFT) & DRV_NCPT_MASK;

        if config_cells.len() != 2 * TCS_TYPE_NR {
            return Err(EINVAL);
        }

        let mut state = RscState {
            tcs: Default::default(),
            tcs_in_use: 0,
        };
        let mut seen = [false; TCS_TYPE_NR];
        let mut st = 0usize;
        for &[type_, n] in config_cells.as_chunks::<2>().0 {
            let (type_, n) = (type_ as usize, n as usize);
            if type_ >= TCS_TYPE_NR || n > MAX_TCS_PER_TYPE || seen[type_] {
                return Err(EINVAL);
            }
            seen[type_] = true;
            let tcs = &mut state.tcs[type_];
            tcs.num_tcs = n;
            tcs.ncpt = ncpt as usize;

            if tcs.num_tcs == 0 || type_ == CONTROL_TCS {
                continue;
            }

            if st + tcs.num_tcs > max_tcs as usize || st + tcs.num_tcs >= 32 {
                return Err(EINVAL);
            }

            tcs.mask = ((1 << tcs.num_tcs) - 1) << st;
            tcs.offset = st;
            st += tcs.num_tcs;
        }

        Ok((state, st))
    }

    /// The driver's name, from the device tree's `label`.
    pub fn name(&self) -> &CStr {
        &self.name
    }

    /// How many TCSes the driver uses.
    pub fn num_tcs(&self) -> usize {
        self.num_tcs
    }

    /// The driver's id, `qcom,drv-id`.
    pub fn drv_id(&self) -> u32 {
        self.id
    }
}

/// The controllers, by their device tree node, so that a child device
/// finds its parent's (Linux reads the parent device's driver data).
static CONTROLLERS: SpinLock<Vec<(Arc<str>, Arc<RscDrv>)>> =
    kernel::sync::SpinLock::__new(Vec::new());

/// The controller whose node is `path`; `EPROBE_DEFER` until it is bound.
pub(crate) fn controller(path: &str) -> Result<Arc<RscDrv>> {
    CONTROLLERS
        .lock()
        .iter()
        .find(|(node, _)| &**node == path)
        .map(|(_, drv)| drv.clone())
        .ok_or(EPROBE_DEFER)
}

/// The interrupt handler's state.
struct TxDone(Arc<RscDrv>);

impl irq::Handler for TxDone {
    fn handle(&self) -> irq::IrqReturn {
        self.0.tcs_tx_done()
    }
}

/// What the driver keeps while bound.
struct Rsc<'bound> {
    path: Arc<str>,
    _irq: irq::Registration<'bound, TxDone>,
}

impl Drop for Rsc<'_> {
    fn drop(&mut self) {
        CONTROLLERS.lock().retain(|(node, _)| *node != self.path);
    }
}

struct RpmhDriver;

kernel::of_device_table!(
    RPMH_DRV_MATCH,
    <RpmhDriver as platform::Driver>::IdInfo,
    [(of::DeviceId::new(c"qcom,rpmh-rsc"), ())]
);

impl platform::Driver for RpmhDriver {
    type IdInfo = ();
    type Data<'bound> = Rsc<'bound>;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&RPMH_DRV_MATCH);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _id_info: Option<&'bound ()>,
    ) -> impl PinInit<Rsc<'bound>, Error> + 'bound {
        let dev = pdev.as_ref();
        let node = dev.fwnode().ok_or(ENODEV)?.clone();

        // Even though RPMh doesn't directly use cmd-db, all of its
        // children do. To avoid adding this check to our children we'll
        // do it now.
        if let Err(error) = cmd_db::cmd_db_ready() {
            if error != EPROBE_DEFER {
                dev_err!(dev, "Command DB not available ({:?})\n", error);
            }
            return Err(error);
        }

        let id = node.property_read::<u32>(c"qcom,drv-id").required_by(dev)?;
        let name = node
            .property_read::<CString>(c"label")
            .optional()
            .map_or_else(|| dev.name().to_cstring().map_err(Error::from), Ok)?;
        let drv_id = CString::try_from_fmt(fmt!("drv-{id}"))?;
        let base = pdev.io_request_by_name(&drv_id).ok_or(EINVAL)?.iomap()?;

        let rsc_id = (&base).read32(RSC_DRV_ID);
        let ver = RscVer {
            major: (rsc_id >> MAJOR_VER_SHIFT) & MAJOR_VER_MASK,
            minor: (rsc_id >> MINOR_VER_SHIFT) & MINOR_VER_MASK,
        };
        let regs = if ver.major >= 3 {
            &RPMH_RSC_REG_OFFSET_VER_3_0
        } else {
            &RPMH_RSC_REG_OFFSET_VER_2_7
        };

        let tcs_offset = node
            .property_read::<u32>(c"qcom,tcs-offset")
            .required_by(dev)? as usize;
        let config_cells: KVec<u32> = {
            let count = node.property_count_elem::<u32>(c"qcom,tcs-config")?;
            node.property_read_array_vec(c"qcom,tcs-config", count)?
                .required_by(dev)?
        };
        let (state, num_tcs) = RscDrv::probe_tcs_config(&base, regs, id, &config_cells)?;
        let active_mask = state.tcs[ACTIVE_TCS].mask;

        let drv = Arc::new(RscDrv {
            name,
            base: Arc::new(base.into_devres()?),
            tcs_base: tcs_offset,
            id,
            num_tcs,
            regs,
            ver,
            lock: kernel::sync::SpinLock::__new(state),
            tcs_wait: WaitQueue::new(),
            client: kernel::sync::SpinLock::__new(RpmhCtrlr {
                cache: Vec::new(),
                dirty: false,
                batch_cache: Vec::new(),
            }),
        });

        let irq = pdev
            .request_irq_by_index(
                irq::Flags::TRIGGER_HIGH | irq::Flags::NO_SUSPEND,
                id,
                c"rpmh-rsc",
                TxDone(drv.clone()),
            )
            .__pinned_init()?;

        // Enable the active TCS to send requests immediately.
        {
            let io = drv.io()?;
            (&*io).write32(active_mask, drv.tcs_base + drv.regs[RSC_DRV_IRQ_ENABLE]);
        }

        let path: Arc<str> = Arc::from(node.path());
        CONTROLLERS.lock().push((path.clone(), drv.clone()));
        dev_info!(
            dev,
            "{}: RSC v{}.{}, {} TCSes\n",
            &*drv.name,
            ver.major,
            ver.minor,
            num_tcs
        );
        let rsc = Rsc { path, _irq: irq };
        // The children (clocks, power domains, regulators) use it.
        pdev.populate_children()?;
        Ok(rsc)
    }
}

kernel::module_platform_driver! {
    type: RpmhDriver,
    name: "rpmh",
    authors: ["The Linux Foundation"],
    description: "Qualcomm Technologies, Inc. RPMh Driver",
    license: "GPL v2",
}
