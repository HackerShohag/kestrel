// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The battery and the charger of a phone, read as programs do. Nothing
//! is written to either.

use alloc::format;
use alloc::string::String;

use kernel::power_supply::{self, Property, Value};

/// Every supply gives all its properties; a battery's are plausible.
pub fn supplies_report() -> Result<(), String> {
    let names = power_supply::names();
    let expected = kernel::platform::BUS.devices().iter().any(|(_, node, _)| {
        node.as_ref()
            .is_some_and(|node| node.node().is_compatible("qcom,pmi8998-charger"))
    });
    if names.is_empty() {
        check!(!expected, "a charger, but no power supply");
        kestrel_core::kprintln!("        (no battery or charger here; not exercised)");
        return Ok(());
    }
    for name in &names {
        let path = format!("class/power_supply/{name}/uevent");
        let text = kernel::sysfs::read(&path).map_err(|error| format!("{path}: {error:?}"))?;
        for line in text.lines().skip(1) {
            let line = line.strip_prefix("POWER_SUPPLY_").unwrap_or(line);
            kestrel_core::kprintln!("        {line}");
        }
    }
    if expected {
        check!(names.len() == 2, "not a battery and a charger: {names:?}");
    }
    let Some(battery) = names.iter().find(|name| name.starts_with("bq27")) else {
        return Ok(());
    };
    let int = |property| match power_supply::get_property(battery, property) {
        Ok(Value::Int(value)) => Ok(value),
        other => Err(format!("{battery}: {}: {other:?}", property.text())),
    };
    for (property, plausible) in [
        (Property::Present, 1..=1),
        (Property::VoltageNow, 2_500_000..=4_600_000),
        (Property::CurrentNow, -8_000_000..=8_000_000),
        (Property::Capacity, 0..=100),
        (Property::Temp, -200..=700),
        (Property::ChargeFull, 500_000..=5_000_000),
        (Property::ChargeFullDesign, 500_000..=5_000_000),
    ] {
        let value = int(property)?;
        check!(
            plausible.contains(&value),
            "implausible {} of {value}",
            property.text()
        );
    }
    Ok(())
}
