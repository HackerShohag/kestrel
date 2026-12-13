// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

use std::sync::Arc as StdArc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::alloc::flags::GFP_KERNEL;
use crate::clk::provider::{self, ClkInitData, ClkOps, RateRequest};
use crate::cpu::{CpuId, TEST_LOCK, from_cpu, register_ids};
use crate::cpumask::CpumaskVar;
use crate::testing::FdtBuilder;

/// A clock that runs at whatever rate it is asked for.
struct Pll {
    rate: AtomicU64,
}

impl ClkOps for Pll {
    fn recalc_rate(&self, _parent_rate: u64) -> u64 {
        self.rate.load(Ordering::Acquire)
    }
    fn determine_rate(&self, _request: &mut RateRequest, _flags: u32, _current: u64) -> Result {
        Ok(())
    }
    fn set_rate(&self, rate: u64, _parent_rate: u64) -> Result {
        self.rate.store(rate, Ordering::Release);
        Ok(())
    }
}

const PLL: u32 = 5;
const SHARED: u32 = 10;
const OWN: u32 = 11;

fn opp(tree: &mut FdtBuilder, mhz: u64, extra: impl FnOnce(&mut FdtBuilder)) {
    let hz = mhz * 1_000_000;
    tree.begin(&format!("opp-{hz}"));
    tree.cells("opp-hz", &[(hz >> 32) as u32, hz as u32]);
    extra(tree);
    tree.end();
}

/// CPUs 0 and 1 share a table of three OPPs (one turbo, one for
/// suspend); CPU 2 has its own, with an OPP for other hardware.
fn tree() -> kestrel_core::fdt::Fdt<'static> {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.begin("cpus");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[0]);
    for (cpu, table) in [(0u32, SHARED), (1, SHARED), (2, OWN)] {
        tree.begin(&format!("cpu@{cpu}"));
        tree.strings("device_type", &["cpu"]);
        tree.cells("reg", &[cpu]);
        tree.cells("clocks", &[PLL, 0]);
        tree.cells("operating-points-v2", &[table]);
        tree.end();
    }
    tree.end();
    tree.begin("opp-pll");
    tree.cells("#clock-cells", &[1]);
    tree.cells("phandle", &[PLL]);
    tree.end();
    tree.begin("opp-table-shared");
    tree.strings("compatible", &["operating-points-v2"]);
    tree.flag("opp-shared");
    tree.cells("phandle", &[SHARED]);
    opp(&mut tree, 300, |tree| {
        tree.cells("opp-microvolt", &[800_000]);
        tree.cells("clock-latency-ns", &[50_000]);
        tree.cells("opp-peak-kBps", &[800_000, 4_800_000]);
    });
    opp(&mut tree, 600, |tree| {
        tree.flag("opp-suspend");
        tree.cells("opp-peak-kBps", &[800_000, 6_451_200]);
    });
    opp(&mut tree, 900, |tree| tree.flag("turbo-mode"));
    tree.end();
    tree.begin("opp-table-own");
    tree.strings("compatible", &["operating-points-v2"]);
    tree.cells("phandle", &[OWN]);
    opp(&mut tree, 200, |tree| {
        tree.cells("opp-supported-hw", &[0x1])
    });
    opp(&mut tree, 400, |tree| {
        tree.cells("opp-supported-hw", &[0x2])
    });
    tree.end();
    tree.end();
    tree.finish()
}

fn cpu(index: u32) -> &'static Device {
    from_cpu(CpuId::from_u32(index).unwrap()).unwrap()
}

#[derive(Default)]
struct Ops;

#[macros::vtable]
impl ConfigOps for Ops {}

#[test]
fn cpus_share_tables_from_the_tree_and_switch_their_clock() {
    let _cpus = TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let tree = tree();
    register_ids(tree, &[0, 1, 2]);
    let root = FwNode::root(tree).unwrap();
    let pll_node = (*root.get_child_by_name(c"opp-pll").unwrap()).clone();
    let pll = StdArc::new(Pll {
        rate: AtomicU64::new(19_200_000),
    });
    let init = ClkInitData {
        name: CString::try_from_str("opp_test_pll").unwrap(),
        parents: Vec::new(),
        flags: 0,
    };
    let hw = provider::register(Some(&pll_node), init, pll.clone()).unwrap();
    provider::add_hw_provider(&pll_node, StdArc::new(provider::OneCell(vec![Some(hw)])));

    // CPU 0's table is opp-shared with CPU 1's; CPU 2's is its own.
    let mut mask = CpumaskVar::new_zero(GFP_KERNEL).unwrap();
    Table::of_sharing_cpus(cpu(0), &mut mask).unwrap();
    assert_eq!(mask.weight(), 2);
    let mut own = CpumaskVar::new_zero(GFP_KERNEL).unwrap();
    Table::of_sharing_cpus(cpu(2), &mut own).unwrap();
    assert_eq!(own.first(), CpuId::from_u32(2));
    assert_eq!(own.weight(), 1);

    let mut table = Table::from_of_cpumask(cpu(0), &mut mask).unwrap();
    assert_eq!(table.opp_count().unwrap(), 3);
    assert_eq!(table.max_transition_latency_ns(), 50_000);
    assert_eq!(table.suspend_freq(), Hertz::from_mhz(600));
    let mut sharing = CpumaskVar::new_zero(GFP_KERNEL).unwrap();
    Table::sharing_cpus(cpu(1), &mut sharing).unwrap();
    assert_eq!(*sharing, *mask, "both CPUs hold the one table");

    let freqs = table.cpufreq_table().unwrap();
    let khz: Vec<u64> = (0..3)
        .map(|index| {
            freqs
                .freq(crate::cpufreq::TableIndex::new(index))
                .unwrap()
                .as_khz()
        })
        .collect();
    assert_eq!(khz, [300_000, 600_000, 900_000]);
    assert_eq!(
        freqs.flags(crate::cpufreq::TableIndex::new(2)),
        crate::cpufreq::BOOST_FREQ
    );
    assert!(freqs.freq(crate::cpufreq::TableIndex::new(3)).is_err());

    // A rate between OPPs gets the one above; none above is an error.
    table.set_rate(Hertz::from_mhz(500)).unwrap();
    assert_eq!(pll.rate.load(Ordering::Acquire), 600_000_000);
    assert_eq!(table.set_rate(Hertz::from_mhz(2000)), Err(ERANGE));
    let floor = table
        .opp_from_freq(Hertz::from_mhz(899), None, None, SearchType::Floor)
        .unwrap();
    assert_eq!(floor.freq(None), Hertz::from_mhz(600));
    let first = table
        .opp_from_freq(Hertz::from_mhz(300), Some(true), None, SearchType::Exact)
        .unwrap();
    assert_eq!(first.voltage(), MicroVolt(800_000));
    let by_bw = table.opp_from_bw(5_000_000, 1, SearchType::Ceil).unwrap();
    assert_eq!(by_bw.freq(None), Hertz::from_mhz(600));
    assert!(
        table
            .opp_from_freq(Hertz::from_mhz(900), Some(true), None, SearchType::Exact)
            .unwrap()
            .is_turbo()
    );

    // An unavailable OPP is skipped.
    table.disable_opp(Hertz::from_mhz(600)).unwrap();
    assert_eq!(table.opp_count().unwrap(), 2);
    table.set_rate(Hertz::from_mhz(500)).unwrap();
    assert_eq!(pll.rate.load(Ordering::Acquire), 900_000_000);
    table.enable_opp(Hertz::from_mhz(600)).unwrap();

    // A dynamic OPP lives as long as its token.
    let dev = ARef::from(cpu(0));
    let token = Data::new(Hertz::from_mhz(1500), MicroVolt(0), 0, false)
        .add_opp(&dev)
        .unwrap();
    assert_eq!(table.opp_count().unwrap(), 4);
    assert_eq!(
        Data::new(Hertz::from_mhz(1500), MicroVolt(0), 0, false)
            .add_opp(&dev)
            .err(),
        Some(EEXIST)
    );
    drop(token);
    assert_eq!(table.opp_count().unwrap(), 3);

    // The static OPPs go with the last table that added them.
    drop(table);
    assert_eq!(Table::from_dev(cpu(1)).unwrap().opp_count().unwrap(), 0);

    // A configuration says which hardware this is, before the table is
    // read; a second one is refused.
    let dev2 = ARef::from(cpu(2));
    let config = Config::<Ops>::new()
        .set_supported_hw(crate::kvec![0x1u32].unwrap())
        .unwrap()
        .set(&dev2)
        .unwrap();
    assert_eq!(
        Config::<Ops>::new().set(&dev2).err(),
        Some(EBUSY),
        "one configuration at a time"
    );
    let own_table = Table::from_of(&dev2, 0).unwrap();
    assert_eq!(
        own_table.opp_count().unwrap(),
        1,
        "the 400 MHz OPP is for other hardware"
    );
    drop(own_table);
    drop(config);
    assert!(Config::<Ops>::new().set(&dev2).is_ok());
}
