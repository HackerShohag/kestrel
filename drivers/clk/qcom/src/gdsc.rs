// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2015, 2017-2018, 2022, The Linux Foundation. All rights reserved.

// Translated from Linux 7.3.5's drivers/clk/qcom/gdsc.c and gdsc.h
// (GPL-2.0), onto kestrel-rfl.

//! GDSCs (Globally Distributed Switch Controllers): the power switches a
//! clock controller has for blocks of the chip (USB, UFS, PCIe), offered
//! as power domains.
//!
//! What the SDM845's GCC uses is translated: switches that may be turned
//! off (`PWRSTS_OFF_ON`) and on-only ones, votable switches, the
//! `POLL_CFG_GDSCR` status register, hardware control, flip-flop
//! retention and always-on switches. Supplies, interconnect votes,
//! memory retention bits (`cxcs`), resets and I/O clamps are not, since
//! no switch of the GCC has them; a description cannot name them.

use alloc::sync::Arc;

use kernel::pm_domain::{GenericPmDomain, PowerDomainOps};
use kernel::prelude::*;
use kernel::regmap::Regmap;
use kernel::time::delay::udelay;
use kernel::time::{Delta, Instant, Monotonic};

const PWR_ON_MASK: u32 = 1 << 31;
const EN_REST_WAIT_MASK: u32 = 0xf << 20;
const EN_FEW_WAIT_MASK: u32 = 0xf << 16;
const CLK_DIS_WAIT_MASK: u32 = 0xf << 12;
const SW_OVERRIDE_MASK: u32 = 1 << 2;
const HW_CONTROL_MASK: u32 = 1 << 1;
const SW_COLLAPSE_MASK: u32 = 1 << 0;

// CFG_GDSCR
const GDSC_POWER_UP_COMPLETE: u32 = 1 << 16;
const GDSC_POWER_DOWN_COMPLETE: u32 = 1 << 15;
const GDSC_RETAIN_FF_ENABLE: u32 = 1 << 11;
const CFG_GDSCR_OFFSET: u32 = 0x4;

// Wait 2^n CXO cycles between all states. Here, n=2 (4 cycles).
const EN_REST_WAIT_VAL: u32 = 0x2;
const EN_FEW_WAIT_VAL: u32 = 0x8;
const CLK_DIS_WAIT_VAL: u32 = 0x2;

const EN_REST_WAIT_SHIFT: u32 = 20;
const EN_FEW_WAIT_SHIFT: u32 = 16;
const CLK_DIS_WAIT_SHIFT: u32 = 12;

const STATUS_POLL_TIMEOUT_US: u64 = 2000;
const TIMEOUT_US: u64 = 500;

// Powerdomain allowable state bitfields.
pub const PWRSTS_OFF: u8 = 1 << 0;
// There is no SW control to transition a GDSC into PWRSTS_RET. This
// happens in HW when the parent domain goes down to a low power state.
pub const PWRSTS_RET: u8 = 1 << 1;
pub const PWRSTS_ON: u8 = 1 << 2;
pub const PWRSTS_OFF_ON: u8 = PWRSTS_OFF | PWRSTS_ON;
pub const PWRSTS_RET_ON: u8 = PWRSTS_RET | PWRSTS_ON;

pub const VOTABLE: u16 = 1 << 0;
pub const HW_CTRL: u16 = 1 << 2;
pub const POLL_CFG_GDSCR: u16 = 1 << 5;
pub const ALWAYS_ON: u16 = 1 << 6;
pub const RETAIN_FF_ENABLE: u16 = 1 << 7;

/// A switch, Linux's `struct gdsc` without the run-time parts.
pub struct GdscDesc {
    pub gdscr: u32,
    pub name: &'static str,
    pub pwrsts: u8,
    pub flags: u16,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum GdscStatus {
    Off,
    On,
}

/// A registered switch: the operations of its power domain.
pub struct Gdsc {
    sc: &'static GdscDesc,
    regmap: Regmap,
}

impl Gdsc {
    /// Set the switch up and make its power domain, Linux's `gdsc_init`.
    pub fn init(sc: &'static GdscDesc, regmap: Regmap) -> Result<GenericPmDomain> {
        let gdsc = Arc::new(Gdsc { sc, regmap });

        // Disable HW trigger: collapse/restore occur based on registers
        // writes. Disable SW override: Use hardware state-machine for
        // sequencing. Configure wait time between states.
        let mask = HW_CONTROL_MASK
            | SW_OVERRIDE_MASK
            | EN_REST_WAIT_MASK
            | EN_FEW_WAIT_MASK
            | CLK_DIS_WAIT_MASK;
        let val = EN_REST_WAIT_VAL << EN_REST_WAIT_SHIFT
            | EN_FEW_WAIT_VAL << EN_FEW_WAIT_SHIFT
            | CLK_DIS_WAIT_VAL << CLK_DIS_WAIT_SHIFT;
        gdsc.regmap.update_bits(sc.gdscr, mask, val)?;

        // Force gdsc ON if only ON state is supported.
        if sc.pwrsts == PWRSTS_ON {
            gdsc.toggle_logic(GdscStatus::On, false)?;
        }

        let mut on = gdsc.check_status(GdscStatus::On)?;
        if on {
            // Votable GDSCs can be ON due to Vote from other masters. If
            // a Votable GDSC is ON, make sure we have a Vote.
            if sc.flags & VOTABLE != 0 {
                gdsc.update_collapse_bit(false)?;
            }

            // Make sure the retain bit is set if the GDSC is already on,
            // otherwise we end up turning off the GDSC and destroying all
            // the register contents that we thought we were saving.
            if sc.flags & RETAIN_FF_ENABLE != 0 {
                gdsc.retain_ff_on();
            }

            // Turn on HW trigger mode if supported.
            if sc.flags & HW_CTRL != 0 {
                gdsc.hwctrl(true)?;
            }
        } else if sc.flags & ALWAYS_ON != 0 {
            // If ALWAYS_ON GDSCs are not ON, turn them ON.
            gdsc.power_on()?;
            on = true;
        }

        let domain = GenericPmDomain::new(sc.name, gdsc, !on)?;
        if sc.flags & ALWAYS_ON != 0 {
            // GENPD_FLAG_ALWAYS_ON: a user that is never dropped.
            domain.get()?;
        }
        Ok(domain)
    }

    /// Whether the switch is in `status`, Linux's `gdsc_check_status`.
    fn check_status(&self, status: GdscStatus) -> Result<bool> {
        let poll_cfg = self.sc.flags & POLL_CFG_GDSCR != 0;
        let reg = if poll_cfg {
            self.sc.gdscr + CFG_GDSCR_OFFSET
        } else {
            self.sc.gdscr
        };
        let val = self.regmap.read(reg)?;
        Ok(match (poll_cfg, status) {
            (true, GdscStatus::On) => val & GDSC_POWER_UP_COMPLETE != 0,
            (true, GdscStatus::Off) => val & GDSC_POWER_DOWN_COMPLETE != 0,
            (false, GdscStatus::On) => val & PWR_ON_MASK != 0,
            (false, GdscStatus::Off) => val & PWR_ON_MASK == 0,
        })
    }

    fn hwctrl(&self, en: bool) -> Result {
        let val = if en { HW_CONTROL_MASK } else { 0 };
        self.regmap.update_bits(self.sc.gdscr, HW_CONTROL_MASK, val)
    }

    fn poll_status(&self, status: GdscStatus) -> Result {
        let start = Instant::<Monotonic>::now();
        loop {
            if self.check_status(status)? {
                return Ok(());
            }
            if start.elapsed() >= Delta::from_micros(STATUS_POLL_TIMEOUT_US as i64) {
                break;
            }
        }
        if self.check_status(status)? {
            Ok(())
        } else {
            Err(ETIMEDOUT)
        }
    }

    fn update_collapse_bit(&self, val: bool) -> Result {
        let mask = SW_COLLAPSE_MASK;
        self.regmap
            .update_bits(self.sc.gdscr, mask, if val { mask } else { 0 })
    }

    fn toggle_logic(&self, status: GdscStatus, wait: bool) -> Result {
        self.update_collapse_bit(status == GdscStatus::Off)?;

        // If disabling votable gdscs, don't poll on status.
        if self.sc.flags & VOTABLE != 0 && status == GdscStatus::Off && !wait {
            // Add a short delay here to ensure that an enable right after
            // it was disabled does not put it in an unknown state.
            udelay(Delta::from_micros(TIMEOUT_US as i64));
            return Ok(());
        }

        let ret = self.poll_status(status);
        if ret.is_err() {
            pr_warn!(
                "{} status stuck at 'o{}'\n",
                self.sc.name,
                if status == GdscStatus::Off { "n" } else { "ff" }
            );
        }
        ret
    }

    fn retain_ff_on(&self) {
        let mask = GDSC_RETAIN_FF_ENABLE;
        let _ = self.regmap.update_bits(self.sc.gdscr, mask, mask);
    }
}

impl PowerDomainOps for Gdsc {
    fn power_on(&self) -> Result {
        if self.sc.pwrsts == PWRSTS_ON {
            return Ok(());
        }

        self.toggle_logic(GdscStatus::On, false)?;

        // If clocks to this power domain were already on, they will take
        // an additional 4 clock cycles to re-enable after the power
        // domain is enabled. Delay to account for this. A delay is also
        // needed to ensure clocks are not enabled within 400ns of
        // enabling power to the memories.
        udelay(Delta::from_micros(1));

        if self.sc.flags & RETAIN_FF_ENABLE != 0 {
            self.retain_ff_on();
        }

        // Turn on HW trigger mode if supported.
        if self.sc.flags & HW_CTRL != 0 {
            self.hwctrl(true)?;
            // Wait for the GDSC to go through a power down and up cycle.
            // In case a firmware ends up polling status bits for the
            // gdsc, it might read an 'on' status before the GDSC can
            // finish the power cycle. We wait 1us before returning to
            // ensure the firmware can't immediately poll the status bits.
            udelay(Delta::from_micros(1));
        }
        Ok(())
    }

    fn power_off(&self) -> Result {
        if self.sc.pwrsts == PWRSTS_ON {
            return Ok(());
        }

        // Turn off HW trigger mode if supported.
        if self.sc.flags & HW_CTRL != 0 {
            self.hwctrl(false)?;
            // Wait for the GDSC to go through a power down and up cycle.
            // In case we end up polling status bits for the gdsc before
            // the power cycle is completed it might read an 'on' status
            // wrongly.
            udelay(Delta::from_micros(1));
            self.poll_status(GdscStatus::On)?;
        }

        // If the GDSC supports only a Retention state, apart from ON,
        // leave it in ON state. There is no SW control to transition the
        // GDSC into Retention state. This happens in HW when the parent
        // domain goes down to a Low power state.
        if self.sc.pwrsts == PWRSTS_RET_ON {
            return Ok(());
        }

        self.toggle_logic(GdscStatus::Off, false)
    }
}
