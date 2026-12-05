// SPDX-License-Identifier: GPL-2.0-only

// Copyright 2008 Wolfson Microelectronics PLC.
// Author: Mark Brown <broonie@opensource.wolfsonmicro.com>
// Copyright (c) 2009 Nokia Corporation
// Roger Quadros <ext-roger.quadros@nokia.com>

// Translated from Linux 7.3.5's drivers/regulator/fixed.c
// (GPL-2.0-or-later, used here under GPL-2.0), onto kestrel-rfl.

//! Fixed voltage regulators: a rail of one voltage that is always there
//! (a battery's, a PMIC output nothing votes for), or that one GPIO
//! switches (a load switch in front of a panel or a touchscreen).
//!
//! Differences from Linux: only `regulator-fixed` is matched; the variants
//! switched by a clock (`regulator-fixed-clock`) or a power domain's
//! performance state (`regulator-fixed-domain`) are not. The optional
//! under-voltage interrupt is not requested, as Kestrel's regulators have
//! no notifications, and `off-on-delay-us` is not kept. An enable GPIO is
//! not shared between regulators (Linux's `GPIOD_FLAGS_BIT_NONEXCLUSIVE`):
//! a second regulator naming the same line fails to probe.

use alloc::sync::Arc;

use kernel::device::Core;
use kernel::gpio::consumer::{GpioDesc, GpiodFlags};
use kernel::prelude::*;
use kernel::regulator::driver::{self, Registration, RegulatorConfig, RegulatorDesc, RegulatorOps};
use kernel::{of, platform};

/// Linux's `fixed_voltage_ops`: nothing to do, the core drives the enable
/// GPIO if there is one.
struct FixedVoltage;

impl RegulatorOps for FixedVoltage {
    fn has_enable(&self) -> bool {
        false
    }
}

struct RegFixedVoltageDriver;

kernel::of_device_table!(
    FIXED_OF_MATCH,
    (),
    [(of::DeviceId::new(c"regulator-fixed"), ())]
);

impl platform::Driver for RegFixedVoltageDriver {
    type IdInfo = ();
    type Data<'bound> = Registration;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&FIXED_OF_MATCH);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<Registration, Error> + 'bound {
        reg_fixed_voltage_probe(pdev)
    }
}

/// `reg_fixed_voltage_probe`, with `of_get_fixed_voltage_config`.
fn reg_fixed_voltage_probe(pdev: &platform::Device<Core<'_>>) -> Result<Registration> {
    let dev = pdev.as_ref();
    let node = dev.fwnode().ok_or(ENODEV)?.clone();

    let mut desc = RegulatorDesc::new(CString::try_from_str("")?);
    let mut constraints = driver::of_get_regulator_init_data(&node, &desc);
    constraints.apply_uv = false;

    if constraints.min_uv != constraints.max_uv {
        dev_err!(dev, "Fixed regulator specified with variable voltages\n");
        return Err(EINVAL);
    }
    let microvolts = constraints.min_uv;
    let enabled_at_boot = constraints.boot_on;

    desc.name = match &constraints.name {
        Some(name) => name.clone(),
        None => {
            dev_err!(dev, "Failed to allocate supply name\n");
            return Err(ENOMEM);
        }
    };
    if let Some(us) = node.property_read::<u32>(c"startup-delay-us").optional() {
        desc.enable_time = us;
    }
    if node.property_present(c"vin-supply") {
        desc.supply_name = Some(CString::try_from_str("vin")?);
    }
    if microvolts != 0 {
        desc.n_voltages = 1;
    }
    desc.fixed_uv = microvolts as u32;

    // The signal will be inverted by the GPIO core if flagged so in the
    // descriptor.
    let gflags = if enabled_at_boot {
        GpiodFlags::OutHigh
    } else {
        GpiodFlags::OutLow
    };
    let ena_gpiod = GpioDesc::get_optional(dev, None, gflags)
        .inspect_err(|error| dev_err!(dev, "can't get GPIO: {:?}\n", error))?;

    let name = desc.name.clone();
    let registration = driver::register(
        desc,
        Arc::new(FixedVoltage),
        RegulatorConfig {
            node: Some(node.clone()),
            dev_node: Some(node),
            constraints,
            ena_gpiod,
        },
    )
    .inspect_err(|error| {
        if *error != EPROBE_DEFER {
            dev_err!(dev, "Failed to register regulator: {:?}\n", error);
        }
    })?;

    dev_dbg!(dev, "{} supplying {}uV\n", name, microvolts);
    Ok(registration)
}

kernel::module_platform_driver! {
    type: RegFixedVoltageDriver,
    name: "reg-fixed-voltage",
    authors: ["Mark Brown <broonie@opensource.wolfsonmicro.com>"],
    description: "Fixed voltage regulator",
    license: "GPL",
}

#[cfg(test)]
mod tests;
