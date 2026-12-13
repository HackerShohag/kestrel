// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

use core::sync::atomic::{AtomicI32, AtomicU64, AtomicUsize, Ordering};

use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use super::*;
use crate::testing::FdtBuilder;

/// A sensor whose temperature the test sets, recording the windows it is
/// given and the critical calls.
struct Sensor {
    temperature: AtomicI32,
    windows: SpinLock<Vec<(i32, i32)>>,
    reads: AtomicUsize,
    critical: AtomicUsize,
}

impl Sensor {
    fn new(temperature: i32) -> Arc<Sensor> {
        Arc::new(Sensor {
            temperature: AtomicI32::new(temperature),
            windows: SpinLock::new(Vec::new()),
            reads: AtomicUsize::new(0),
            critical: AtomicUsize::new(0),
        })
    }

    fn last_window(&self) -> (i32, i32) {
        *self.windows.lock().last().unwrap()
    }
}

impl ZoneOps for Sensor {
    fn get_temp(&self) -> Result<i32> {
        self.reads.fetch_add(1, Ordering::Relaxed);
        Ok(self.temperature.load(Ordering::Relaxed))
    }

    fn set_trips(&self, low: i32, high: i32) -> Result {
        self.windows.lock().push((low, high));
        Ok(())
    }

    fn critical(&self, _name: &str) {
        self.critical.fetch_add(1, Ordering::Relaxed);
    }
}

/// A fan with four states (0 to 3).
struct Fan {
    state: AtomicU64,
}

impl CoolingOps for Fan {
    fn get_max_state(&self) -> Result<u64> {
        Ok(3)
    }

    fn get_cur_state(&self) -> Result<u64> {
        Ok(self.state.load(Ordering::Relaxed))
    }

    fn set_cur_state(&self, state: u64) -> Result {
        self.state.store(state, Ordering::Relaxed);
        Ok(())
    }
}

/// A sensor with two channels; channel 1's zone has a passive trip at
/// 50 C (hysteresis 2 C) cooled by the fan, and a critical one at 90 C.
fn tree() -> FwNode {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.begin("sensor@1000");
    tree.cells("#thermal-sensor-cells", &[1]);
    tree.cells("phandle", &[1]);
    tree.end();
    tree.begin("fan");
    tree.cells("#cooling-cells", &[2]);
    tree.cells("phandle", &[2]);
    tree.end();
    tree.begin("thermal-zones");
    tree.begin("board-thermal");
    tree.cells("polling-delay-passive", &[250]);
    tree.cells("thermal-sensors", &[1, 1]);
    tree.begin("trips");
    tree.begin("alert");
    tree.cells("temperature", &[50000]);
    tree.cells("hysteresis", &[2000]);
    tree.strings("type", &["passive"]);
    tree.cells("phandle", &[3]);
    tree.end();
    tree.begin("crit");
    tree.cells("temperature", &[90000]);
    tree.cells("hysteresis", &[1000]);
    tree.strings("type", &["critical"]);
    tree.end();
    tree.end();
    tree.begin("cooling-maps");
    tree.begin("map0");
    tree.cells("trip", &[3]);
    tree.cells("cooling-device", &[2, 0xffff_ffff, 0xffff_ffff]);
    tree.end();
    tree.end();
    tree.end();
    tree.end();
    tree.end();
    FwNode::root(tree.finish()).unwrap()
}

/// Zone `index`'s sysfs file `name`, trimmed.
fn sys(zone: &ThermalZone, name: &str) -> rust_alloc::string::String {
    let text = sysfs::read(&rust_alloc::format!(
        "class/thermal/thermal_zone{}/{name}",
        zone.id()
    ))
    .unwrap();
    rust_alloc::string::String::from(text.trim_end())
}

/// Move the kernel's (simulated) clock on.
fn pass(millis: u32) {
    crate::time::delay::msleep(millis);
}

#[test]
fn trips_hysteresis_step_wise_cooling_and_critical() {
    let root = tree();
    let sensor_node = (*root.get_child_by_name(c"sensor").unwrap()).clone();
    let fan_node = (*root.get_child_by_name(c"fan").unwrap()).clone();

    // Channel 0 has no zone.
    assert_eq!(
        ThermalZone::of_register(&sensor_node, 0, Sensor::new(0)).err(),
        Some(ENODEV)
    );

    // A cooling device first, the zone after: it binds either way.
    let fan = Arc::new(Fan {
        state: AtomicU64::new(0),
    });
    let cdev = CoolingDevice::of_register(Some(&fan_node), "fan", fan.clone()).unwrap();
    let sensor = Sensor::new(40000);
    let zone = ThermalZone::of_register(&sensor_node, 1, sensor.clone()).unwrap();
    assert_eq!(zone.name(), "board-thermal");
    assert_eq!(zone.trips().len(), 2);
    // Cool: the window reaches up to the first trip.
    assert_eq!(sensor.last_window(), (i32::MIN + 1, 50000));
    assert_eq!(sys(&zone, "type"), "board-thermal");
    assert_eq!(sys(&zone, "temp"), "40000");
    assert_eq!(sys(&zone, "trip_point_0_temp"), "50000");
    assert_eq!(sys(&zone, "trip_point_1_type"), "critical");
    assert_eq!(sys(&zone, "trip_point_0_hyst"), "2000");

    let set = |temperature: i32| {
        sensor.temperature.store(temperature, Ordering::Relaxed);
        zone.update();
    };
    // Past the passive trip: one step of cooling, the window now from
    // just below the trip less its hysteresis to the critical trip.
    set(55000);
    assert_eq!(fan.state.load(Ordering::Relaxed), 1);
    assert_eq!(sensor.last_window(), (47999, 90000));
    // Rising: a step each time, up to the fan's last state.
    set(60000);
    set(61000);
    set(62000);
    assert_eq!(fan.state.load(Ordering::Relaxed), 3);
    assert_eq!(cdev.state(), 3);
    // Falling but still above the threshold: one step back.
    set(58000);
    assert_eq!(fan.state.load(Ordering::Relaxed), 2);
    // Under the trip but within its hysteresis: still throttled.
    set(49000);
    assert_eq!(fan.state.load(Ordering::Relaxed), 1);
    // While a passive trip is crossed the zone is polled.
    let reads = sensor.reads.load(Ordering::Relaxed);
    pass(300);
    assert!(run_due_polls().is_some());
    assert!(
        sensor.reads.load(Ordering::Relaxed) > reads,
        "the zone was polled"
    );
    // Below the threshold (48 C): the trip is left, the fan stops, and no
    // more polling.
    set(47000);
    assert_eq!(fan.state.load(Ordering::Relaxed), 0);
    assert_eq!(sensor.last_window(), (i32::MIN + 1, 50000));
    assert_eq!(run_due_polls(), None);

    // Root sets the fan by hand through sysfs.
    let cur = rust_alloc::format!("class/thermal/cooling_device{}/cur_state", cdev.id());
    sysfs::write(&cur, "2\n").unwrap();
    assert_eq!(fan.state.load(Ordering::Relaxed), 2);
    assert_eq!(sysfs::write(&cur, "4"), Err(EINVAL));
    assert_eq!(sysfs::read(&cur).unwrap(), "2\n");

    // The critical trip calls the driver's handler once, as it is
    // crossed.
    set(95000);
    set(96000);
    assert_eq!(sensor.critical.load(Ordering::Relaxed), 1);

    // Unregistering the cooling device lets it go; the zone stays.
    set(40000);
    let cdev_id = cdev.id();
    drop(cdev);
    assert!(
        sysfs::read(&rust_alloc::format!(
            "class/thermal/cooling_device{cdev_id}/type"
        ))
        .is_err()
    );
    set(60000);
    assert_eq!(fan.state.load(Ordering::Relaxed), 0, "no longer bound");
    let zone_id = zone.id();
    drop(zone);
    assert!(
        sysfs::read(&rust_alloc::format!(
            "class/thermal/thermal_zone{zone_id}/temp"
        ))
        .is_err()
    );
}
