// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests of CPU frequency scaling: the cpufreq core with a software
//! driver where the machine has no driver of its own (QEMU), and a
//! phone's CPUFreq hardware, whose clusters must really run faster at a
//! higher frequency.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use core::time::Duration;

use kernel::cpu::CpuId;
use kernel::cpufreq::{self, Policy, PolicyData, TableBox, TableBuilder, TableIndex};
use kernel::prelude::*;
use kestrel_core::time;
use kestrel_linux::file::MemoryDevice;
use kestrel_linux::process::Exit;

use super::{busybox, wait_until};

fn policy_file(policy: u32, name: &str) -> String {
    format!("devices/system/cpu/cpufreq/policy{policy}/{name}")
}

fn read(policy: u32, name: &str) -> Result<String, String> {
    kernel::sysfs::read(&policy_file(policy, name))
        .map(|text| String::from(text.trim()))
        .map_err(|error| format!("reading policy{policy}/{name}: {error:?}"))
}

fn write(policy: u32, name: &str, text: &str) -> Result<(), String> {
    kernel::sysfs::write(&policy_file(policy, name), text)
        .map_err(|error| format!("writing {text} to policy{policy}/{name}: {error:?}"))
}

/// The policies there are, by number.
fn policies() -> Vec<u32> {
    (0..kernel::cpu::nr_cpu_ids())
        .filter(|&id| kernel::sysfs::read(&policy_file(id, "related_cpus")).is_ok())
        .collect()
}

/// The frequency the software driver's CPUs run at, in kHz.
static SOFT_KHZ: AtomicU32 = AtomicU32::new(0);

/// A driver for CPUs without one: a single policy for every CPU, at one
/// of four frequencies, switched by remembering it.
struct SoftCpufreq;

#[vtable]
impl cpufreq::Driver for SoftCpufreq {
    const NAME: &'static CStr = c"selftest-cpufreq";
    const FLAGS: u16 = 0;
    const BOOST_ENABLED: bool = false;
    type PData = kernel::sync::Arc<TableBox>;

    fn init(policy: &mut Policy) -> Result<Self::PData> {
        for cpu in 0..kernel::cpu::nr_cpu_ids() {
            if let Some(cpu) = CpuId::from_u32(cpu) {
                policy.cpus().set(cpu);
            }
        }
        let mut builder = TableBuilder::new();
        for mhz in [400, 800, 1200, 1600] {
            builder.add(kernel::clk::Hertz::from_mhz(mhz), 0, 0)?;
        }
        let table = builder.to_table()?;
        policy.set_freq_table(&table);
        SOFT_KHZ.store(800_000, Ordering::Relaxed);
        Ok(kernel::sync::Arc::new(table, GFP_KERNEL)?)
    }

    fn verify(data: &mut PolicyData) -> Result {
        data.generic_verify()
    }

    fn target_index(policy: &mut Policy, index: TableIndex) -> Result {
        let table = policy.data::<Self::PData>().ok_or(EINVAL)?;
        let khz = table.freq(index)?.as_hz() / 1000;
        SOFT_KHZ.store(khz as u32, Ordering::Relaxed);
        Ok(())
    }

    fn get(_policy: &mut Policy) -> Result<u32> {
        Ok(SOFT_KHZ.load(Ordering::Relaxed))
    }
}

/// What BusyBox does with policy 0: list its frequencies, switch it to
/// powersave and read the frequency it is at.
const POLICY_SCRIPT: &str = "cd /sys/devices/system/cpu/cpufreq/policy0 && \
                             cat scaling_available_frequencies && \
                             echo powersave > scaling_governor && \
                             cat scaling_governor scaling_cur_freq";

pub fn a_software_drivers_policy_follows_its_governors() -> Result<(), String> {
    let registration = match cpufreq::Registration::<SoftCpufreq>::new() {
        Ok(registration) => registration,
        Err(error) if error == EEXIST => {
            kestrel_core::kprintln!("        (the machine has a cpufreq driver; not exercised)");
            return Ok(());
        }
        Err(error) => return Err(format!("registering: {error:?}")),
    };
    let result = check_soft_policy();
    drop(registration);
    check!(policies().is_empty(), "the policy outlived its driver");
    result
}

fn check_soft_policy() -> Result<(), String> {
    let cpus = kernel::cpu::nr_cpu_ids();
    check!(policies() == [0], "policies {:?}", policies());
    let expected: Vec<String> = (0..cpus).map(|cpu| format!("{cpu}")).collect();
    check!(
        read(0, "related_cpus")? == expected.join(" "),
        "related_cpus is {:?}",
        read(0, "related_cpus")?
    );
    check!(read(0, "scaling_governor")? == "schedutil", "not schedutil");

    // User space sees and drives the policy through /sys.
    if busybox::present() {
        let arguments: [&[u8]; 3] = [b"sh", b"-c", POLICY_SCRIPT.as_bytes()];
        let (exit, text) = busybox::shell(&arguments, Arc::new(MemoryDevice::null()))?;
        // Linux ends each frequency with a space, the last one too.
        let expected = "400000 800000 1200000 1600000 \npowersave\n400000\n";
        if exit != Exit::Code(0) || text != expected {
            for line in text.lines() {
                kestrel_core::kprintln!("        | {line}");
            }
            return Err(format!("the policy script ended with {exit:?}"));
        }
        check!(SOFT_KHZ.load(Ordering::Relaxed) == 400_000, "not switched");
    }

    // schedutil follows the load: a CPU kept busy drives the policy to
    // its highest frequency, and once it is idle the frequency falls.
    write(0, "scaling_governor", "powersave")?;
    write(0, "scaling_governor", "schedutil")?;
    let busy_cpu = if cpus > 1 { 1 } else { 0 };
    let stop = Arc::new(AtomicBool::new(false));
    let spinning = stop.clone();
    let task = kestrel_sched::spawn_on(busy_cpu as usize, "cpufreq-load", move || {
        while !spinning.load(Ordering::Relaxed) {
            core::hint::spin_loop();
        }
    })
    .ok_or_else(|| String::from("out of memory"))?;
    let rose = wait_until(Duration::from_secs(2), || {
        SOFT_KHZ.load(Ordering::Relaxed) == 1_600_000
    });
    stop.store(true, Ordering::Relaxed);
    check!(
        wait_until(Duration::from_secs(1), || task.is_finished()),
        "the load did not stop"
    );
    check!(
        rose,
        "a busy CPU left the policy at {} kHz",
        SOFT_KHZ.load(Ordering::Relaxed)
    );
    check!(
        wait_until(Duration::from_secs(3), || {
            SOFT_KHZ.load(Ordering::Relaxed) < 1_600_000
        }),
        "idle CPUs kept the policy at its highest frequency"
    );
    Ok(())
}

/// How long `rounds` of dependent arithmetic take on CPU `cpu`: the
/// shortest of three tries, as the CPU may have other work now and then.
fn time_loop(cpu: u32, rounds: u64) -> Result<Duration, String> {
    let mut best = Duration::MAX;
    for _ in 0..3 {
        let nanos = Arc::new(AtomicU64::new(0));
        let result = nanos.clone();
        let task = kestrel_sched::spawn_on(cpu as usize, "cpufreq-loop", move || {
            let start = time::now();
            let mut value = 1u64;
            for round in 0..rounds {
                value = core::hint::black_box(value.wrapping_mul(6364136223846793005) ^ round);
            }
            core::hint::black_box(value);
            result.store(
                (time::now() - start).as_nanos() as u64 + 1,
                Ordering::Release,
            );
        })
        .ok_or_else(|| String::from("out of memory"))?;
        check!(
            wait_until(Duration::from_secs(10), || task.is_finished()),
            "the loop on cpu{cpu} did not finish"
        );
        best = best.min(Duration::from_nanos(nanos.load(Ordering::Acquire)));
    }
    Ok(best)
}

/// The lowest and highest of a policy's frequencies, in kHz.
fn limits(policy: u32) -> Result<(u32, u32), String> {
    let freqs: Vec<u32> = read(policy, "scaling_available_frequencies")?
        .split_whitespace()
        .filter_map(|freq| freq.parse().ok())
        .collect();
    match (freqs.iter().min(), freqs.iter().max()) {
        (Some(&min), Some(&max)) if min < max => Ok((min, max)),
        _ => Err(format!("policy{policy} has frequencies {freqs:?}")),
    }
}

/// Run `policy` at `khz` (userspace governor) and time the loop on its
/// first CPU.
fn time_at(policy: u32, khz: u32, rounds: u64) -> Result<Duration, String> {
    write(policy, "scaling_setspeed", &format!("{khz}"))?;
    let cur = read(policy, "scaling_cur_freq")?;
    check!(
        cur == format!("{khz}"),
        "policy{policy} is at {cur}, not {khz}"
    );
    time_loop(policy, rounds)
}

pub fn a_phones_clusters_run_faster_at_a_higher_frequency() -> Result<(), String> {
    let bound = kernel::platform::BUS
        .devices()
        .into_iter()
        .any(|(_, _, driver)| driver == Some("qcom-cpufreq-hw"));
    if !bound {
        kestrel_core::kprintln!("        (no CPUFreq hardware on this machine; not exercised)");
        return Ok(());
    }
    let policies = policies();
    check!(policies.len() >= 2, "policies {policies:?}");
    for &policy in &policies {
        let (min, max) = limits(policy)?;
        let cpus = read(policy, "related_cpus")?;
        // Each policy cools its CPUs in the thermal zones that name them.
        let cdev = format!("cpufreq-cpu{policy}");
        check!(
            (0..64).any(|id| {
                kernel::sysfs::read(&format!("class/thermal/cooling_device{id}/type"))
                    .is_ok_and(|name| name.trim() == cdev)
            }),
            "no cooling device {cdev}"
        );

        let governor = read(policy, "scaling_governor")?;
        write(policy, "scaling_governor", "userspace")?;
        let rounds = 4_000_000;
        let timed = time_at(policy, min, rounds).and_then(|slow| {
            let fast = time_at(policy, max, rounds)?;
            Ok((slow, fast))
        });
        write(policy, "scaling_governor", &governor)?;
        let (slow, fast) = timed?;
        // The loop is the CPU's alone (no memory traffic): its speed
        // follows the clock. Allow for the CPU being shared now and then:
        // at least 60% of the frequency's gain, in tenths.
        let speedup = slow.as_nanos() * 10 / fast.as_nanos().max(1);
        let ratio = u128::from(max) * 10 / u128::from(min);
        kestrel_core::kprintln!(
            "        policy{policy} (cpus {cpus}): {} -> {} MHz, the loop {}.{}x faster ({:?} -> {:?})",
            min / 1000,
            max / 1000,
            speedup / 10,
            speedup % 10,
            slow,
            fast
        );
        check!(
            speedup * 10 > ratio * 6,
            "policy{policy}: {}.{}x faster for {}.{}x the frequency",
            speedup / 10,
            speedup % 10,
            ratio / 10,
            ratio % 10
        );
    }
    Ok(())
}
