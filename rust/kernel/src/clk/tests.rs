// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the clock framework.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU32, Ordering};

use super::provider::{self, ClkInitData, ClkOps, ParentData, RateRequest, flags};
use super::{Clk, Hertz, OptionalClk, fixed};
use crate::device::property::FwNode;
use crate::error::{EPROBE_DEFER, Result};
use crate::str::CString;
use crate::testing::FdtBuilder;

/// A tree with a crystal, half of it, a provider node that takes both as
/// inputs, and a consumer of the provider's clock 1.
fn tree(prefix: &str) -> FwNode {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.begin("clocks");
    tree.begin(&format!("{prefix}-xo"));
    tree.strings("compatible", &["fixed-clock"]);
    tree.cells("clock-frequency", &[38_400_000]);
    tree.cells("#clock-cells", &[0]);
    tree.strings("clock-output-names", &[&format!("{prefix}_xo")]);
    tree.cells("phandle", &[1]);
    tree.end();
    tree.begin(&format!("{prefix}-half"));
    tree.strings("compatible", &["fixed-factor-clock"]);
    tree.cells("clocks", &[1]);
    tree.cells("clock-mult", &[1]);
    tree.cells("clock-div", &[2]);
    tree.cells("#clock-cells", &[0]);
    tree.strings("clock-output-names", &[&format!("{prefix}_half")]);
    tree.cells("phandle", &[2]);
    tree.end();
    tree.end();
    tree.begin("controller");
    tree.cells("clocks", &[1, 2]);
    tree.strings("clock-names", &["xo", "half"]);
    tree.cells("#clock-cells", &[1]);
    tree.cells("phandle", &[3]);
    tree.end();
    tree.begin("consumer");
    tree.cells("clocks", &[3, 1, 1]);
    tree.strings("clock-names", &["core", "xo"]);
    tree.end();
    tree.end();
    FwNode::root(tree.finish()).unwrap()
}

/// A mux over two parents with a divider, like Qualcomm's RCGs: it picks
/// the parent and divider that reach a rate exactly.
struct Rcg {
    parent: AtomicU8,
    divider: AtomicU32,
    enabled: AtomicU32,
}

impl ClkOps for Rcg {
    fn enable(&self) -> Result {
        self.enabled.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
    fn disable(&self) {
        self.enabled.fetch_sub(1, Ordering::AcqRel);
    }
    fn recalc_rate(&self, parent_rate: u64) -> u64 {
        parent_rate / u64::from(self.divider.load(Ordering::Acquire))
    }
    fn determine_rate(&self, request: &mut RateRequest, _flags: u32, _current: u64) -> Result {
        // Parent 0 is 38.4 MHz, parent 1 is 19.2 MHz.
        for (index, parent_rate) in [(0u8, 38_400_000u64), (1, 19_200_000)] {
            if parent_rate % request.rate == 0 && parent_rate / request.rate <= 16 {
                request.best_parent = Some(index);
                request.best_parent_rate = parent_rate;
                return Ok(());
            }
        }
        Err(crate::error::EINVAL)
    }
    fn set_rate(&self, rate: u64, parent_rate: u64) -> Result {
        self.divider
            .store((parent_rate / rate) as u32, Ordering::Release);
        Ok(())
    }
    fn get_parent(&self) -> u8 {
        self.parent.load(Ordering::Acquire)
    }
    fn set_parent(&self, index: u8) -> Result {
        self.parent.store(index, Ordering::Release);
        Ok(())
    }
}

fn consumer_device(root: &FwNode) -> crate::device::Device {
    let node = (*root.get_child_by_name(c"consumer").unwrap()).clone();
    crate::device::Device::from_inner(crate::device::DeviceInner::new(
        CString::try_from_str("consumer").unwrap(),
        Some(node),
    ))
}

#[test]
fn consumers_find_clocks_and_rates_follow_parents() {
    let root = tree("a");
    let dev = consumer_device(&root);
    // Nothing is registered yet: the consumer must wait.
    assert_eq!(Clk::get(&dev, Some(c"xo")).err(), Some(EPROBE_DEFER));

    assert_eq!(fixed::register_all(&root), 2);
    let xo = Clk::get(&dev, Some(c"xo")).unwrap();
    assert_eq!(xo.rate(), Hertz::from_khz(38_400));
    assert!(
        OptionalClk::get(&dev, Some(c"missing"))
            .unwrap()
            .clk()
            .is_none()
    );

    // The controller's clock 1: an RCG over its two inputs, by name.
    let controller = (*root.get_child_by_name(c"controller").unwrap()).clone();
    assert_eq!(Clk::get(&dev, Some(c"core")).err(), Some(EPROBE_DEFER));
    let rcg = Arc::new(Rcg {
        parent: AtomicU8::new(0),
        divider: AtomicU32::new(1),
        enabled: AtomicU32::new(0),
    });
    let init = ClkInitData {
        name: CString::try_from_str("a_rcg").unwrap(),
        parents: vec![
            ParentData::fw_name("xo", "a_xo"),
            ParentData::fw_name("half", "a_half"),
        ],
        flags: 0,
    };
    let hw = provider::register(Some(&controller), init, rcg.clone()).unwrap();
    provider::add_hw_provider(
        &controller,
        Arc::new(provider::OneCell(vec![None, Some(hw.clone())])),
    );
    let core = Clk::get(&dev, Some(c"core")).unwrap();
    assert_eq!(core.rate(), Hertz::from_khz(38_400));
    // All of them, in the order of `clocks`; enabled together and undone
    // last first.
    let all = super::bulk_get_all(&dev).unwrap();
    let names: Vec<_> = all.iter().map(|clk| clk.name().to_str().unwrap()).collect();
    assert_eq!(names, ["a_rcg", "a_xo"]);
    super::bulk_prepare_enable(&all).unwrap();
    assert_eq!(rcg.enabled.load(Ordering::Acquire), 1);
    super::bulk_disable_unprepare(&all);
    assert_eq!(rcg.enabled.load(Ordering::Acquire), 0);
    drop(all);
    assert_eq!(hw.parent_by_index(1).unwrap().get_rate(), 19_200_000);

    // Enabling reaches the parent; dropping the handle undoes it.
    core.prepare_enable().unwrap();
    assert_eq!(rcg.enabled.load(Ordering::Acquire), 1);
    assert!(hw.parent().unwrap().is_enabled());

    // 6.4 MHz comes from the crystal, divided by 6; 9.6 MHz needs the
    // half, which takes over the enable count.
    core.set_rate(Hertz(6_400_000)).unwrap();
    assert_eq!(core.rate(), Hertz(6_400_000));
    // 9.6 MHz: the crystal divided by 4 comes first.
    core.set_rate(Hertz(9_600_000)).unwrap();
    assert_eq!(rcg.parent.load(Ordering::Acquire), 0);
    // A rate neither input reaches is refused, and nothing changes.
    assert!(core.set_rate(Hertz(7_000_000)).is_err());
    assert_eq!(core.rate(), Hertz(9_600_000));
    // Rounding asks without changing anything; a gate that passes rates
    // to its parent (a branch over an RCG) rounds as the parent would.
    struct Gate;
    impl ClkOps for Gate {}
    let gate = provider::register(
        None,
        ClkInitData {
            name: CString::try_from_str("a_gate").unwrap(),
            parents: vec![ParentData::hw(&hw)],
            flags: provider::flags::CLK_SET_RATE_PARENT,
        },
        Arc::new(Gate),
    )
    .unwrap();
    let gate = Clk::from_hw(&gate);
    assert_eq!(gate.round_rate(Hertz(4_800_000)), Hertz(4_800_000));
    assert_eq!(gate.round_rate(Hertz(7_000_000)), Hertz(0));
    assert_eq!(core.round_rate(Hertz(2_400_000)), Hertz(2_400_000));
    assert_eq!(core.rate(), Hertz(9_600_000));
    drop(gate);
    let half = provider::lookup("a_half").unwrap();
    let crystal = provider::lookup("a_xo").unwrap();
    assert!(crystal.is_enabled());
    assert!(!half.is_enabled());
    drop(core);
    assert_eq!(rcg.enabled.load(Ordering::Acquire), 0);
    assert!(!crystal.is_enabled() && !crystal.is_prepared());
}

#[test]
fn assigned_rates_are_set() {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.begin("assigned-xo");
    tree.strings("compatible", &["fixed-clock"]);
    tree.cells("clock-frequency", &[38_400_000]);
    tree.cells("#clock-cells", &[0]);
    tree.cells("phandle", &[1]);
    tree.end();
    tree.begin("assigned-controller");
    tree.cells("#clock-cells", &[1]);
    tree.cells("phandle", &[2]);
    // Its own clocks come later.
    tree.cells("assigned-clocks", &[2, 0]);
    tree.cells("assigned-clock-rates", &[1000]);
    tree.end();
    let consumers: [(&str, &[u32], &[u32]); 5] = [
        ("rates", &[2, 0, 1, 2, 1], &[9_600_000, 0, 4_800_000]),
        ("impossible", &[2, 0, 2, 1], &[7_000_000, 2_400_000]),
        ("too-many", &[2, 0], &[3_840_000, 5]),
        ("not-there", &[2, 7], &[9_600_000]),
        ("nothing", &[2, 0], &[]),
    ];
    for (name, clocks, rates) in consumers {
        tree.begin(name);
        tree.cells("assigned-clocks", clocks);
        if !rates.is_empty() {
            tree.cells("assigned-clock-rates", rates);
        }
        tree.end();
    }
    tree.end();
    let root = FwNode::root(tree.finish()).unwrap();
    let node = |name: &str| {
        let name = std::ffi::CString::new(name).unwrap();
        root.get_child_by_name(&name).unwrap()
    };
    let controller = node("assigned-controller");
    assert_eq!(super::set_defaults(&node("rates")), Err(EPROBE_DEFER));
    assert_eq!(super::set_defaults(&controller), Ok(()));

    fixed::register_all(&root);
    let clocks = [0, 1].map(|index| {
        let init = ClkInitData {
            name: CString::try_from_str(&format!("assigned_{index}")).unwrap(),
            parents: vec![ParentData::fw_name("", "assigned-xo")],
            flags: 0,
        };
        let rcg = Rcg {
            parent: AtomicU8::new(0),
            divider: AtomicU32::new(1),
            enabled: AtomicU32::new(0),
        };
        Some(provider::register(None, init, Arc::new(rcg)).unwrap())
    });
    let provider = provider::OneCell(clocks.to_vec());
    provider::add_hw_provider(&controller, Arc::new(provider));
    let rates = || clocks.each_ref().map(|hw| hw.as_ref().unwrap().get_rate());
    for (name, result, after) in [
        ("nothing", Ok(()), [38_400_000, 38_400_000]),
        ("rates", Ok(()), [9_600_000, 4_800_000]),
        // The clock keeps its rate, the next one gets its own.
        ("impossible", Ok(()), [9_600_000, 2_400_000]),
        ("too-many", Ok(()), [3_840_000, 2_400_000]),
    ] {
        assert_eq!(super::set_defaults(&node(name)), result, "{name}");
        assert_eq!(rates(), after, "{name}");
    }
    assert!(super::set_defaults(&node("not-there")).is_err());
    assert_eq!(rates(), [3_840_000, 2_400_000]);
    // Nobody holds the clocks afterwards.
    assert!(clocks.iter().flatten().all(|hw| hw.users() == 0));
}

/// A clock whose only parent choice for some rates is the second.
struct Picky(AtomicU8, AtomicU32);

impl ClkOps for Picky {
    fn recalc_rate(&self, parent_rate: u64) -> u64 {
        parent_rate
    }
    fn determine_rate(&self, request: &mut RateRequest, _flags: u32, _current: u64) -> Result {
        let index = if request.rate == 19_200_000 { 1 } else { 0 };
        request.best_parent = Some(index);
        request.best_parent_rate = request.rate;
        Ok(())
    }
    fn get_parent(&self) -> u8 {
        self.0.load(Ordering::Acquire)
    }
    fn set_parent(&self, index: u8) -> Result {
        self.0.store(index, Ordering::Release);
        Ok(())
    }
    fn enable(&self) -> Result {
        self.1.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

#[test]
fn reparenting_moves_the_counts_and_critical_clocks_stay_on() {
    let root = tree("b");
    fixed::register_all(&root);
    let crystal = provider::lookup("b_xo").unwrap();
    let half = provider::lookup("b_half").unwrap();
    let picky = Arc::new(Picky(AtomicU8::new(0), AtomicU32::new(0)));
    let init = ClkInitData {
        name: CString::try_from_str("b_picky").unwrap(),
        parents: vec![ParentData::name("b_xo"), ParentData::hw(&half)],
        flags: 0,
    };
    let hw = provider::register(None, init, picky.clone()).unwrap();
    let clk = Clk::from_hw(&hw);
    clk.prepare_enable().unwrap();
    assert!(crystal.is_enabled() && !half.is_enabled());
    clk.set_rate(Hertz(19_200_000)).unwrap();
    assert_eq!(picky.0.load(Ordering::Acquire), 1);
    assert!(half.is_enabled() && half.is_prepared());
    // The half's own parent is the crystal, which stays on through it.
    assert!(crystal.is_enabled());
    assert_eq!(clk.rate(), Hertz(19_200_000));
    drop(clk);
    assert!(!half.is_enabled() && !crystal.is_enabled());

    let critical = Arc::new(Picky(AtomicU8::new(0), AtomicU32::new(0)));
    let init = ClkInitData {
        name: CString::try_from_str("b_critical").unwrap(),
        parents: vec![ParentData::name("b_xo")],
        flags: flags::CLK_IS_CRITICAL,
    };
    let hw = provider::register(None, init, critical.clone()).unwrap();
    assert_eq!(critical.1.load(Ordering::Acquire), 1);
    assert!(hw.is_enabled() && crystal.is_enabled());
    // Names are unique.
    let again = ClkInitData {
        name: CString::try_from_str("b_critical").unwrap(),
        parents: Vec::new(),
        flags: 0,
    };
    assert!(provider::register(None, again, critical).is_err());
}

/// A gate whose hardware state is read back, left on or off by the boot
/// loader, logging what is done to it.
struct Gate {
    name: &'static str,
    on: std::sync::atomic::AtomicBool,
    log: Arc<std::sync::Mutex<Vec<String>>>,
}

impl ClkOps for Gate {
    fn enable(&self) -> Result {
        self.on.store(true, Ordering::Release);
        Ok(())
    }
    fn disable(&self) {
        self.on.store(false, Ordering::Release);
        self.log.lock().unwrap().push(format!("off {}", self.name));
    }
    fn is_enabled(&self) -> Option<bool> {
        Some(self.on.load(Ordering::Acquire))
    }
}

#[test]
fn unused_clocks_are_turned_off_leaves_first() {
    let log = Arc::new(std::sync::Mutex::new(Vec::new()));
    let gate = |name: &'static str, parent: Option<&'static str>, on: bool, flags: u32| {
        let ops = Arc::new(Gate {
            name,
            on: std::sync::atomic::AtomicBool::new(on),
            log: log.clone(),
        });
        let init = ClkInitData {
            name: CString::try_from_str(name).unwrap(),
            parents: parent.map(ParentData::name).into_iter().collect(),
            flags,
        };
        (provider::register(None, init, ops.clone()).unwrap(), ops)
    };
    // u_root feeds u_mid, which feeds u_leaf; u_root also feeds u_used,
    // which a consumer holds. u_kept is marked to be left alone, u_off
    // is off already.
    let (_root, root) = gate("u_root", None, true, 0);
    let (_mid, mid) = gate("u_mid", Some("u_root"), true, 0);
    let (_leaf, leaf) = gate("u_leaf", Some("u_mid"), true, 0);
    let (used_hw, used) = gate("u_used", Some("u_root"), true, 0);
    let (_kept, kept) = gate("u_kept", None, true, flags::CLK_IGNORE_UNUSED);
    let (_off, _) = gate("u_off", None, false, 0);
    let consumer = Clk::from_hw(&used_hw);
    consumer.prepare_enable().unwrap();

    let ours = |names: Vec<CString>| -> Vec<String> {
        names
            .iter()
            .map(|name| name.to_str().unwrap().to_string())
            .filter(|name| name.starts_with("u_"))
            .collect()
    };
    // Ignored: reported, untouched.
    assert_eq!(ours(super::disable_unused(true)), ["u_leaf", "u_mid"]);
    assert!(log.lock().unwrap().is_empty());
    assert!(leaf.on.load(Ordering::Acquire) && mid.on.load(Ordering::Acquire));

    assert_eq!(ours(super::disable_unused(false)), ["u_leaf", "u_mid"]);
    assert_eq!(*log.lock().unwrap(), ["off u_leaf", "off u_mid"]);
    assert!(root.on.load(Ordering::Acquire) && used.on.load(Ordering::Acquire));
    assert!(kept.on.load(Ordering::Acquire));
    // Nothing more the second time.
    assert!(ours(super::disable_unused(false)).is_empty());
    drop(consumer);
}
