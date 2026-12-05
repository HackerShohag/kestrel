// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2013, 2018, The Linux Foundation. All rights reserved.

// Translated from Linux 7.3.5's drivers/clk/qcom/clk-rcg2.c and
// clk-rcg.h (GPL-2.0), onto kestrel-rfl.

//! Root clock generators (RCG2): a clock controller's muxes with a
//! half-integer divider and an M/N counter, set from a table of the
//! frequencies they can make.
//!
//! The variants the SDM845 needs: the plain one (`clk_rcg2_ops`, the
//! table's next rate up), floor (`clk_rcg2_floor_ops`, next rate down),
//! general purpose (`clk_rcg2_gp_ops`, any M/N), shared
//! (`clk_rcg2_shared_ops`: parked on a safe source while off, since
//! others may use the same RCG) and dynamic frequency scaling (the QUP
//! serial engines' RCGs, whose rate the engines pick from hardware
//! tables). Duty cycle control and the multi-configuration tables are
//! left out.

use alloc::vec::Vec;

use kernel::clk::provider::{ClkHw, ClkOps, RateRequest, flags::CLK_SET_RATE_PARENT};
use kernel::prelude::*;
use kernel::regmap::Regmap;
use kernel::sync::SpinLock;
use kernel::time::Delta;
use kernel::time::delay::udelay;

use crate::common::{
    FreqTbl, InitDesc, ParentMap, qcom_find_freq, qcom_find_freq_floor, qcom_find_src_index,
};

const CMD_REG: u32 = 0x0;
const CMD_UPDATE: u32 = 1 << 0;
const CMD_ROOT_EN: u32 = 1 << 1;
const CMD_ROOT_OFF: u32 = 1 << 31;

const CFG_REG: u32 = 0x4;
const CFG_SRC_DIV_SHIFT: u32 = 0;
const CFG_SRC_SEL_SHIFT: u32 = 8;
const CFG_SRC_SEL_MASK: u32 = 0x7 << CFG_SRC_SEL_SHIFT;
const CFG_MODE_SHIFT: u32 = 12;
const CFG_MODE_MASK: u32 = 0x3 << CFG_MODE_SHIFT;
const CFG_MODE_DUAL_EDGE: u32 = 0x2 << CFG_MODE_SHIFT;
const CFG_HW_CLK_CTRL_MASK: u32 = 1 << 20;

const M_REG: u32 = 0x8;
const N_REG: u32 = 0xc;
const D_REG: u32 = 0x10;

// Dynamic Frequency Scaling.
const MAX_PERF_LEVEL: usize = 8;
const SE_CMD_DFSR_OFFSET: u32 = 0x14;
const SE_CMD_DFS_EN: u32 = 1 << 0;
const fn se_perf_dfsr(level: u32) -> u32 {
    0x1c + 0x4 * level
}
const fn se_perf_m_dfsr(level: u32) -> u32 {
    0x5c + 0x4 * level
}
const fn se_perf_n_dfsr(level: u32) -> u32 {
    0x9c + 0x4 * level
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FreqPolicy {
    Floor,
    Ceil,
}

/// Which of Linux's RCG2 ops an RCG uses.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Rcg2Ops {
    /// `clk_rcg2_ops`.
    Normal,
    /// `clk_rcg2_floor_ops`.
    Floor,
    /// `clk_rcg2_gp_ops`.
    Gp,
    /// `clk_rcg2_shared_ops`.
    Shared,
}

/// A root clock generator, Linux's `struct clk_rcg2`.
pub struct Rcg2Desc {
    pub cmd_rcgr: u32,
    pub mnd_width: u8,
    pub hid_width: u8,
    pub safe_src_index: u8,
    pub parent_map: &'static [ParentMap],
    pub freq_tbl: &'static [FreqTbl],
    pub cfg_off: u8,
    pub hw_clk_ctrl: bool,
    pub init: InitDesc,
    pub ops: Rcg2Ops,
}

impl Rcg2Desc {
    fn cfg_offset(&self) -> u32 {
        self.cmd_rcgr + u32::from(self.cfg_off) + CFG_REG
    }
    fn m_offset(&self) -> u32 {
        self.cmd_rcgr + u32::from(self.cfg_off) + M_REG
    }
    fn n_offset(&self) -> u32 {
        self.cmd_rcgr + u32::from(self.cfg_off) + N_REG
    }
    fn d_offset(&self) -> u32 {
        self.cmd_rcgr + u32::from(self.cfg_off) + D_REG
    }
    fn num_parents(&self) -> usize {
        self.init.parents.len()
    }
}

/// A registered RCG2.
pub struct Rcg2 {
    rcg: &'static Rcg2Desc,
    regmap: Regmap,
    /// Whether it runs in dynamic frequency scaling mode.
    dfs: bool,
    /// A shared RCG's configuration while it is off.
    parked_cfg: SpinLock<u32>,
    /// The frequencies read from the DFS hardware tables, once read.
    dfs_tbl: SpinLock<Option<Vec<FreqTbl>>>,
    /// Its clock, to look at its parents.
    hw: SpinLock<Option<ClkHw>>,
}

fn calc_rate(rate: u64, m: u32, n: u32, mode: u32, hid_div: u32) -> u64 {
    let mut rate = rate;
    if hid_div != 0 {
        rate = rate * 2 / u64::from(hid_div + 1);
    }
    if mode != 0 && n != 0 {
        rate = rate * u64::from(m) / u64::from(n);
    }
    rate
}

fn convert_to_reg_val(f: &mut FreqTbl) {
    f.pre_div = (f.pre_div * 2).wrapping_sub(1);
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a
}

/// Work out M, N and the pre-divider for `rate` from `parent_rate`,
/// Linux's `clk_rcg2_calc_mnd`.
fn clk_rcg2_calc_mnd(parent_rate: u64, rate: u64, f: &mut FreqTbl, mnd_max: u64, pre_div_max: u64) {
    let mut i = 2;
    let mut pre_div = 1u64;
    let mut n = 1u64;
    let mut n_candidate = 1u64;

    let rates_gcd = gcd(parent_rate, rate).max(1);
    let mut m = rate / rates_gcd;
    let mut scaled_parent_rate = parent_rate / rates_gcd;
    while scaled_parent_rate > (mnd_max + m) * pre_div_max {
        // We're exceeding divisor's range, trying lower scale.
        if m > 1 {
            m -= 1;
            scaled_parent_rate = scaled_parent_rate * m / (m + 1);
        } else {
            // Cannot lower scale, just set max divisor values.
            f.n = (mnd_max + m) as u16;
            f.pre_div = pre_div_max as u8;
            f.m = m as u16;
            return;
        }
    }

    let n_max = m + mnd_max;

    while scaled_parent_rate > 1 {
        while scaled_parent_rate.is_multiple_of(i) {
            n_candidate *= i;
            if n_candidate < n_max {
                n = n_candidate;
            } else if pre_div * i < pre_div_max {
                pre_div *= i;
            }
            // Linux's clk_rcg2_split_div is empty: nothing else.
            scaled_parent_rate /= i;
        }
        i += 1;
    }

    f.m = m as u16;
    f.n = n as u16;
    f.pre_div = if pre_div > 1 { pre_div as u8 } else { 0 };
}

impl Rcg2 {
    /// An RCG2 of `rcg`; `dfs` if it may run in dynamic frequency
    /// scaling mode, which the hardware decides (`clk_rcg2_enable_dfs`).
    pub fn new(rcg: &'static Rcg2Desc, regmap: Regmap, dfs: bool) -> Result<Rcg2> {
        let dfs = dfs && {
            let val = regmap
                .read(rcg.cmd_rcgr + SE_CMD_DFSR_OFFSET)
                .map_err(|_| EINVAL)?;
            val & SE_CMD_DFS_EN != 0
        };
        Ok(Rcg2 {
            rcg,
            regmap,
            dfs,
            parked_cfg: kernel::sync::SpinLock::__new(0),
            dfs_tbl: kernel::sync::SpinLock::__new(None),
            hw: kernel::sync::SpinLock::__new(None),
        })
    }

    /// Learn its clock, once registered.
    pub fn set_hw(&self, hw: &ClkHw) {
        *self.hw.lock() = Some(hw.clone());
    }

    /// What Linux's framework calls after registering: a shared RCG
    /// parks (`clk_rcg2_shared_init`).
    pub fn init(&self) {
        if self.rcg.ops == Rcg2Ops::Shared && !self.dfs {
            self.shared_disable();
        }
    }

    fn hw(&self) -> Option<ClkHw> {
        self.hw.lock().clone()
    }

    fn is_enabled_hw(&self) -> bool {
        self.regmap
            .read(self.rcg.cmd_rcgr + CMD_REG)
            .is_ok_and(|cmd| cmd & CMD_ROOT_OFF == 0)
    }

    /// Whether the framework has it enabled (`clk_hw_is_enabled` of a
    /// clock without `is_enabled`).
    fn hw_is_enabled(&self) -> bool {
        self.hw().is_some_and(|hw| hw.is_enabled())
    }

    fn get_parent_cfg(&self, cfg: u32) -> u8 {
        let cfg = (cfg & CFG_SRC_SEL_MASK) >> CFG_SRC_SEL_SHIFT;
        self.rcg
            .parent_map
            .iter()
            .take(self.rcg.num_parents())
            .position(|entry| u32::from(entry.cfg) == cfg)
            .unwrap_or(0) as u8
    }

    fn get_parent_hw(&self) -> u8 {
        match self.regmap.read(self.rcg.cfg_offset()) {
            Ok(cfg) => self.get_parent_cfg(cfg),
            Err(_) => 0,
        }
    }

    fn update_config(&self) -> Result {
        self.regmap
            .update_bits(self.rcg.cmd_rcgr + CMD_REG, CMD_UPDATE, CMD_UPDATE)?;

        for _ in 0..500 {
            let cmd = self.regmap.read(self.rcg.cmd_rcgr + CMD_REG)?;
            if cmd & CMD_UPDATE == 0 {
                return Ok(());
            }
            udelay(Delta::from_micros(1));
        }

        pr_warn!(
            "{}: rcg didn't update its configuration.\n",
            self.rcg.init.name
        );
        Err(EBUSY)
    }

    fn set_parent_hw(&self, index: u8) -> Result {
        let entry = self.rcg.parent_map.get(index as usize).ok_or(EINVAL)?;
        let cfg = u32::from(entry.cfg) << CFG_SRC_SEL_SHIFT;
        self.regmap
            .update_bits(self.rcg.cfg_offset(), CFG_SRC_SEL_MASK, cfg)?;
        self.update_config()
    }

    fn recalc_cfg(&self, parent_rate: u64, cfg: u32) -> u64 {
        let rcg = self.rcg;
        let (mut m, mut n, mut mode) = (0, 0, 0);
        if rcg.mnd_width != 0 {
            let mask = (1u32 << rcg.mnd_width) - 1;
            m = self.regmap.read(rcg.m_offset()).unwrap_or(0) & mask;
            n = !self.regmap.read(rcg.n_offset()).unwrap_or(0) & mask;
            n = n.wrapping_add(m);
            mode = (cfg & CFG_MODE_MASK) >> CFG_MODE_SHIFT;
        }
        let mask = (1u32 << rcg.hid_width) - 1;
        let hid_div = (cfg >> CFG_SRC_DIV_SHIFT) & mask;
        calc_rate(parent_rate, m, n, mode, hid_div)
    }

    fn recalc_hw(&self, parent_rate: u64) -> u64 {
        let cfg = self.regmap.read(self.rcg.cfg_offset()).unwrap_or(0);
        self.recalc_cfg(parent_rate, cfg)
    }

    fn freq_tbl(&self) -> Vec<FreqTbl> {
        match &*self.dfs_tbl.lock() {
            Some(table) => table.clone(),
            None => self.rcg.freq_tbl.to_vec(),
        }
    }

    fn freq_tbl_determine_rate(
        &self,
        f: &[FreqTbl],
        req: &mut RateRequest,
        policy: FreqPolicy,
    ) -> Result {
        let rate = req.rate;
        let f = match policy {
            FreqPolicy::Floor => qcom_find_freq_floor(f, rate),
            FreqPolicy::Ceil => qcom_find_freq(f, rate),
        }
        .ok_or(EINVAL)?;

        let index = qcom_find_src_index(self.rcg.parent_map, self.rcg.num_parents(), f.src)?;

        let hw = self.hw().ok_or(EINVAL)?;
        let p = hw.parent_by_index(index).ok_or(EINVAL)?;
        let rate = if self.rcg.init.flags & CLK_SET_RATE_PARENT != 0 {
            let mut rate = f.freq;
            if f.pre_div != 0 {
                if rate == 0 {
                    rate = req.rate;
                }
                rate /= 2;
                rate *= u64::from(f.pre_div) + 1;
            }
            if f.n != 0 && f.m != 0 {
                rate = rate * u64::from(f.n) / u64::from(f.m);
            }
            rate
        } else {
            p.get_rate()
        };
        req.best_parent = Some(index as u8);
        req.best_parent_rate = rate;
        req.rate = f.freq;
        Ok(())
    }

    fn determine_gp_rate(&self, req: &mut RateRequest) -> Result {
        let rcg = self.rcg;
        let mnd_max = (1u64 << rcg.mnd_width) - 1;
        let hid_max = (1u64 << rcg.hid_width) - 1;
        let parent_rate = self
            .hw()
            .and_then(|hw| hw.parent())
            .map_or(0, |parent| parent.get_rate());
        if parent_rate == 0 {
            return Err(EINVAL);
        }
        let mut f = FreqTbl::default();
        clk_rcg2_calc_mnd(parent_rate, req.rate, &mut f, mnd_max, hid_max / 2);
        convert_to_reg_val(&mut f);
        req.rate = calc_rate(
            parent_rate,
            u32::from(f.m),
            u32::from(f.n),
            u32::from(f.n),
            u32::from(f.pre_div),
        );
        Ok(())
    }

    fn configure_parent(&self, src: u8, cfg: &mut u32) -> Result {
        let index = qcom_find_src_index(self.rcg.parent_map, self.rcg.num_parents(), src)?;
        *cfg &= !CFG_SRC_SEL_MASK;
        *cfg |= u32::from(self.rcg.parent_map[index].cfg) << CFG_SRC_SEL_SHIFT;
        Ok(())
    }

    fn configure_mnd(&self, f: &FreqTbl, cfg_out: &mut u32) -> Result {
        let rcg = self.rcg;
        if rcg.mnd_width != 0 && f.n != 0 {
            let mask = (1u32 << rcg.mnd_width) - 1;
            let (m, n) = (u32::from(f.m), u32::from(f.n));
            self.regmap.update_bits(rcg.m_offset(), mask, m)?;
            self.regmap
                .update_bits(rcg.n_offset(), mask, !(n.wrapping_sub(m)))?;

            // Calculate 2d value.
            let n_minus_m = n.wrapping_sub(m) * 2;
            // clamp_t(u32, d_val, m, n_minus_m), as Linux computes it.
            let d_val = n.max(m).min(n_minus_m);
            let not2d_val = !d_val & mask;
            self.regmap.update_bits(rcg.d_offset(), mask, not2d_val)?;
        }

        let mask = ((1u32 << rcg.hid_width) - 1) | CFG_MODE_MASK | CFG_HW_CLK_CTRL_MASK;
        let mut cfg = u32::from(f.pre_div) << CFG_SRC_DIV_SHIFT;
        if rcg.mnd_width != 0 && f.n != 0 && f.m != f.n {
            cfg |= CFG_MODE_DUAL_EDGE;
        }
        if rcg.hw_clk_ctrl {
            cfg |= CFG_HW_CLK_CTRL_MASK;
        }

        *cfg_out &= !mask;
        *cfg_out |= cfg;
        Ok(())
    }

    fn configure_into(&self, f: &FreqTbl, cfg: &mut u32) -> Result {
        self.configure_parent(f.src, cfg)?;
        self.configure_mnd(f, cfg)
    }

    fn configure(&self, f: &FreqTbl) -> Result {
        let mut cfg = self.regmap.read(self.rcg.cfg_offset())?;
        self.configure_into(f, &mut cfg)?;
        self.regmap.write(self.rcg.cfg_offset(), cfg)?;
        self.update_config()
    }

    fn configure_gp(&self, f: &FreqTbl) -> Result {
        let mut cfg = self.regmap.read(self.rcg.cfg_offset())?;
        self.configure_mnd(f, &mut cfg)?;
        self.regmap.write(self.rcg.cfg_offset(), cfg)?;
        self.update_config()
    }

    fn find(&self, rate: u64, policy: FreqPolicy) -> Result<FreqTbl> {
        let table = self.freq_tbl();
        let f = match policy {
            FreqPolicy::Floor => qcom_find_freq_floor(&table, rate),
            FreqPolicy::Ceil => qcom_find_freq(&table, rate),
        };
        f.copied().ok_or(EINVAL)
    }

    fn set_rate_policy(&self, rate: u64, policy: FreqPolicy) -> Result {
        let f = self.find(rate, policy)?;
        self.configure(&f)
    }

    fn set_gp_rate(&self, rate: u64, parent_rate: u64) -> Result {
        let rcg = self.rcg;
        let mnd_max = (1u64 << rcg.mnd_width) - 1;
        let hid_max = (1u64 << rcg.hid_width) - 1;
        let mut f = FreqTbl::default();
        clk_rcg2_calc_mnd(parent_rate, rate, &mut f, mnd_max, hid_max / 2);
        convert_to_reg_val(&mut f);
        self.configure_gp(&f)
    }

    fn set_force_enable(&self) -> Result {
        self.regmap
            .update_bits(self.rcg.cmd_rcgr + CMD_REG, CMD_ROOT_EN, CMD_ROOT_EN)?;

        // Wait for RCG to turn ON.
        for _ in 0..500 {
            if self.is_enabled_hw() {
                return Ok(());
            }
            udelay(Delta::from_micros(1));
        }

        pr_err!("{}: RCG did not turn on\n", self.rcg.init.name);
        Err(ETIMEDOUT)
    }

    fn clear_force_enable(&self) -> Result {
        self.regmap
            .update_bits(self.rcg.cmd_rcgr + CMD_REG, CMD_ROOT_EN, 0)
    }

    fn shared_set_rate(&self, rate: u64, policy: FreqPolicy) -> Result {
        let f = self.find(rate, policy)?;

        // In case clock is disabled, update the M, N and D registers,
        // cache the CFG value in parked_cfg and don't hit the update bit
        // of CMD register.
        if !self.hw_is_enabled() {
            let mut parked = *self.parked_cfg.lock();
            self.configure_into(&f, &mut parked)?;
            *self.parked_cfg.lock() = parked;
            return Ok(());
        }

        self.set_force_enable()?;
        self.configure(&f)?;
        self.clear_force_enable()
    }

    fn shared_enable(&self) -> Result {
        // Set the update bit because required configuration has already
        // been written in clk_rcg2_shared_set_rate().
        self.set_force_enable()?;
        let parked = *self.parked_cfg.lock();
        self.regmap.write(self.rcg.cmd_rcgr + CFG_REG, parked)?;
        self.update_config()?;
        self.clear_force_enable()
    }

    fn shared_disable(&self) {
        // Store current configuration as switching to safe source would
        // clear the SRC and DIV of CFG register.
        if let Ok(cfg) = self.regmap.read(self.rcg.cmd_rcgr + CFG_REG) {
            *self.parked_cfg.lock() = cfg;
        }

        // Park the RCG at a safe configuration - sourced off of safe
        // source. Force enable and disable the RCG while configuring it
        // to safeguard against any update signal coming from the
        // downstream clock. The current parent is still prepared and
        // enabled at this point, and the safe source is always on while
        // application processor subsystem is online. Therefore, the RCG
        // can safely switch its parent.
        let _ = self.set_force_enable();
        let _ = self.regmap.write(
            self.rcg.cmd_rcgr + CFG_REG,
            u32::from(self.rcg.safe_src_index) << CFG_SRC_SEL_SHIFT,
        );
        let _ = self.update_config();
        let _ = self.clear_force_enable();
    }

    fn dfs_populate_freq(&self, l: u32) -> FreqTbl {
        let rcg = self.rcg;
        let mut f = FreqTbl::default();
        let cfg = self
            .regmap
            .read(rcg.cmd_rcgr + se_perf_dfsr(l))
            .unwrap_or(0);
        let mask = (1u32 << rcg.hid_width) - 1;
        f.pre_div = 1;
        if cfg & mask != 0 {
            f.pre_div = (cfg & mask) as u8;
        }
        let src = (cfg & CFG_SRC_SEL_MASK) >> CFG_SRC_SEL_SHIFT;

        let mut prate = 0;
        if let Some(hw) = self.hw() {
            for (i, entry) in rcg.parent_map.iter().take(rcg.num_parents()).enumerate() {
                if u32::from(entry.cfg) == src {
                    f.src = entry.src;
                    prate = hw.parent_by_index(i).map_or(0, |parent| parent.get_rate());
                }
            }
        }

        let mode = (cfg & CFG_MODE_MASK) >> CFG_MODE_SHIFT;
        if mode != 0 {
            let mask = (1u32 << rcg.mnd_width) - 1;
            let m = self
                .regmap
                .read(rcg.cmd_rcgr + se_perf_m_dfsr(l))
                .unwrap_or(0)
                & mask;
            f.m = m as u16;
            let n = !self
                .regmap
                .read(rcg.cmd_rcgr + se_perf_n_dfsr(l))
                .unwrap_or(0)
                & mask;
            f.n = n.wrapping_add(m) as u16;
        }

        f.freq = calc_rate(
            prate,
            u32::from(f.m),
            u32::from(f.n),
            mode,
            u32::from(f.pre_div),
        );
        f
    }

    fn dfs_recalc_rate(&self, parent_rate: u64) -> u64 {
        let rcg = self.rcg;
        let level = (self
            .regmap
            .read(rcg.cmd_rcgr + SE_CMD_DFSR_OFFSET)
            .unwrap_or(0)
            & 0x1e)
            >> 1;

        if let Some(table) = &*self.dfs_tbl.lock() {
            return table.get(level as usize).map_or(0, |f| f.freq);
        }

        // Assume that parent_rate is actually the parent because we can't
        // do any better at figuring it out when the table hasn't been
        // populated yet. We only populate the table in determine_rate
        // because we can't guarantee the parents will be registered with
        // the framework until then.
        let cfg = self
            .regmap
            .read(rcg.cmd_rcgr + se_perf_dfsr(level))
            .unwrap_or(0);
        let mask = (1u32 << rcg.hid_width) - 1;
        let pre_div = if cfg & mask != 0 { cfg & mask } else { 1 };
        let mode = (cfg & CFG_MODE_MASK) >> CFG_MODE_SHIFT;
        let (mut m, mut n) = (0, 0);
        if mode != 0 {
            let mask = (1u32 << rcg.mnd_width) - 1;
            m = self
                .regmap
                .read(rcg.cmd_rcgr + se_perf_m_dfsr(level))
                .unwrap_or(0)
                & mask;
            n = !self
                .regmap
                .read(rcg.cmd_rcgr + se_perf_n_dfsr(level))
                .unwrap_or(0)
                & mask;
            n = n.wrapping_add(m);
        }
        calc_rate(parent_rate, m, n, mode, pre_div)
    }
}

impl ClkOps for Rcg2 {
    fn enable(&self) -> Result {
        if self.rcg.ops == Rcg2Ops::Shared && !self.dfs {
            return self.shared_enable();
        }
        Ok(())
    }

    fn disable(&self) {
        if self.rcg.ops == Rcg2Ops::Shared && !self.dfs {
            self.shared_disable();
        }
    }

    fn is_enabled(&self) -> Option<bool> {
        if self.rcg.ops == Rcg2Ops::Shared && !self.dfs {
            return None;
        }
        Some(self.is_enabled_hw())
    }

    fn get_parent(&self) -> u8 {
        if self.rcg.ops == Rcg2Ops::Shared && !self.dfs && !self.hw_is_enabled() {
            return self.get_parent_cfg(*self.parked_cfg.lock());
        }
        self.get_parent_hw()
    }

    fn set_parent(&self, index: u8) -> Result {
        if self.dfs {
            return Err(EINVAL);
        }
        if self.rcg.ops == Rcg2Ops::Shared && !self.hw_is_enabled() {
            let entry = self.rcg.parent_map.get(index as usize).ok_or(EINVAL)?;
            let mut parked = self.parked_cfg.lock();
            *parked &= !CFG_SRC_SEL_MASK;
            *parked |= u32::from(entry.cfg) << CFG_SRC_SEL_SHIFT;
            return Ok(());
        }
        self.set_parent_hw(index)
    }

    fn recalc_rate(&self, parent_rate: u64) -> u64 {
        if self.dfs {
            return self.dfs_recalc_rate(parent_rate);
        }
        if self.rcg.ops == Rcg2Ops::Shared && !self.hw_is_enabled() {
            return self.recalc_cfg(parent_rate, *self.parked_cfg.lock());
        }
        self.recalc_hw(parent_rate)
    }

    fn determine_rate(&self, req: &mut RateRequest, _flags: u32, _current: u64) -> Result {
        if self.dfs {
            if self.dfs_tbl.lock().is_none() {
                let table: Vec<FreqTbl> = (0..MAX_PERF_LEVEL as u32)
                    .map(|level| self.dfs_populate_freq(level))
                    .collect();
                *self.dfs_tbl.lock() = Some(table);
            }
            let table = self.freq_tbl();
            return self.freq_tbl_determine_rate(&table, req, FreqPolicy::Ceil);
        }
        match self.rcg.ops {
            Rcg2Ops::Normal | Rcg2Ops::Shared => {
                self.freq_tbl_determine_rate(self.rcg.freq_tbl, req, FreqPolicy::Ceil)
            }
            Rcg2Ops::Floor => {
                self.freq_tbl_determine_rate(self.rcg.freq_tbl, req, FreqPolicy::Floor)
            }
            Rcg2Ops::Gp => self.determine_gp_rate(req),
        }
    }

    fn set_rate(&self, rate: u64, parent_rate: u64) -> Result {
        if self.dfs {
            // The rate is the serial engine's to pick, in its own
            // registers.
            return Ok(());
        }
        match self.rcg.ops {
            Rcg2Ops::Normal => self.set_rate_policy(rate, FreqPolicy::Ceil),
            Rcg2Ops::Floor => self.set_rate_policy(rate, FreqPolicy::Floor),
            Rcg2Ops::Gp => self.set_gp_rate(rate, parent_rate),
            Rcg2Ops::Shared => self.shared_set_rate(rate, FreqPolicy::Ceil),
        }
    }

    fn set_rate_and_parent(&self, rate: u64, parent_rate: u64, _index: u8) -> Result {
        // The table entry names the parent: configuring it selects it.
        self.set_rate(rate, parent_rate)
    }
}
