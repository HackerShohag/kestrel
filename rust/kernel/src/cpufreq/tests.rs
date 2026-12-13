// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};

use super::*;
use crate::cpu::{TEST_LOCK, register_ids};
use crate::testing::FdtBuilder;

/// The frequency each simulated cluster runs at, in kHz.
static CLUSTER_KHZ: [AtomicU32; 2] = [AtomicU32::new(700_000), AtomicU32::new(700_000)];
static EXITS: AtomicUsize = AtomicUsize::new(0);
/// The switches asked for: (policy CPU, table index).
static SWITCHES: StdMutex<Vec<(u32, usize)>> = StdMutex::new(Vec::new());

/// What `init` gives a policy: its cluster and its table.
struct Cluster {
    index: usize,
    table: TableBox,
}

#[derive(Default)]
struct Fake;

#[macros::vtable]
impl Driver for Fake {
    const NAME: &'static CStr = c"fake";
    const FLAGS: u16 = flags::NEED_INITIAL_FREQ_CHECK;
    const BOOST_ENABLED: bool = false;
    type PData = crate::sync::Arc<Cluster>;

    fn init(policy: &mut Policy) -> Result<Self::PData> {
        // Two clusters of two CPUs.
        let first = policy.cpu().as_u32() / 2 * 2;
        for cpu in [first, first + 1] {
            policy.cpus().set(CpuId::from_u32(cpu).unwrap());
        }
        let mut builder = TableBuilder::new();
        for (index, mhz) in [300u64, 600, 900, 1200].into_iter().enumerate() {
            builder.add(Hertz::from_mhz(mhz), 0, index as u32)?;
        }
        builder.add(Hertz::from_mhz(1500), BOOST_FREQ, 4)?;
        let table = builder.to_table()?;
        policy
            .set_freq_table(&table)
            .set_transition_latency_ns(10_000);
        Ok(crate::sync::Arc::new(
            Cluster {
                index: first as usize / 2,
                table,
            },
            GFP_KERNEL,
        )?)
    }

    fn exit(_policy: &mut Policy, data: Option<Self::PData>) -> Result {
        assert!(data.is_some());
        EXITS.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn verify(data: &mut PolicyData) -> Result {
        data.generic_verify()
    }

    fn target_index(policy: &mut Policy, index: TableIndex) -> Result {
        let cpu = policy.cpu().as_u32();
        let cluster = policy.data::<Self::PData>().ok_or(ENOENT)?;
        let khz = cluster.table.freq(index)?.as_khz() as u32;
        CLUSTER_KHZ[cluster.index].store(khz, Ordering::Relaxed);
        SWITCHES.lock().unwrap().push((cpu, index.into()));
        Ok(())
    }

    fn get(policy: &mut Policy) -> Result<u32> {
        let cluster = policy.data::<Self::PData>().ok_or(ENOENT)?;
        Ok(CLUSTER_KHZ[cluster.index].load(Ordering::Relaxed))
    }
}

use crate::error::ENOENT;

fn tree() -> kestrel_core::fdt::Fdt<'static> {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.begin("cpus");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[0]);
    for cpu in 0..4u32 {
        tree.begin(&format!("cpu@{cpu}"));
        tree.strings("device_type", &["cpu"]);
        tree.cells("reg", &[cpu]);
        tree.end();
    }
    tree.end();
    tree.end();
    tree.finish()
}

fn read(policy: u32, name: &str) -> String {
    sysfs::read(&format!("devices/system/cpu/cpufreq/policy{policy}/{name}"))
        .unwrap()
        .trim()
        .into()
}

fn write(policy: u32, name: &str, text: &str) -> Result {
    sysfs::write(
        &format!("devices/system/cpu/cpufreq/policy{policy}/{name}"),
        text,
    )
}

fn cur(cluster: usize) -> u32 {
    CLUSTER_KHZ[cluster].load(Ordering::Relaxed)
}

#[test]
fn policies_follow_their_governors_and_limits() {
    let _cpus = TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    register_ids(tree(), &[0, 1, 2, 3]);
    let registration = Registration::<Fake>::new().unwrap();
    assert_eq!(Registration::<Fake>::new().err(), Some(EEXIST));

    // A policy per cluster, named after its first CPU; each started at a
    // table frequency (700 MHz is not one) under schedutil.
    assert_eq!(read(0, "related_cpus"), "0 1");
    assert_eq!(read(2, "affected_cpus"), "2 3");
    assert!(sysfs::read("devices/system/cpu/cpufreq/policy1/related_cpus").is_err());
    assert_eq!(
        sysfs::read("devices/system/cpu/cpu3/cpufreq").unwrap(),
        "../cpufreq/policy2"
    );
    assert_eq!(read(0, "scaling_driver"), "fake");
    assert_eq!(read(0, "scaling_governor"), "schedutil");
    assert_eq!(
        read(0, "scaling_available_frequencies"),
        "300000 600000 900000 1200000"
    );
    assert_eq!(read(0, "scaling_boost_frequencies"), "1500000");
    assert_eq!(read(0, "cpuinfo_max_freq"), "1200000", "boost is off");
    assert_eq!(cur(0), 900_000, "the lowest table frequency above 700 MHz");
    assert_eq!(read(0, "cpuinfo_cur_freq"), "900000");
    assert_eq!(quick_get(CpuId::from_u32(1).unwrap()), 900_000);

    // performance follows the highest limit, as it moves.
    write(0, "scaling_governor", "performance").unwrap();
    assert_eq!(cur(0), 1_200_000);
    write(0, "scaling_max_freq", "800000").unwrap();
    assert_eq!(read(0, "scaling_max_freq"), "800000");
    assert_eq!(cur(0), 600_000, "the highest frequency at or below 800 MHz");
    write(0, "scaling_max_freq", "5000000").unwrap();
    assert_eq!(
        read(0, "scaling_max_freq"),
        "1200000",
        "within the CPUs' limits"
    );
    assert_eq!(cur(0), 1_200_000);
    assert_eq!(cur(1), 900_000, "the other cluster is its own policy");

    // powersave, userspace.
    write(0, "scaling_governor", "powersave").unwrap();
    assert_eq!(cur(0), 300_000);
    assert_eq!(read(0, "scaling_setspeed"), "<unsupported>");
    assert!(write(0, "scaling_setspeed", "650000").is_err());
    write(0, "scaling_governor", "userspace").unwrap();
    write(0, "scaling_setspeed", "650000").unwrap();
    assert_eq!(cur(0), 900_000);
    // Under a lower limit, the frequency at or above stays within it.
    write(0, "scaling_max_freq", "800000").unwrap();
    write(0, "scaling_setspeed", "750000").unwrap();
    assert_eq!(cur(0), 600_000);
    write(0, "scaling_max_freq", "1200000").unwrap();
    write(0, "scaling_setspeed", "650000").unwrap();
    assert_eq!(cur(0), 900_000);
    assert!(write(0, "scaling_governor", "ondemand").is_err());

    // schedutil: the busiest CPU of the policy decides.
    write(0, "scaling_governor", "schedutil").unwrap();
    write(2, "scaling_governor", "powersave").unwrap();
    let idle = |busy: [u64; 2], at: u64| {
        move |cpu: CpuId| -> Option<Duration> {
            let index = cpu.as_u32() as usize;
            (index < 2).then(|| Duration::from_millis(at - busy[index]))
        }
    };
    let ms = Duration::from_millis;
    assert_eq!(run_schedutil(ms(1000), &idle([0, 0], 1000)), Some(ms(10)));
    // CPU 0 busy for all of 20 ms: 1.25 x 900 MHz, so 1200 MHz.
    run_schedutil(ms(1020), &idle([20, 0], 1020));
    assert_eq!(cur(0), 1_200_000);
    // Not due again until 10 ms after the last sample.
    assert_eq!(run_schedutil(ms(1025), &idle([25, 0], 1025)), Some(ms(5)));
    assert_eq!(cur(0), 1_200_000);
    // Both idle: the lowest frequency.
    run_schedutil(ms(1040), &idle([20, 0], 1040));
    assert_eq!(cur(0), 300_000);
    // Half busy at 300 MHz needs less than 300 MHz.
    let before = SWITCHES.lock().unwrap().len();
    run_schedutil(ms(1060), &idle([30, 0], 1060));
    assert_eq!(cur(0), 300_000);
    assert_eq!(
        SWITCHES.lock().unwrap().len(),
        before,
        "no switch to the same frequency"
    );
    assert_eq!(cur(1), 300_000, "powersave is not sampled");

    drop(registration);
    assert_eq!(EXITS.load(Ordering::Relaxed), 2);
    assert!(sysfs::read("devices/system/cpu/cpufreq/policy0/related_cpus").is_err());
    assert_eq!(quick_get(CpuId::from_u32(0).unwrap()), 0);
    assert!(
        Registration::<Fake>::new().is_ok(),
        "the slot is free again"
    );
}
