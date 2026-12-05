// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2015, 2018, The Linux Foundation. All rights reserved.

// Translated from Linux 7.3.5's drivers/clk/qcom/clk-alpha-pll.c and
// clk-alpha-pll.h (GPL-2.0), onto kestrel-rfl: the Fabia PLLs, which are
// what the SDM845's clock controllers have.

//! Alpha PLLs: the clock controllers' phase-locked loops, with an integer
//! multiplier (L) and a fractional one (alpha), and post-dividers on
//! their outputs. Only the Fabia kind is translated, as fixed-rate PLLs
//! (`clk_alpha_pll_fixed_fabia_ops`) and post-dividers
//! (`clk_alpha_pll_postdiv_fabia_ops`).

use kernel::clk::provider::{ClkOps, RateRequest};
use kernel::prelude::*;
use kernel::regmap::Regmap;
use kernel::time::Delta;
use kernel::time::delay::udelay;

use crate::common::{ClkRegmapDesc, InitDesc, clk_disable_regmap, clk_enable_regmap};

// PLL_MODE bits.
const PLL_OUTCTRL: u32 = 1 << 0;
const PLL_RESET_N: u32 = 1 << 2;
const PLL_VOTE_FSM_ENA: u32 = 1 << 20;
const PLL_FSM_ENA: u32 = 1 << 20;
const PLL_ACTIVE_FLAG: u32 = 1 << 30;
const PLL_LOCK_DET: u32 = 1 << 31;

const PLL_STANDBY: u32 = 0x0;
const PLL_RUN: u32 = 0x1;
const PLL_OUT_MASK: u32 = 0x7;

const ALPHA_BITWIDTH: u32 = 32;

/// The Fabia PLL's register offsets (`clk_alpha_pll_regs[FABIA]`).
const FABIA_L_VAL: u32 = 0x04;
const FABIA_USER_CTL: u32 = 0x0c;
const FABIA_OPMODE: u32 = 0x2c;
const FABIA_FRAC: u32 = 0x38;
/// A Fabia PLL has no 40-bit alpha register: 16 bits of fraction.
const FABIA_ALPHA_WIDTH: u32 = 16;

/// A Fabia PLL, Linux's `struct clk_alpha_pll`.
pub struct AlphaPllDesc {
    pub offset: u32,
    pub clkr: ClkRegmapDesc,
    pub init: InitDesc,
}

/// A post-divider of a Fabia PLL, Linux's `struct clk_alpha_pll_postdiv`.
pub struct AlphaPllPostdivDesc {
    pub offset: u32,
    pub post_div_shift: u8,
    /// (register value, divider) pairs, Linux's `clk_div_table`.
    pub post_div_table: &'static [(u32, u32)],
    pub width: u8,
    pub init: InitDesc,
}

fn alpha_pll_calc_rate(prate: u64, l: u32, a: u32, alpha_width: u32) -> u64 {
    prate * u64::from(l) + ((prate * u64::from(a)) >> alpha_width.min(ALPHA_BITWIDTH))
}

fn alpha_pll_round_rate(rate: u64, prate: u64, alpha_width: u32) -> u64 {
    if prate == 0 {
        return 0;
    }
    let l = rate / prate;
    let remainder = rate % prate;
    if remainder == 0 {
        return rate;
    }
    // Upper ALPHA_BITWIDTH bits of Alpha.
    let shifted = remainder << alpha_width.min(ALPHA_BITWIDTH);
    let mut a = shifted / prate;
    if !shifted.is_multiple_of(prate) {
        a += 1;
    }
    alpha_pll_calc_rate(prate, l as u32, a as u32, alpha_width)
}

/// A registered Fabia PLL.
pub struct AlphaPll {
    pll: &'static AlphaPllDesc,
    regmap: Regmap,
}

impl AlphaPll {
    pub fn new(pll: &'static AlphaPllDesc, regmap: Regmap) -> AlphaPll {
        AlphaPll { pll, regmap }
    }

    fn mode(&self) -> u32 {
        self.pll.offset
    }

    fn wait_for_pll(&self, mask: u32, inverse: bool, action: &str) -> Result {
        // Pongo PLLs using a 32KHz reference can take upwards of 1500us
        // to lock.
        for _ in 0..1500 {
            let val = self.regmap.read(self.mode())?;
            let done = if inverse {
                val & mask == 0
            } else {
                val & mask == mask
            };
            if done {
                return Ok(());
            }
            udelay(Delta::from_micros(1));
        }
        pr_warn!("{} failed to {}!\n", self.pll.init.name, action);
        Err(ETIMEDOUT)
    }
}

impl ClkOps for AlphaPll {
    fn enable(&self) -> Result {
        let regmap = &self.regmap;
        let off = self.pll.offset;
        let val = regmap.read(self.mode())?;

        // If in FSM mode, just vote for it.
        if val & PLL_VOTE_FSM_ENA != 0 {
            clk_enable_regmap(regmap, &self.pll.clkr)?;
            return self.wait_for_pll(PLL_ACTIVE_FLAG, false, "enable");
        }

        let opmode_val = regmap.read(off + FABIA_OPMODE)?;

        // Skip If PLL is already running.
        if opmode_val & PLL_RUN != 0 && val & PLL_OUTCTRL != 0 {
            return Ok(());
        }

        regmap.update_bits(self.mode(), PLL_OUTCTRL, 0)?;
        regmap.write(off + FABIA_OPMODE, PLL_STANDBY)?;
        regmap.update_bits(self.mode(), PLL_RESET_N, PLL_RESET_N)?;
        regmap.write(off + FABIA_OPMODE, PLL_RUN)?;
        self.wait_for_pll(PLL_LOCK_DET, false, "enable")?;
        regmap.update_bits(off + FABIA_USER_CTL, PLL_OUT_MASK, PLL_OUT_MASK)?;
        regmap.update_bits(self.mode(), PLL_OUTCTRL, PLL_OUTCTRL)
    }

    fn disable(&self) {
        let regmap = &self.regmap;
        let off = self.pll.offset;
        let Ok(val) = regmap.read(self.mode()) else {
            return;
        };

        // If in FSM mode, just unvote it.
        if val & PLL_FSM_ENA != 0 {
            clk_disable_regmap(regmap, &self.pll.clkr);
            return;
        }

        if regmap.update_bits(self.mode(), PLL_OUTCTRL, 0).is_err() {
            return;
        }

        // Disable main outputs.
        if regmap
            .update_bits(off + FABIA_USER_CTL, PLL_OUT_MASK, 0)
            .is_err()
        {
            return;
        }

        // Place the PLL in STANDBY.
        let _ = regmap.write(off + FABIA_OPMODE, PLL_STANDBY);
    }

    fn is_enabled(&self) -> Option<bool> {
        Some(
            self.regmap
                .read(self.mode())
                .is_ok_and(|val| val & PLL_LOCK_DET != 0),
        )
    }

    fn recalc_rate(&self, parent_rate: u64) -> u64 {
        let off = self.pll.offset;
        let (Ok(l), Ok(frac)) = (
            self.regmap.read(off + FABIA_L_VAL),
            self.regmap.read(off + FABIA_FRAC),
        ) else {
            return 0;
        };
        alpha_pll_calc_rate(parent_rate, l, frac, FABIA_ALPHA_WIDTH)
    }

    fn determine_rate(&self, req: &mut RateRequest, _flags: u32, _current: u64) -> Result {
        // No VCO table on these PLLs: no clamping.
        req.rate = alpha_pll_round_rate(req.rate, req.best_parent_rate, FABIA_ALPHA_WIDTH);
        Ok(())
    }
}

/// A registered post-divider.
pub struct AlphaPllPostdiv {
    pll: &'static AlphaPllPostdivDesc,
    regmap: Regmap,
}

impl AlphaPllPostdiv {
    pub fn new(pll: &'static AlphaPllPostdivDesc, regmap: Regmap) -> AlphaPllPostdiv {
        AlphaPllPostdiv { pll, regmap }
    }

    /// The table's divider closest to `div` up and down, as Linux's
    /// `_div_round_closest` with a table.
    fn div_round_closest(&self, parent_rate: u64, rate: u64) -> u32 {
        let rate = rate.max(1);
        let up = parent_rate.div_ceil(rate) as u32;
        let down = (parent_rate / rate) as u32;
        let table = self.pll.post_div_table;
        let up = table
            .iter()
            .map(|&(_, div)| div)
            .filter(|&div| div >= up)
            .min()
            .unwrap_or_else(|| table.iter().map(|&(_, div)| div).max().unwrap_or(1));
        let down = table
            .iter()
            .map(|&(_, div)| div)
            .filter(|&div| div <= down)
            .max()
            .unwrap_or_else(|| table.iter().map(|&(_, div)| div).min().unwrap_or(1));
        let up_rate = parent_rate.div_ceil(u64::from(up.max(1)));
        let down_rate = parent_rate.div_ceil(u64::from(down.max(1)));
        if rate.abs_diff(up_rate) <= down_rate.abs_diff(rate) {
            up
        } else {
            down
        }
    }
}

impl ClkOps for AlphaPllPostdiv {
    fn recalc_rate(&self, parent_rate: u64) -> u64 {
        let Ok(val) = self.regmap.read(self.pll.offset + FABIA_USER_CTL) else {
            return 0;
        };
        let val = (val >> self.pll.post_div_shift) & ((1 << self.pll.width) - 1);
        let div = self
            .pll
            .post_div_table
            .iter()
            .find(|&&(v, _)| v == val)
            .map_or(1, |&(_, div)| div);
        parent_rate / u64::from(div)
    }

    fn determine_rate(&self, req: &mut RateRequest, _flags: u32, _current: u64) -> Result {
        // divider_determine_rate(..., CLK_DIVIDER_ROUND_CLOSEST), without
        // CLK_SET_RATE_PARENT: the parent keeps its rate.
        let div = self.div_round_closest(req.best_parent_rate, req.rate);
        req.rate = req.best_parent_rate.div_ceil(u64::from(div.max(1)));
        Ok(())
    }

    fn set_rate(&self, rate: u64, parent_rate: u64) -> Result {
        // If the PLL is in FSM mode, then treat set_rate callback as a
        // no-operation.
        let val = self.regmap.read(self.pll.offset)?;
        if val & PLL_VOTE_FSM_ENA != 0 {
            return Ok(());
        }

        let div = parent_rate.div_ceil(rate.max(1)) as u32;
        let val = self
            .pll
            .post_div_table
            .iter()
            .find(|&&(_, d)| d == div)
            .map_or(0, |&(v, _)| v);

        self.regmap.update_bits(
            self.pll.offset + FABIA_USER_CTL,
            ((1 << self.pll.width) - 1) << self.pll.post_div_shift,
            val << self.pll.post_div_shift,
        )
    }
}
