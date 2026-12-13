// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the QMP UFS PHY against simulated registers, with the
//! UFS host's reset line as a reset controller the test provides.

use std::sync::Mutex as StdMutex;

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::device::property::FwNode;
use kernel::phy::{Phy, PhyMode};
use kernel::reset::{self, ResetOps};
use kernel::testing::FdtBuilder;

use super::*;

/// What the PHY saw, in order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Event {
    Write(usize, u32),
    Reset(bool),
}

#[derive(Default)]
struct State {
    registers: alloc::collections::BTreeMap<usize, u32>,
    log: Vec<Event>,
    in_reset: bool,
    /// Whether the PLL locks: the PCS is ready once the SerDes starts out
    /// of reset.
    locks: bool,
}

/// The PHY's registers and the host's reset line.
#[derive(Default)]
struct Fake(StdMutex<State>);

impl Regs for Fake {
    fn readl(&self, offset: usize) -> Result<u32> {
        let state = self.0.lock().unwrap();
        let started = state
            .registers
            .get(&(QMP_UFS_OFFSETS.pcs + pcs::PHY_START))
            .is_some_and(|value| value & SERDES_START != 0);
        if offset == QMP_UFS_OFFSETS.pcs + pcs::READY_STATUS {
            return Ok(u32::from(started && !state.in_reset && state.locks));
        }
        Ok(state.registers.get(&offset).copied().unwrap_or(0))
    }

    fn writel(&self, value: u32, offset: usize) -> Result {
        let mut state = self.0.lock().unwrap();
        state.registers.insert(offset, value);
        state.log.push(Event::Write(offset, value));
        Ok(())
    }
}

struct HostReset(Arc<Fake>);

impl ResetOps for HostReset {
    fn assert(&self, id: u64) -> Result {
        assert_eq!(id, 0);
        let mut state = self.0.0.lock().unwrap();
        state.in_reset = true;
        state.log.push(Event::Reset(true));
        Ok(())
    }
    fn deassert(&self, _id: u64) -> Result {
        let mut state = self.0.0.lock().unwrap();
        state.in_reset = false;
        state.log.push(Event::Reset(false));
        Ok(())
    }
}

/// A UFS host that is a reset controller, and its PHY. The node names
/// differ between tests, which run at once: reset controllers are found
/// by path.
fn tree(host: &str) -> (FwNode, FwNode) {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.begin(host);
    tree.cells("#reset-cells", &[1]);
    tree.cells("phandle", &[1]);
    tree.end();
    tree.begin("phy");
    tree.cells("resets", &[1, 0]);
    tree.strings("reset-names", &["ufsphy"]);
    tree.cells("#phy-cells", &[0]);
    tree.end();
    tree.end();
    let root = FwNode::root(tree.finish()).unwrap();
    let name = kernel::str::CString::try_from_str(host).unwrap();
    let host = (*root.get_child_by_name(&name).unwrap()).clone();
    let phy = (*root.get_child_by_name(c"phy").unwrap()).clone();
    (host, phy)
}

fn phy(fake: &Arc<Fake>, node: FwNode) -> Phy {
    Phy::new(Arc::new(QmpUfs::new(
        String::from("phy"),
        &SDM845_UFSPHY_CFG,
        fake.clone(),
        node,
        Vec::new(),
        Vec::new(),
    )))
}

/// The writes `table` makes at `base`.
fn writes(base: usize, table: &[InitTbl]) -> Vec<Event> {
    table
        .iter()
        .map(|entry| Event::Write(base + entry.offset, entry.val))
        .collect()
}

#[test]
fn the_phy_is_programmed_in_reset_and_waits_for_the_pcs() {
    let (host, node) = tree("ufshc-a");
    let fake = Arc::new(Fake::default());
    fake.0.lock().unwrap().locks = true;
    let phy = phy(&fake, node);
    // The host has not offered its reset yet.
    assert_eq!(phy.init(), Err(EPROBE_DEFER));
    reset::add_controller(&host, Arc::new(HostReset(fake.clone())), 1);
    phy.init().unwrap();
    assert_eq!(phy.set_mode(PhyMode::UfsHsB, 4), Err(EINVAL));
    assert_eq!(phy.set_mode(PhyMode::UfsHsB, 0), Err(EINVAL));
    phy.set_mode(PhyMode::UfsHsB, 2).unwrap();
    phy.power_on().unwrap();
    let power_down = QMP_UFS_OFFSETS.pcs + pcs::POWER_DOWN_CONTROL;
    assert_eq!(
        fake.0.lock().unwrap().registers.get(&power_down),
        Some(&SW_PWRDN)
    );
    fake.0.lock().unwrap().log.clear();
    phy.calibrate().unwrap();

    // In reset: the SerDes, both lanes' transmitters and receivers, the
    // PCS, and rate B's PLL setting over the one for rate A; then out of
    // reset, and the SerDes started.
    let o = &QMP_UFS_OFFSETS;
    let mut expected = vec![Event::Reset(true)];
    expected.extend(writes(o.serdes, &SDM845_UFSPHY_SERDES));
    expected.extend(writes(o.tx, &SDM845_UFSPHY_TX));
    expected.extend(writes(o.rx, &SDM845_UFSPHY_RX));
    expected.extend(writes(o.tx2, &SDM845_UFSPHY_TX));
    expected.extend(writes(o.rx2, &SDM845_UFSPHY_RX));
    expected.extend(writes(o.pcs, &SDM845_UFSPHY_PCS));
    expected.push(Event::Write(o.serdes + com::VCO_TUNE_MAP, 0x44));
    expected.push(Event::Reset(false));
    expected.push(Event::Write(o.pcs + pcs::PHY_START, SERDES_START));
    assert_eq!(fake.0.lock().unwrap().log, expected);

    // Rate A keeps the table's setting.
    phy.set_mode(PhyMode::UfsHsA, 2).unwrap();
    fake.0.lock().unwrap().log.clear();
    phy.calibrate().unwrap();
    let log = fake.0.lock().unwrap().log.clone();
    let vco = o.serdes + com::VCO_TUNE_MAP;
    let tunes: Vec<_> = log
        .iter()
        .filter_map(|event| match event {
            Event::Write(offset, value) if *offset == vco => Some(*value),
            _ => None,
        })
        .collect();
    assert_eq!(tunes, [0x04]);

    phy.power_off().unwrap();
    assert_eq!(fake.0.lock().unwrap().registers.get(&power_down), Some(&0));
    reset::del_controller(&host);
}

#[test]
fn a_pll_that_does_not_lock_times_out() {
    let (host, node) = tree("ufshc-b");
    let fake = Arc::new(Fake::default());
    reset::add_controller(&host, Arc::new(HostReset(fake.clone())), 1);
    let phy = phy(&fake, node);
    phy.init().unwrap();
    phy.set_mode(PhyMode::UfsHsB, 2).unwrap();
    phy.power_on().unwrap();
    assert_eq!(phy.calibrate(), Err(ETIMEDOUT));
    // The reset was let go all the same.
    assert!(!fake.0.lock().unwrap().in_reset);
    reset::del_controller(&host);
}
