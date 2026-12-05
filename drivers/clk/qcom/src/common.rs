// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2013-2014, The Linux Foundation. All rights reserved.

// Translated from Linux 7.3.5's drivers/clk/qcom/common.c, common.h,
// clk-regmap.c and clk-regmap.h (GPL-2.0), onto kestrel-rfl.

//! What every Qualcomm clock controller shares: the descriptions of its
//! clocks, resets and power domains, and the probe that registers them
//! (`qcom_cc_really_probe`).
//!
//! Linux describes a controller with static C structures that the clock
//! framework then points into. Here the descriptions are static too
//! (`&'static` tables, generated from Linux's for each controller), and
//! registration makes a runtime clock object for each, holding its
//! description and the controller's register map. A clock names its
//! parents inside the controller by their clock names (Linux points at
//! their `clk_hw`).

use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::clk::provider::{self, ClkHw, ClkInitData, ClkOps, ParentData};
use kernel::device::property::FwNode;
use kernel::pm_domain::{self, GenericPmDomain};
use kernel::prelude::*;
use kernel::regmap::Regmap;

use crate::clk_alpha_pll::{AlphaPll, AlphaPllDesc, AlphaPllPostdiv, AlphaPllPostdivDesc};
use crate::clk_branch::{Branch, BranchDesc};
use crate::clk_rcg2::{Rcg2, Rcg2Desc};
use crate::gdsc::{Gdsc, GdscDesc};
use crate::reset::{QcomReset, QcomResetMap};

/// A parent of a clock in a table: another clock of the controller, by
/// name (Linux's `parent_hws`), or an input of the controller, by its
/// name in `clock-names` with a global clock name to fall back on
/// (Linux's `clk_parent_data`).
#[derive(Clone, Copy)]
pub enum ParentDesc {
    Hw(&'static str),
    Fw {
        fw_name: &'static str,
        name: &'static str,
    },
}

impl ParentDesc {
    fn data(self) -> ParentData {
        match self {
            ParentDesc::Hw(name) => ParentData::name(name),
            ParentDesc::Fw { fw_name, name } => ParentData::fw_name(fw_name, name),
        }
    }
}

/// A clock's static initialisation data, Linux's `struct clk_init_data`
/// without the ops, which the clock's kind gives.
pub struct InitDesc {
    pub name: &'static str,
    pub parents: &'static [ParentDesc],
    pub flags: u32,
}

/// The enable bit of a clock, Linux's `struct clk_regmap`.
pub struct ClkRegmapDesc {
    pub enable_reg: u32,
    pub enable_mask: u32,
    pub enable_is_inverted: bool,
}

impl ClkRegmapDesc {
    /// No enable bit.
    pub const NONE: ClkRegmapDesc = ClkRegmapDesc {
        enable_reg: 0,
        enable_mask: 0,
        enable_is_inverted: false,
    };
}

/// `clk_is_enabled_regmap`.
pub fn clk_is_enabled_regmap(regmap: &Regmap, rclk: &ClkRegmapDesc) -> bool {
    let Ok(val) = regmap.read(rclk.enable_reg) else {
        return false;
    };
    if rclk.enable_is_inverted {
        val & rclk.enable_mask == 0
    } else {
        val & rclk.enable_mask != 0
    }
}

/// `clk_enable_regmap`.
pub fn clk_enable_regmap(regmap: &Regmap, rclk: &ClkRegmapDesc) -> Result {
    let val = if rclk.enable_is_inverted {
        0
    } else {
        rclk.enable_mask
    };
    regmap.update_bits(rclk.enable_reg, rclk.enable_mask, val)
}

/// `clk_disable_regmap`.
pub fn clk_disable_regmap(regmap: &Regmap, rclk: &ClkRegmapDesc) {
    let val = if rclk.enable_is_inverted {
        rclk.enable_mask
    } else {
        0
    };
    let _ = regmap.update_bits(rclk.enable_reg, rclk.enable_mask, val);
}

/// One frequency an RCG can make, Linux's `struct freq_tbl`: the rate,
/// the source, the half-integer pre-divider as the register holds it
/// (2 × divider − 1), and the M/N counter values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FreqTbl {
    pub freq: u64,
    pub src: u8,
    pub pre_div: u8,
    pub m: u16,
    pub n: u16,
}

/// Linux's `F()`: `h2` is twice the pre-divider, so that 1.5 is 3.
pub const fn f(freq: u64, src: u8, h2: u8, m: u16, n: u16) -> FreqTbl {
    FreqTbl {
        freq,
        src,
        pre_div: if h2 == 0 { 0 } else { h2 - 1 },
        m,
        n,
    }
}

/// Which register value selects which source, Linux's
/// `struct parent_map`.
#[derive(Clone, Copy, Debug)]
pub struct ParentMap {
    pub src: u8,
    pub cfg: u8,
}

/// `qcom_find_freq`: the first frequency at or above `rate`, or the
/// fastest.
pub fn qcom_find_freq(f: &[FreqTbl], rate: u64) -> Option<&FreqTbl> {
    let first = f.first()?;
    if first.freq == 0 {
        return Some(first);
    }
    f.iter()
        .take_while(|entry| entry.freq != 0)
        .find(|entry| rate <= entry.freq)
        .or_else(|| f.iter().take_while(|entry| entry.freq != 0).last())
}

/// `qcom_find_freq_floor`: the last frequency at or below `rate`.
pub fn qcom_find_freq_floor(f: &[FreqTbl], rate: u64) -> Option<&FreqTbl> {
    let mut best = None;
    for entry in f.iter().take_while(|entry| entry.freq != 0) {
        if rate >= entry.freq {
            best = Some(entry);
        } else {
            break;
        }
    }
    best
}

/// `qcom_find_src_index`: the parent index of source `src`.
pub fn qcom_find_src_index(map: &[ParentMap], num_parents: usize, src: u8) -> Result<usize> {
    map.iter()
        .take(num_parents)
        .position(|entry| entry.src == src)
        .ok_or(ENOENT)
}

/// A clock of a controller's table.
pub enum QcomClk {
    Branch(&'static BranchDesc),
    Rcg2(&'static Rcg2Desc),
    AlphaPll(&'static AlphaPllDesc),
    AlphaPllPostdiv(&'static AlphaPllPostdivDesc),
}

impl QcomClk {
    fn init(&self) -> &'static InitDesc {
        match self {
            QcomClk::Branch(desc) => &desc.init,
            QcomClk::Rcg2(desc) => &desc.init,
            QcomClk::AlphaPll(desc) => &desc.init,
            QcomClk::AlphaPllPostdiv(desc) => &desc.init,
        }
    }
}

/// A controller's description, Linux's `struct qcom_cc_desc`.
pub struct QcomCcDesc {
    /// The clocks by their device tree index.
    pub clks: &'static [Option<QcomClk>],
    pub resets: &'static [QcomResetMap],
    /// The power domains by their device tree index.
    pub gdscs: &'static [Option<GdscDesc>],
    /// The RCGs that may run in dynamic frequency scaling mode, by name.
    pub dfs_rcgs: &'static [&'static str],
    /// The highest register.
    pub max_register: u32,
}

/// What a controller keeps registered while bound, removed at unbind as
/// Linux's `devm_` registrations are.
pub struct QcomCc {
    node: FwNode,
    clocks: Vec<ClkHw>,
}

impl Drop for QcomCc {
    fn drop(&mut self) {
        provider::del_provider(&self.node);
        kernel::reset::del_controller(&self.node);
        pm_domain::del_provider(&self.node);
        for hw in self.clocks.iter().rev() {
            provider::unregister(hw);
        }
    }
}

/// The clocks of the controller that the node's `protected-clocks` names:
/// clocks another processor owns, which are not registered at all, as
/// Linux's `qcom_cc_drop_protected` drops them. On some machines touching
/// their registers hangs the bus.
fn qcom_cc_drop_protected(node: &FwNode) -> Vec<u32> {
    let Ok(count) = node.property_count_elem::<u32>(c"protected-clocks") else {
        return Vec::new();
    };
    node.property_read_array_vec::<u32>(c"protected-clocks", count)
        .ok()
        .and_then(|guard| guard.optional())
        .map_or_else(Vec::new, |protected| protected.iter().copied().collect())
}

/// Register a controller's resets, power domains and clocks, and offer
/// them for its node: Linux's `qcom_cc_really_probe`. `parent_domain` is
/// the power domain the controller itself is in, which its power domains
/// become subdomains of.
pub fn qcom_cc_really_probe(
    node: &FwNode,
    desc: &'static QcomCcDesc,
    regmap: &Regmap,
    parent_domain: Option<&GenericPmDomain>,
) -> Result<QcomCc> {
    let mut cc = QcomCc {
        node: node.clone(),
        clocks: Vec::new(),
    };

    kernel::reset::add_controller(
        node,
        Arc::new(QcomReset {
            regmap: regmap.clone(),
            reset_map: desc.resets,
        }),
        desc.resets.len() as u64,
    );

    if !desc.gdscs.is_empty() {
        let mut domains = Vec::new();
        for gdsc in desc.gdscs {
            let domain = match gdsc {
                Some(gdsc) => Some(Gdsc::init(gdsc, regmap.clone())?),
                None => None,
            };
            domains.push(domain);
        }
        // Add subdomains.
        if let Some(parent) = parent_domain {
            for domain in domains.iter().flatten() {
                parent.add_subdomain(domain)?;
            }
        }
        pm_domain::add_provider_onecell(node, domains);
    }

    let protected = qcom_cc_drop_protected(node);
    let mut by_index = Vec::new();
    for (index, clk) in desc.clks.iter().enumerate() {
        let Some(clk) = clk
            .as_ref()
            .filter(|_| !protected.contains(&(index as u32)))
        else {
            by_index.push(None);
            continue;
        };
        let init = clk.init();
        let dfs = matches!(clk, QcomClk::Rcg2(_)) && desc.dfs_rcgs.contains(&init.name);
        let (ops, rcg): (Arc<dyn ClkOps>, Option<Arc<Rcg2>>) = match clk {
            QcomClk::Branch(desc) => (Arc::new(Branch::new(desc, regmap.clone())), None),
            QcomClk::Rcg2(desc) => {
                let rcg = Arc::new(Rcg2::new(desc, regmap.clone(), dfs)?);
                (rcg.clone(), Some(rcg))
            }
            QcomClk::AlphaPll(desc) => (Arc::new(AlphaPll::new(desc, regmap.clone())), None),
            QcomClk::AlphaPllPostdiv(desc) => {
                (Arc::new(AlphaPllPostdiv::new(desc, regmap.clone())), None)
            }
        };
        let data = ClkInitData {
            name: CString::try_from_str(init.name)?,
            parents: init.parents.iter().map(|parent| parent.data()).collect(),
            flags: init.flags,
        };
        let hw = provider::register(Some(node), data, ops)?;
        if let Some(rcg) = rcg {
            // What Linux's framework does after registering: the RCG
            // learns its clk_hw, and its `init` runs (a shared RCG parks).
            rcg.set_hw(&hw);
            rcg.init();
        }
        cc.clocks.push(hw.clone());
        by_index.push(Some(hw));
    }

    provider::add_hw_provider(node, Arc::new(provider::OneCell(by_index)));
    Ok(cc)
}
