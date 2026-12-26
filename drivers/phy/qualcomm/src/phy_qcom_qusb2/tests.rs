// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the QUSB2 PHY against simulated registers, with the
//! OnePlus 6's tuning and a fuse for the drive strength.

use std::collections::BTreeMap;
use std::sync::Mutex as StdMutex;

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::nvmem::{self, NvmemOps};
use kernel::reset::{self, ResetOps};
use kernel::testing::FdtBuilder;

use super::*;

#[derive(Default)]
struct State {
    registers: BTreeMap<usize, u32>,
    in_reset: bool,
    resets: u32,
    /// Whether the PLL locks once the PHY is up.
    locks: bool,
    /// The registers as they were when the PHY was powered up.
    at_power_up: BTreeMap<usize, u32>,
}

#[derive(Default)]
struct Fake(StdMutex<State>);

impl Regs for Fake {
    fn readl(&self, offset: usize) -> Result<u32> {
        let state = self.0.lock().unwrap();
        assert!(!state.in_reset, "read in reset");
        let up = state
            .registers
            .get(&PORT_POWERDOWN)
            .is_some_and(|value| value & POWER_DOWN == 0);
        if offset == PLL_STATUS {
            return Ok(u32::from(up && state.locks));
        }
        Ok(state.registers.get(&offset).copied().unwrap_or(0))
    }

    fn writel(&self, value: u32, offset: usize) -> Result {
        let mut state = self.0.lock().unwrap();
        assert!(!state.in_reset, "write in reset");
        if offset == PORT_POWERDOWN && value & POWER_DOWN == 0 {
            state.at_power_up = state.registers.clone();
        }
        state.registers.insert(offset, value);
        Ok(())
    }
}

/// The reset line: it clears the registers.
struct Line(Arc<Fake>);

impl ResetOps for Line {
    fn assert(&self, _id: u64) -> Result {
        let mut state = self.0.0.lock().unwrap();
        state.in_reset = true;
        state.resets += 1;
        state.registers.clear();
        Ok(())
    }
    fn deassert(&self, _id: u64) -> Result {
        self.0.0.lock().unwrap().in_reset = false;
        Ok(())
    }
}

struct Fuse(u8);

impl NvmemOps for Fuse {
    fn reg_read(&self, _offset: u32, val: &mut [u8]) -> Result {
        val[0] = self.0;
        Ok(())
    }
}

/// A PHY with the board's tuning whose fuse holds `fuse`, and what else
/// lives as long. The names differ between tests, which run at once.
fn phy(name: &str, fake: &Arc<Fake>, fuse: u8) -> (Phy, nvmem::Registration) {
    let (gcc, fuses) = (std::format!("gcc-{name}"), std::format!("fuses-{name}"));
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.begin(&gcc);
    tree.cells("#reset-cells", &[1]);
    tree.cells("phandle", &[1]);
    tree.end();
    tree.begin(&fuses);
    tree.begin("trim");
    tree.cells("reg", &[0, 1]);
    tree.cells("bits", &[1, 4]);
    tree.cells("phandle", &[2]);
    tree.end();
    tree.end();
    tree.begin("phy");
    tree.cells("resets", &[1, 0]);
    tree.cells("nvmem-cells", &[2]);
    tree.cells("qcom,imp-res-offset-value", &[8]);
    tree.cells("qcom,hstx-trim-value", &[4]);
    tree.cells("qcom,preemphasis-level", &[1]);
    tree.cells("qcom,preemphasis-width", &[1]);
    tree.end();
    tree.end();
    let root = FwNode::root(tree.finish()).unwrap();
    let child = |name: &str| {
        let name = kernel::str::CString::try_from_str(name).unwrap();
        (*root.get_child_by_name(&name).unwrap()).clone()
    };
    reset::add_controller(&child(&gcc), Arc::new(Line(fake.clone())), 1);
    let registration = nvmem::register(
        &child(&fuses),
        nvmem::Config {
            name: String::from("fuses"),
            size: 4,
            stride: 1,
            word_size: 1,
            ops: Arc::new(Fuse(fuse)),
        },
    )
    .unwrap();
    let node = child("phy");
    let resources = Resources {
        cfg_ahb_clk: None,
        iface_clk: None,
        vregs: Vec::new(),
        reset: ResetControl::of_get(&node, None).unwrap(),
        cell: Some(NvmemCell::of_get(&node, None).unwrap()),
    };
    let qphy = Qusb2Phy::new(String::from("phy"), fake.clone(), &node, resources);
    (Phy::new(Arc::new(qphy)), registration)
}

#[test]
fn the_phy_is_reset_tuned_and_powered_up() {
    let fake = Arc::new(Fake::default());
    fake.0.lock().unwrap().locks = true;
    // The fuse says 9 in bits 1 to 4.
    let (phy, _fuse) = phy("a", &fake, 9 << 1);
    phy.set_mode(PhyMode::UsbDevice, 0).unwrap();
    assert_eq!(phy.set_mode(PhyMode::UfsHsA, 1), Err(EINVAL));
    phy.init().unwrap();
    {
        let state = fake.0.lock().unwrap();
        assert_eq!(state.resets, 1);
        // Everything was programmed before the PHY was powered up: the
        // table, with the board's impedance and pre-emphasis, and the
        // fuse's drive strength over the board's.
        let mut expected: BTreeMap<_, _> = QUSB2_V2_INIT_TBL.into_iter().collect();
        expected.insert(IMP_CTRL1, 8);
        expected.insert(PORT_TUNE1, 9 << 4 | 1 << 2 | 1);
        expected.insert(PORT_POWERDOWN, 0x23);
        assert_eq!(state.at_power_up, expected);
        assert_eq!(state.registers[&PORT_POWERDOWN], 0x22);
    }
    phy.exit().unwrap();
    let state = fake.0.lock().unwrap();
    assert!(state.in_reset);
}

#[test]
fn a_fuse_never_blown_leaves_the_boards_value() {
    let fake = Arc::new(Fake::default());
    fake.0.lock().unwrap().locks = true;
    let (phy, _fuse) = phy("b", &fake, 0);
    phy.init().unwrap();
    assert_eq!(
        fake.0.lock().unwrap().registers[&PORT_TUNE1],
        4 << 4 | 1 << 2 | 1
    );
}

#[test]
fn a_pll_that_does_not_lock_is_an_error() {
    let fake = Arc::new(Fake::default());
    let (phy, _fuse) = phy("c", &fake, 0);
    assert_eq!(phy.init(), Err(EBUSY));
    assert!(fake.0.lock().unwrap().in_reset);
    // The next try starts over.
    fake.0.lock().unwrap().locks = true;
    phy.init().unwrap();
    assert_eq!(fake.0.lock().unwrap().resets, 3);
}
