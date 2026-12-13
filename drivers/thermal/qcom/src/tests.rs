// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The TSENS driver on a simulated controller: SDM845's tsens0 registers
//! on `io::fake`, with sensor 1 in a thermal zone and sensor 3 in none.

use std::boxed::Box;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::vec::Vec;

use kernel::io::fake;
use kernel::platform::Bus;
use kernel::sync::SpinLock;
use kernel::testing::FdtBuilder;

use crate::tsens::*;

const TM: u32 = 0x0c26_3000;
const SROT: u32 = 0x0c22_2000;
const UPLOW_SPI: u32 = 506;
const CRITICAL_SPI: u32 = 508;
const GIC_PHANDLE: u32 = 1;
const TSENS_PHANDLE: u32 = 2;

/// Sn_CRITICAL_THRESHOLD, which the driver must never write.
const TM_SN_CRITICAL_THRESHOLD_OFF: usize = 0x0060;

const VALID: u64 = 1 << 21;
const LOWER: u64 = 1 << 17;
const UPPER: u64 = 1 << 18;
const CRITICAL: u64 = 1 << 19;

/// Every write to either range: (range start, offset, value).
static WRITES: SpinLock<Vec<(u32, usize, u64)>> = SpinLock::__new(Vec::new());
/// While not zero, each read of sensor 1's status gets a new temperature,
/// starting at this one, with the valid bit if `FLAKY_VALID` is set.
static FLAKY: AtomicU32 = AtomicU32::new(0);
static FLAKY_VALID: AtomicBool = AtomicBool::new(false);

fn tree() -> kestrel_core::fdt::Fdt<'static> {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[1]);
    tree.begin("intc");
    tree.strings("compatible", &["arm,gic-v3"]);
    tree.cells("#interrupt-cells", &[3]);
    tree.flag("interrupt-controller");
    tree.cells("phandle", &[GIC_PHANDLE]);
    tree.end();
    tree.begin("thermal-sensor@c263000");
    tree.strings("compatible", &["qcom,sdm845-tsens", "qcom,tsens-v2"]);
    tree.cells("reg", &[TM, 0x1ff, SROT, 0x1ff]);
    tree.cells("#qcom,sensors", &[4]);
    tree.cells("interrupt-parent", &[GIC_PHANDLE]);
    tree.cells("interrupts", &[0, UPLOW_SPI, 4, 0, CRITICAL_SPI, 4]);
    tree.strings("interrupt-names", &["uplow", "critical"]);
    tree.cells("#thermal-sensor-cells", &[1]);
    tree.cells("phandle", &[TSENS_PHANDLE]);
    tree.end();
    tree.begin("thermal-zones");
    tree.begin("cpu0-thermal");
    tree.cells("polling-delay-passive", &[250]);
    tree.cells("thermal-sensors", &[TSENS_PHANDLE, 1]);
    tree.begin("trips");
    tree.begin("cpu-alert0");
    tree.cells("temperature", &[50000]);
    tree.cells("hysteresis", &[2000]);
    tree.strings("type", &["passive"]);
    tree.end();
    tree.begin("cpu-crit");
    tree.cells("temperature", &[110000]);
    tree.cells("hysteresis", &[1000]);
    tree.strings("type", &["critical"]);
    tree.end();
    tree.end();
    tree.end();
    tree.end();
    tree.end();
    tree.finish()
}

/// A register range that records its writes.
fn recorded(start: u32) -> std::sync::Arc<fake::Region> {
    let region = fake::add(start as usize, 0x200);
    region.set_model(Box::new(move |_, offset, _, write| {
        if let Some(value) = write {
            WRITES.lock().push((start, offset, value));
        }
        None
    }));
    region
}

fn status(sensor: usize) -> usize {
    TM_SN_STATUS_OFF + 4 * sensor
}

fn threshold(tm: &fake::Region, sensor: usize) -> (u32, u32) {
    let value = tm.get(TM_SN_UPPER_LOWER_THRESHOLD_OFF + 4 * sensor, 4) as u32;
    (value & 0xfff, (value >> 12) & 0xfff)
}

fn zone_file(name: &str) -> String {
    kernel::sysfs::read(&format!("class/thermal/thermal_zone0/{name}"))
        .unwrap()
        .trim()
        .into()
}

#[test]
fn conversions_follow_the_hardware_format() {
    assert_eq!(hw_to_mc(450), 45000);
    assert_eq!(hw_to_mc(0xfff), -100, "bit 11 is the sign");
    assert_eq!(hw_to_mc(0xe70), -40000);
    assert_eq!(mc_to_hw(-40000), 0xe70);
    assert_eq!(mc_to_hw(120000), 1200);
    assert_eq!(mc_to_hw(47999), 479);
}

#[test]
fn sensors_in_zones_follow_their_trips() {
    let srot = recorded(SROT);
    // Version 2.3 (with the watchdog), enabled, sensors 0-3 on.
    srot.set(SROT_HW_VER_OFF, 4, 0x2003_0000);
    srot.set(SROT_CTRL_OFF, 4, 1 | (0xf << 3));
    let tm = fake::add(TM as usize, 0x200);
    // Out of reset: every interrupt masked, the watchdog's bark too.
    tm.set(TM_UPPER_LOWER_INT_MASK_OFF, 4, 0xffff_ffff);
    tm.set(TM_CRITICAL_INT_MASK_OFF, 4, 0xffff_ffff);
    for sensor in 0..4 {
        tm.set(status(sensor), 4, 300 | VALID);
    }
    tm.set(status(1), 4, 450 | VALID);
    // Critical thresholds the firmware set, which must stay.
    tm.set(TM_SN_CRITICAL_THRESHOLD_OFF + 4, 4, 1150);
    tm.set_model(Box::new(|_, offset, _, write| {
        if let Some(value) = write {
            WRITES.lock().push((TM, offset, value));
            return None;
        }
        let first = FLAKY.load(Ordering::Relaxed);
        if offset == TM_SN_STATUS_OFF + 4 && first != 0 {
            FLAKY.store(first + 1, Ordering::Relaxed);
            let valid = if FLAKY_VALID.load(Ordering::Relaxed) {
                VALID
            } else {
                0
            };
            return Some(u64::from(first) | valid);
        }
        None
    }));

    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.populate(tree());
    crate::tsens::THIS_MODULE.init_on(bus);
    let name = bus
        .devices()
        .into_iter()
        .find(|(_, _, bound)| *bound == Some("qcom-tsens"))
        .map(|(name, _, _)| name)
        .expect("tsens bound");

    // Interrupts on; sensor 1 alone has a zone, read once and given the
    // window below its first trip: -40 C (the lowest the hardware takes)
    // to 50 C, with its upper and lower interrupts unmasked.
    assert_eq!(tm.get(TM_INT_EN_OFF, 4), 7);
    assert_eq!(zone_file("type"), "cpu0-thermal");
    assert_eq!(zone_file("temp"), "45000");
    assert_eq!(threshold(&tm, 1), (0xe70, 500));
    assert_eq!(threshold(&tm, 3), (0, 0), "no zone, no thresholds");
    assert_eq!(
        tm.get(TM_UPPER_LOWER_INT_MASK_OFF, 4),
        0xffff_ffff & !(1 << 1) & !(1 << 17)
    );

    // Sensor 1 passes 50 C: the uplow interrupt updates its zone, whose
    // next window runs from below the trip less its hysteresis to the
    // critical trip.
    tm.set(status(1), 4, 510 | VALID | UPPER);
    // Sensor 3 crosses too, but has no zone.
    tm.set(status(3), 4, 600 | VALID | UPPER);
    assert!(kernel::irq::fake::raise(UPLOW_SPI + 32));
    let (low, high) = threshold(&tm, 1);
    assert_eq!(high, 1100);
    assert_eq!(low, 479, "48 C less one millidegree, in tenths");
    assert_eq!(zone_file("temp"), "51000");

    // Back down below 48 C: the lower threshold fires.
    tm.set(status(1), 4, 470 | VALID | LOWER);
    assert!(kernel::irq::fake::raise(UPLOW_SPI + 32));
    assert_eq!(threshold(&tm, 1), (0xe70, 500));

    // Without a valid sample the reading falls back to a stable one, and
    // fails if there is none.
    tm.set(status(1), 4, 460);
    assert_eq!(zone_file("temp"), "46000");
    FLAKY.store(440, Ordering::Relaxed);
    assert_eq!(zone_file("temp"), "", "three different samples: EAGAIN");
    // A valid sample is taken at once.
    FLAKY.store(440, Ordering::Relaxed);
    FLAKY_VALID.store(true, Ordering::Relaxed);
    assert_eq!(zone_file("temp"), "44000");
    FLAKY.store(0, Ordering::Relaxed);

    // A critical violation on an unmasked sensor masks and clears it.
    tm.set(TM_CRITICAL_INT_MASK_OFF, 4, 0xffff_ffff & !(1 << 1));
    tm.set(status(1), 4, 1160 | VALID | UPPER | CRITICAL);
    let before = WRITES.lock().len();
    assert!(kernel::irq::fake::raise(CRITICAL_SPI + 32));
    assert_eq!(tm.get(TM_CRITICAL_INT_MASK_OFF, 4), 0xffff_ffff);
    let critical_writes: Vec<(usize, u64)> = WRITES.lock()[before..]
        .iter()
        .map(|&(_, offset, value)| (offset, value))
        .collect();
    assert_eq!(
        critical_writes,
        [
            (TM_CRITICAL_INT_MASK_OFF, 0xffff_ffff),
            (TM_CRITICAL_INT_CLEAR_OFF, 1 << 1),
            (TM_CRITICAL_INT_CLEAR_OFF, 0),
        ]
    );

    // Unbinding switches the interrupts off and removes the zone.
    assert!(bus.unbind(&name));
    assert_eq!(tm.get(TM_INT_EN_OFF, 4), 0);
    assert!(kernel::sysfs::read("class/thermal/thermal_zone0/type").is_err());
    assert!(!kernel::irq::fake::raise(UPLOW_SPI + 32));

    // The driver never wrote SROT, a critical threshold or the
    // watchdog's bits.
    for &(range, offset, value) in WRITES.lock().iter() {
        assert_eq!(range, TM, "SROT written at {offset:#x}");
        assert!(
            !(TM_SN_CRITICAL_THRESHOLD_OFF..TM_SN_STATUS_OFF).contains(&offset),
            "critical threshold written at {offset:#x}"
        );
        if offset == TM_CRITICAL_INT_MASK_OFF || offset == TM_CRITICAL_INT_CLEAR_OFF {
            let old_bits = if offset == TM_CRITICAL_INT_MASK_OFF {
                0xc000_0000
            } else {
                0
            };
            assert_eq!(value & 0xc000_0000, old_bits, "watchdog bits changed");
        }
    }
    assert_eq!(tm.get(TM_SN_CRITICAL_THRESHOLD_OFF + 4, 4), 1150);
}
