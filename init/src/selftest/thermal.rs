// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests of thermal monitoring: a phone's TSENS controllers and the
//! zones they feed, read through /sys/class/thermal.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// The zones' types and temperatures (millidegrees Celsius), by number.
fn zones() -> Vec<(u32, String, Option<i32>)> {
    (0..256)
        .filter_map(|id| {
            let dir = format!("class/thermal/thermal_zone{id}");
            let name = kernel::sysfs::read(&format!("{dir}/type")).ok()?;
            let temp = kernel::sysfs::read(&format!("{dir}/temp"))
                .ok()
                .and_then(|text| text.trim().parse().ok());
            Some((id, String::from(name.trim()), temp))
        })
        .collect()
}

pub fn a_phones_sensors_read_its_temperatures() -> Result<(), String> {
    let controllers: Vec<_> = kernel::platform::BUS
        .devices()
        .into_iter()
        .filter(|(_, node, _)| {
            node.as_ref().is_some_and(|node| {
                node.property_match_string(c"compatible", c"qcom,tsens-v2")
                    .is_ok()
            })
        })
        .collect();
    if controllers.is_empty() {
        kestrel_core::kprintln!("        (no TSENS controller on this machine; not exercised)");
        return Ok(());
    }
    for (name, _, driver) in &controllers {
        check!(
            *driver == Some("qcom-tsens"),
            "{} is bound to {driver:?}",
            name.to_str().unwrap_or("a controller")
        );
    }
    let zones = zones();
    check!(
        zones.len() >= controllers.len(),
        "{} zones for {} controllers",
        zones.len(),
        controllers.len()
    );
    let mut line = String::new();
    for (id, name, temp) in &zones {
        let Some(temp) = temp else {
            return Err(format!("thermal_zone{id} ({name}) has no temperature"));
        };
        // A phone on a desk: neither frozen nor near its critical trips.
        check!(
            (0..100_000).contains(temp),
            "{name} reads {temp} millidegrees"
        );
        line.push_str(&format!(" {name}={}.{}", temp / 1000, temp % 1000 / 100));
    }
    kestrel_core::kprintln!("        {} zones (C):{line}", zones.len());
    Ok(())
}
