// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2013, The Linux Foundation. All rights reserved.

// Translated from Linux 7.3.5's drivers/clk/qcom/clk-branch.c and
// clk-branch.h (GPL-2.0), onto kestrel-rfl.

//! Branch clocks: gates at the leaves of a clock controller's tree, with
//! a status bit that says whether the clock is really running.

use kernel::clk::provider::ClkOps;
use kernel::prelude::*;
use kernel::regmap::Regmap;
use kernel::time::Delta;
use kernel::time::delay::udelay;

use crate::common::{
    ClkRegmapDesc, InitDesc, clk_disable_regmap, clk_enable_regmap, clk_is_enabled_regmap,
};

/// Delay on disable.
pub const BRANCH_VOTED: u8 = 1 << 7;
/// pol: 1 = halt.
pub const BRANCH_HALT: u8 = 0;
pub const BRANCH_HALT_VOTED: u8 = BRANCH_HALT | BRANCH_VOTED;
/// pol: 0 = halt.
pub const BRANCH_HALT_ENABLE: u8 = 1;
pub const BRANCH_HALT_ENABLE_VOTED: u8 = BRANCH_HALT_ENABLE | BRANCH_VOTED;
/// No bit to check; just delay.
pub const BRANCH_HALT_DELAY: u8 = 2;
/// Don't check halt bit.
pub const BRANCH_HALT_SKIP: u8 = 3;

// Branch clock common bits for HLOS-owned clocks.
const CBCR_CLK_OFF: u32 = 1 << 31;
const CBCR_NOC_FSM_STATUS: u32 = 0x7 << 28;
const FSM_STATUS_ON: u32 = 1 << 1;

/// Which of Linux's branch ops a branch uses.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BranchOps {
    /// `clk_branch2_ops`.
    Branch2,
    /// `clk_branch2_aon_ops`: never disabled.
    Branch2Aon,
}

/// A branch clock, Linux's `struct clk_branch`.
pub struct BranchDesc {
    pub hwcg_reg: u32,
    pub halt_reg: u32,
    pub hwcg_bit: u8,
    pub halt_bit: u8,
    pub halt_check: u8,
    pub clkr: ClkRegmapDesc,
    pub init: InitDesc,
    pub ops: BranchOps,
}

/// A registered branch clock.
pub struct Branch {
    br: &'static BranchDesc,
    regmap: Regmap,
}

impl Branch {
    pub fn new(br: &'static BranchDesc, regmap: Regmap) -> Branch {
        Branch { br, regmap }
    }

    fn in_hwcg_mode(&self) -> bool {
        if self.br.hwcg_reg == 0 {
            return false;
        }
        self.regmap
            .read(self.br.hwcg_reg)
            .is_ok_and(|val| val & (1 << self.br.hwcg_bit) != 0)
    }

    fn check_halt2(&self, enabling: bool) -> bool {
        let invert = self.br.halt_check & BRANCH_HALT_ENABLE != 0;
        let mask = CBCR_NOC_FSM_STATUS | CBCR_CLK_OFF;
        let Ok(mut val) = self.regmap.read(self.br.halt_reg) else {
            return false;
        };

        if enabling {
            val &= mask;
            return (val & CBCR_CLK_OFF) == (if invert { CBCR_CLK_OFF } else { 0 })
                || (val & CBCR_NOC_FSM_STATUS) >> 28 == FSM_STATUS_ON;
        }
        (val & CBCR_CLK_OFF) == (if invert { 0 } else { CBCR_CLK_OFF })
    }

    fn wait(&self, enabling: bool) -> Result {
        let voted = self.br.halt_check & BRANCH_VOTED != 0;

        // Skip checking halt bit if we're explicitly ignoring the bit or
        // the clock is in hardware gated mode.
        if self.br.halt_check == BRANCH_HALT_SKIP || self.in_hwcg_mode() {
            return Ok(());
        }

        if self.br.halt_check == BRANCH_HALT_DELAY || (!enabling && voted) {
            udelay(Delta::from_micros(10));
        } else if self.br.halt_check == BRANCH_HALT_ENABLE
            || self.br.halt_check == BRANCH_HALT
            || (enabling && voted)
        {
            for _ in 0..200 {
                if self.check_halt2(enabling) {
                    return Ok(());
                }
                udelay(Delta::from_micros(1));
            }
            pr_warn!(
                "{} status stuck at 'o{}'\n",
                self.br.init.name,
                if enabling { "ff" } else { "n" }
            );
            return Err(EBUSY);
        }
        Ok(())
    }

    fn toggle(&self, en: bool) -> Result {
        if en {
            clk_enable_regmap(&self.regmap, &self.br.clkr)?;
        } else {
            clk_disable_regmap(&self.regmap, &self.br.clkr);
        }
        self.wait(en)
    }
}

impl ClkOps for Branch {
    fn enable(&self) -> Result {
        self.toggle(true)
    }

    fn disable(&self) {
        if self.br.ops == BranchOps::Branch2 {
            let _ = self.toggle(false);
        }
    }

    fn is_enabled(&self) -> Option<bool> {
        Some(clk_is_enabled_regmap(&self.regmap, &self.br.clkr))
    }
}
