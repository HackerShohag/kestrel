// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The CPUFreq hardware driver on a simulated SDM845 OSM: two frequency
//! domains of two CPUs each. Domain 0's CPUs have an OPP table in the
//! device tree, as the phone's do; domain 1's have none, and per-core
//! DCVS. And Linux's Rust cpufreq-dt driver on CPUs with OPP tables and
//! clocks.

use std::boxed::Box;
use std::time::Duration;
use std::vec::Vec;

use kernel::clk::{Clk, Hertz};
use kernel::cpu::CpuId;
use kernel::device::property::FwNode;
use kernel::io::fake;
use kernel::platform::Bus;
use kernel::sync::SpinLock;
use kernel::testing::FdtBuilder;

use crate::qcom_cpufreq_hw::QCOM_SOC_DATA;

const DOMAIN: [u32; 2] = [0x17d4_3000, 0x17d4_5800];
const XO_PHANDLE: u32 = 1;
const GPLL0_PHANDLE: u32 = 2;
const CPUFREQ_PHANDLE: u32 = 3;
const OPP_PHANDLE: u32 = 4;

/// The CPUs, the cpufreq driver and the kernel log are global: one test
/// at a time.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Every write to either domain: (domain, offset, value).
static WRITES: SpinLock<Vec<(usize, usize, u64)>> = SpinLock::__new(Vec::new());

fn cpu(index: u32) -> CpuId {
    CpuId::from_u32(index).unwrap()
}

fn tree() -> kestrel_core::fdt::Fdt<'static> {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[1]);
    for (name, rate, phandle) in [
        ("xo-board", 19_200_000, XO_PHANDLE),
        ("gpll0", 600_000_000, GPLL0_PHANDLE),
    ] {
        tree.begin(name);
        tree.strings("compatible", &["fixed-clock"]);
        tree.cells("#clock-cells", &[0]);
        tree.cells("clock-frequency", &[rate]);
        tree.strings("clock-output-names", &[&format!("test-{name}")]);
        tree.cells("phandle", &[phandle]);
        tree.end();
    }
    tree.begin("cpus");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[0]);
    for index in 0..4u32 {
        tree.begin(&format!("cpu@{index}"));
        tree.strings("device_type", &["cpu"]);
        tree.cells("reg", &[index]);
        tree.cells("clocks", &[CPUFREQ_PHANDLE, index / 2]);
        tree.cells("qcom,freq-domain", &[CPUFREQ_PHANDLE, index / 2]);
        if index < 2 {
            tree.cells("operating-points-v2", &[OPP_PHANDLE]);
        }
        tree.cells("#cooling-cells", &[2]);
        tree.end();
    }
    tree.end();
    // No 576 MHz, which the LUT has; 748.8 MHz, which it has not.
    tree.begin("opp-table-cpu0");
    tree.strings("compatible", &["operating-points-v2"]);
    tree.flag("opp-shared");
    tree.cells("phandle", &[OPP_PHANDLE]);
    for khz in [300_000u64, 403_200, 480_000, 652_800, 748_800] {
        tree.begin(&format!("opp-{}", khz * 1000));
        let hz = khz * 1000;
        tree.cells("opp-hz", &[(hz >> 32) as u32, hz as u32]);
        tree.end();
    }
    tree.end();
    tree.begin("cpufreq@17d43000");
    tree.strings("compatible", &["qcom,sdm845-cpufreq-hw", "qcom,cpufreq-hw"]);
    tree.cells("reg", &[DOMAIN[0], 0x1400, DOMAIN[1], 0x1400]);
    tree.cells("clocks", &[XO_PHANDLE, GPLL0_PHANDLE]);
    tree.strings("clock-names", &["xo", "alternate"]);
    tree.cells("#freq-domain-cells", &[1]);
    tree.cells("#clock-cells", &[1]);
    tree.cells("phandle", &[CPUFREQ_PHANDLE]);
    tree.end();
    tree.end();
    tree.finish()
}

/// A LUT row's frequency register: the source (0 for GPLL0 / 2, 1 for
/// XO times the L value), the core count (1 marks a turbo row) and the L
/// value.
fn lut(src: u32, core_count: u32, lval: u32) -> u64 {
    u64::from(src << 30 | core_count << 16 | lval)
}

/// A domain's registers: enabled, with the LUT of SDM845's silver
/// cluster cut short: 300, 403.2, 480 and 576 MHz, then 652.8 MHz as a
/// turbo row, repeated to end the table. The hardware is at row
/// `perf_state`.
fn domain(index: usize, per_core: bool, perf_state: u64) -> std::sync::Arc<fake::Region> {
    let soc = &QCOM_SOC_DATA;
    let region = fake::add(DOMAIN[index] as usize, 0x1400);
    region.set(soc.reg_enable, 4, 1);
    region.set(soc.reg_dcvs_ctrl, 4, u64::from(per_core));
    let rows = [
        lut(0, 4, 0),
        lut(1, 4, 21),
        lut(1, 4, 25),
        lut(1, 4, 30),
        lut(1, 1, 34),
        lut(1, 1, 34),
    ];
    for (row, value) in rows.into_iter().enumerate() {
        region.set(soc.reg_freq_lut + row * soc.lut_row_size, 4, value);
        region.set(
            soc.reg_volt_lut + row * soc.lut_row_size,
            4,
            600 + 50 * row as u64,
        );
    }
    region.set(soc.reg_perf_state, 4, perf_state);
    region.set_model(Box::new(move |_, offset, _, write| {
        if let Some(value) = write {
            WRITES.lock().push((index, offset, value));
        }
        None
    }));
    region
}

fn read(policy: u32, name: &str) -> String {
    kernel::sysfs::read(&format!("devices/system/cpu/cpufreq/policy{policy}/{name}"))
        .unwrap()
        .trim()
        .into()
}

fn write(policy: u32, name: &str, text: &str) {
    kernel::sysfs::write(
        &format!("devices/system/cpu/cpufreq/policy{policy}/{name}"),
        text,
    )
    .unwrap();
}

fn opp_count(index: u32) -> u32 {
    let dev = kernel::cpu::from_cpu(cpu(index)).unwrap();
    kernel::opp::Table::from_dev(dev)
        .unwrap()
        .opp_count()
        .unwrap()
}

fn cpu_clock(index: u32) -> kernel::error::Result<Clk> {
    Clk::get(kernel::cpu::from_cpu(cpu(index)).unwrap(), None)
}

#[test]
fn domains_follow_the_lut_and_switch_by_index() {
    let _serial = serial();
    let soc = &QCOM_SOC_DATA;
    let d0 = domain(0, false, 2);
    let d1 = domain(1, true, 1);
    let fdt = tree();
    kernel::cpu::register_ids(fdt, &[0, 1, 2, 3]);
    kernel::clk::fixed::register_all(&FwNode::root(fdt).unwrap());
    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.populate(fdt);
    crate::qcom_cpufreq_hw::THIS_MODULE.init_on(bus);
    let name = bus
        .devices()
        .into_iter()
        .find(|(_, _, bound)| *bound == Some("qcom-cpufreq-hw"))
        .map(|(name, _, _)| name)
        .expect("cpufreq-hw bound");

    // A policy per domain. Domain 0 keeps the LUT's frequencies that the
    // device tree has OPPs for; the turbo row is a boost frequency.
    assert_eq!(read(0, "related_cpus"), "0 1");
    assert_eq!(read(2, "related_cpus"), "2 3");
    assert_eq!(read(0, "scaling_driver"), "qcom-cpufreq-hw");
    assert_eq!(
        read(0, "scaling_available_frequencies"),
        "300000 403200 480000"
    );
    assert_eq!(read(0, "scaling_boost_frequencies"), "652800");
    assert_eq!(
        read(2, "scaling_available_frequencies"),
        "300000 403200 480000 576000"
    );
    assert_eq!(read(2, "scaling_boost_frequencies"), "652800");
    // Started where the hardware was, which is a table frequency.
    assert_eq!(read(0, "cpuinfo_cur_freq"), "480000");
    assert_eq!(read(2, "cpuinfo_cur_freq"), "403200");
    assert!(WRITES.lock().is_empty(), "no switch at start");
    // The device tree's OPPs that the LUT has, with its voltages; the
    // other domain's from the LUT.
    assert_eq!(opp_count(0), 4);
    assert_eq!(opp_count(1), 4, "the table is shared");
    assert_eq!(opp_count(2), 5);
    // Each domain's frequency is a clock, as the CPU nodes name it.
    assert_eq!(cpu_clock(0).unwrap().rate(), Hertz::from_khz(480_000));
    assert_eq!(cpu_clock(3).unwrap().rate(), Hertz::from_khz(403_200));
    // The policies cool: a cooling device each.
    let cdevs: Vec<String> = (0..8)
        .filter_map(|id| {
            kernel::sysfs::read(&format!("class/thermal/cooling_device{id}/type")).ok()
        })
        .collect();
    assert!(cdevs.iter().any(|name| name == "cpufreq-cpu0\n"));
    assert!(cdevs.iter().any(|name| name == "cpufreq-cpu2\n"));

    // A switch is the row's index in the performance state register.
    write(0, "scaling_governor", "powersave");
    assert_eq!(d0.get(soc.reg_perf_state, 4), 0);
    assert_eq!(read(0, "cpuinfo_cur_freq"), "300000");
    assert_eq!(cpu_clock(0).unwrap().rate(), Hertz::from_khz(300_000));
    write(0, "scaling_governor", "userspace");
    write(0, "scaling_setspeed", "500000");
    assert_eq!(d0.get(soc.reg_perf_state, 4), 2, "480 MHz, at or below");
    // The row Linux skips (576 MHz has no OPP) is never asked for.
    write(0, "scaling_setspeed", "576000");
    assert_eq!(d0.get(soc.reg_perf_state, 4), 2);

    // Domain 1 has no OPP table, so the governor switches it fast, from
    // the governor's own context; with per-core DCVS each CPU's register
    // gets the index. Both CPUs busy for all of 20 ms: 1.25 x 403.2 MHz,
    // so 576 MHz, row 3.
    let idle = |idle_ms: u64| {
        move |cpu: CpuId| (cpu.as_u32() >= 2).then(|| Duration::from_millis(idle_ms))
    };
    let ms = Duration::from_millis;
    kernel::cpufreq::run_schedutil(ms(1000), &idle(1000));
    kernel::cpufreq::run_schedutil(ms(1020), &idle(1000));
    assert_eq!(d1.get(soc.reg_perf_state, 4), 3);
    assert_eq!(d1.get(soc.reg_perf_state + 4, 4), 3);
    assert_eq!(kernel::cpufreq::quick_get(cpu(3)), 576_000);

    // Nothing but the performance state registers was ever written, and
    // only with rows of the table.
    for &(domain, offset, value) in WRITES.lock().iter() {
        assert!(
            offset == soc.reg_perf_state || (domain == 1 && offset == soc.reg_perf_state + 4),
            "domain {domain}: write {value:#x} to {offset:#x}"
        );
        assert!(value < 5, "domain {domain}: row {value}");
    }

    // Unbound: the policies, the OPPs and the clocks go.
    assert!(bus.unbind(&name));
    assert_eq!(kernel::cpufreq::quick_get(cpu(0)), 0);
    assert_eq!(opp_count(0), 0);
    assert_eq!(opp_count(2), 0);
    assert!(cpu_clock(0).is_err());
}

/// A CPU clock that runs at any rate it is asked for.
struct CpuClock(std::sync::atomic::AtomicU64);

impl kernel::clk::provider::ClkOps for CpuClock {
    fn recalc_rate(&self, _parent_rate: u64) -> u64 {
        self.0.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn determine_rate(
        &self,
        _request: &mut kernel::clk::provider::RateRequest,
        _flags: u32,
        _current: u64,
    ) -> kernel::error::Result {
        Ok(())
    }

    fn set_rate(&self, rate: u64, _parent_rate: u64) -> kernel::error::Result {
        self.0.store(rate, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
}

const DT_CLOCKS_PHANDLE: u32 = 1;

/// Four CPUs in two clusters, each cluster with its clock and its shared
/// OPP table: 500 and 1000 MHz and a 1500 MHz turbo OPP, and 600 and
/// 1200 MHz.
fn dt_tree() -> kestrel_core::fdt::Fdt<'static> {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[1]);
    tree.begin("cpu-clocks");
    tree.cells("#clock-cells", &[1]);
    tree.cells("phandle", &[DT_CLOCKS_PHANDLE]);
    tree.end();
    tree.begin("cpus");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[0]);
    for index in 0..4u32 {
        tree.begin(&format!("cpu@{index}"));
        tree.strings("device_type", &["cpu"]);
        tree.cells("reg", &[index]);
        tree.cells("clocks", &[DT_CLOCKS_PHANDLE, index / 2]);
        tree.cells("operating-points-v2", &[2 + index / 2]);
        tree.end();
    }
    tree.end();
    for (table, mhz) in [(0u32, &[500u64, 1000, 1500][..]), (1, &[600, 1200][..])] {
        tree.begin(&format!("opp-table-{table}"));
        tree.strings("compatible", &["operating-points-v2"]);
        tree.flag("opp-shared");
        tree.cells("phandle", &[2 + table]);
        for &mhz in mhz {
            let hz = mhz * 1_000_000;
            tree.begin(&format!("opp-{hz}"));
            tree.cells("opp-hz", &[(hz >> 32) as u32, hz as u32]);
            tree.cells("clock-latency-ns", &[300_000]);
            if mhz == 1500 {
                tree.flag("turbo-mode");
            }
            tree.end();
        }
        tree.end();
    }
    tree.end();
    tree.finish()
}

#[test]
fn linux_cpufreq_dt_scales_cpus_through_their_opps() {
    use kernel::clk::provider::{self, ClkInitData, OneCell};
    use std::sync::atomic::{AtomicU64, Ordering};

    let _serial = serial();
    let fdt = dt_tree();
    kernel::cpu::register_ids(fdt, &[0, 1, 2, 3]);
    let root = FwNode::root(fdt).unwrap();
    let node = (*root.get_child_by_name(c"cpu-clocks").unwrap()).clone();
    let clocks: Vec<std::sync::Arc<CpuClock>> = (0..2)
        .map(|_| std::sync::Arc::new(CpuClock(AtomicU64::new(700_000_000))))
        .collect();
    let hws: Vec<_> = clocks
        .iter()
        .enumerate()
        .map(|(index, clock)| {
            let init = ClkInitData {
                name: kernel::str::CString::try_from_fmt(format_args!("test-cpu-clk{index}"))
                    .unwrap(),
                parents: Vec::new(),
                flags: 0,
            };
            Some(provider::register(Some(&node), init, clock.clone()).unwrap())
        })
        .collect();
    provider::add_hw_provider(&node, std::sync::Arc::new(OneCell(hws)));
    let rate = |cluster: usize| clocks[cluster].0.load(Ordering::Relaxed);

    // OPP tables are not devices: the driver binds the `cpufreq-dt`
    // device that Linux's cpufreq-dt-platdev makes when CPU 0 has an OPP
    // table, by its name.
    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.populate(fdt);
    bus.add_device(c"cpufreq-dt", Vec::new(), Vec::new());
    crate::rcpufreq_dt::THIS_MODULE.init_on(bus);
    let name = bus
        .devices()
        .into_iter()
        .find(|(_, _, bound)| *bound == Some("cpufreq-dt"))
        .map(|(name, _, _)| name)
        .expect("cpufreq-dt bound");

    // A policy per cluster, from the CPUs that share an OPP table; boost
    // is on, so the turbo OPP counts.
    assert_eq!(read(0, "related_cpus"), "0 1");
    assert_eq!(read(2, "related_cpus"), "2 3");
    assert_eq!(read(0, "scaling_driver"), "cpufreq-dt");
    assert_eq!(read(0, "scaling_available_frequencies"), "500000 1000000");
    assert_eq!(read(0, "scaling_boost_frequencies"), "1500000");
    assert_eq!(read(0, "cpuinfo_max_freq"), "1500000");
    assert_eq!(read(0, "cpuinfo_transition_latency"), "300000");
    assert_eq!(read(2, "scaling_available_frequencies"), "600000 1200000");
    // 700 MHz is no OPP: each cluster starts at the next one up.
    assert_eq!(rate(0), 1_000_000_000);
    assert_eq!(rate(1), 1_200_000_000);
    assert_eq!(read(0, "cpuinfo_cur_freq"), "1000000");

    // A switch sets the OPP: here its clock.
    write(0, "scaling_governor", "performance");
    assert_eq!(rate(0), 1_500_000_000);
    write(0, "scaling_governor", "powersave");
    assert_eq!(rate(0), 500_000_000);
    write(2, "scaling_governor", "userspace");
    write(2, "scaling_setspeed", "700000");
    assert_eq!(rate(1), 1_200_000_000);
    write(2, "scaling_max_freq", "1000000");
    assert_eq!(rate(1), 600_000_000, "within the new limit");
    assert_eq!(read(0, "cpuinfo_cur_freq"), "500000", "the clock's rate");

    // Unbinding the device that registered the driver takes it away.
    assert!(bus.unbind(&name));
    assert_eq!(kernel::cpufreq::quick_get(cpu(0)), 0);
    assert!(kernel::sysfs::read("devices/system/cpu/cpufreq/policy0/related_cpus").is_err());
}
