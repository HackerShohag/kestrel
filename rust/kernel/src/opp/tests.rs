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

    // A rate between OPPs runs under the one above, the clock at the
    // rate asked for (as the clock rounds it); none above is an error.
    table.set_rate(Hertz::from_mhz(500)).unwrap();
    assert_eq!(pll.rate.load(Ordering::Acquire), 500_000_000);
    table
        .set_opp(
            &table
                .opp_from_freq(Hertz::from_mhz(600), Some(true), None, SearchType::Exact)
                .unwrap(),
        )
        .unwrap();
    assert_eq!(
        pll.rate.load(Ordering::Acquire),
        600_000_000,
        "same OPP, new rate"
    );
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
    let under = table
        .opp_from_freq(Hertz::from_mhz(500), None, None, SearchType::Ceil)
        .unwrap();
    assert_eq!(under.freq(None), Hertz::from_mhz(900));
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

/// A power domain that records the performance state it runs at.
#[derive(Default)]
struct Rail {
    state: core::sync::atomic::AtomicU32,
}

impl crate::pm_domain::PowerDomainOps for Rail {
    fn set_performance_state(&self, state: u32) -> Result {
        self.state.store(state, Ordering::Release);
        Ok(())
    }
}

const RAIL: u32 = 20;
const RAIL_TABLE: u32 = 21;
const QUP_TABLE: u32 = 22;
const REQ_PLL: u32 = 23;
/// The rail's levels, as RPMh's (`RPMH_REGULATOR_LEVEL_*`).
const LEVELS: [(u32, u32); 3] = [(30, 48), (31, 64), (32, 128)];

/// A serial engine-like CPU in a rail whose OPP table names the rail's
/// levels as `required-opps`, as SDM845's QUP engines do.
fn rail_tree() -> kestrel_core::fdt::Fdt<'static> {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.begin("cpus");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[0]);
    tree.begin("cpu@0");
    tree.strings("device_type", &["cpu"]);
    tree.cells("reg", &[0]);
    tree.cells("clocks", &[REQ_PLL, 0]);
    tree.cells("power-domains", &[RAIL]);
    tree.cells("operating-points-v2", &[QUP_TABLE]);
    tree.end();
    tree.end();
    tree.begin("req-pll");
    tree.cells("#clock-cells", &[1]);
    tree.cells("phandle", &[REQ_PLL]);
    tree.end();
    tree.begin("rail");
    tree.cells("#power-domain-cells", &[0]);
    tree.cells("phandle", &[RAIL]);
    tree.cells("operating-points-v2", &[RAIL_TABLE]);
    tree.begin("opp-table");
    tree.strings("compatible", &["operating-points-v2"]);
    tree.cells("phandle", &[RAIL_TABLE]);
    for (phandle, level) in LEVELS {
        tree.begin(&format!("opp{level}"));
        tree.cells("opp-level", &[level]);
        tree.cells("phandle", &[phandle]);
        tree.end();
    }
    tree.end();
    tree.end();
    tree.begin("opp-table-qup");
    tree.strings("compatible", &["operating-points-v2"]);
    tree.cells("phandle", &[QUP_TABLE]);
    for (mhz, (phandle, _)) in [50, 75, 100].into_iter().zip(LEVELS) {
        opp(&mut tree, mhz, |tree| {
            tree.cells("required-opps", &[phandle])
        });
    }
    tree.end();
    tree.end();
    tree.finish()
}

#[test]
fn required_opps_are_voted_in_the_devices_power_domain() {
    let _cpus = TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let tree = rail_tree();
    register_ids(tree, &[0]);
    let root = FwNode::root(tree).unwrap();
    let pll_node = (*root.get_child_by_name(c"req-pll").unwrap()).clone();
    let pll = StdArc::new(Pll {
        rate: AtomicU64::new(19_200_000),
    });
    let init = ClkInitData {
        name: CString::try_from_str("opp_req_test_pll").unwrap(),
        parents: Vec::new(),
        flags: 0,
    };
    let hw = provider::register(Some(&pll_node), init, pll.clone()).unwrap();
    provider::add_hw_provider(&pll_node, StdArc::new(provider::OneCell(vec![Some(hw)])));
    let rail_node = (*root.get_child_by_name(c"rail").unwrap()).clone();
    let rail = StdArc::new(Rail::default());
    let domain = crate::pm_domain::GenericPmDomain::new("cx", rail.clone(), false).unwrap();
    crate::pm_domain::add_provider_simple(&rail_node, domain);
    let level = || rail.state.load(Ordering::Acquire);

    let dev = ARef::from(cpu(0));
    let table = Table::from_of(&dev, 0).unwrap();
    let opp = table
        .opp_from_freq(Hertz::from_mhz(75), Some(true), None, SearchType::Exact)
        .unwrap();
    assert_eq!((opp.required_pstate(0), opp.required_pstate(1)), (64, 0));

    // Not in its domain yet: the clock is set, and nobody votes.
    table.set_rate(Hertz(7_372_800)).unwrap();
    assert_eq!(pll.rate.load(Ordering::Acquire), 7_372_800);
    assert_eq!(level(), 0);
    table.set_rate(Hertz(0)).unwrap();

    let attached = crate::pm_domain::attach(&dev)
        .unwrap()
        .expect("one power domain");
    // A UART's rate: its clock as asked, the rail at the 50 MHz OPP's
    // level.
    table.set_rate(Hertz(7_372_800)).unwrap();
    assert_eq!(pll.rate.load(Ordering::Acquire), 7_372_800);
    assert_eq!(level(), 48);
    table.set_rate(Hertz::from_mhz(100)).unwrap();
    assert_eq!(level(), 128);
    table.set_rate(Hertz::from_mhz(60)).unwrap();
    assert_eq!(
        (pll.rate.load(Ordering::Acquire), level()),
        (60_000_000, 64)
    );
    // Rate 0 drops the vote and leaves the clock to its driver.
    table.set_rate(Hertz(0)).unwrap();
    assert_eq!((pll.rate.load(Ordering::Acquire), level()), (60_000_000, 0));
    table.set_rate(Hertz::from_mhz(60)).unwrap();
    assert_eq!(level(), 64, "voted again after the table was disabled");
    // Leaving the domain takes the vote away.
    drop(attached);
    assert_eq!(level(), 0);
    assert!(table.set_rate(Hertz::from_mhz(75)).is_ok());
    assert_eq!(level(), 0);
}
