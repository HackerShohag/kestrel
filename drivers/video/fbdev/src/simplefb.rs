// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2013, Stephen Warren

// Translated in part from Linux 7.3.5's drivers/video/fbdev/simplefb.c
// (GPL-2.0-only), onto kestrel-rfl: the clocks, regulators and power
// domains of the `simple-framebuffer` node.

//! The framebuffer the boot loader left running (`simple-framebuffer`):
//! the clocks, supplies and power domains its node names stay on for as
//! long as the driver is bound, so that the display hardware the boot
//! loader set up keeps working when the kernel turns off what nobody
//! uses.
//!
//! Linux's driver also registers the framebuffer device; here the kernel
//! console draws on it (`kestrel-fbcon`), which needs nothing bound.
//!
//! As in Linux, a resource that cannot be had is only complained about:
//! the most likely cause is a device tree that does not match what the
//! boot loader did, and the display may well work regardless. Only a
//! provider that has not come yet defers the probe.

use alloc::vec::Vec;

use kernel::clk::{self, Clk};
use kernel::device::{Bound, Core, Device};
use kernel::of;
use kernel::platform;
use kernel::pm_domain::{self, Attached};
use kernel::prelude::*;
use kernel::regulator;
use kernel::str::CString;

const SUPPLY_SUFFIX: &str = "-supply";

/// A bound framebuffer: what it holds on. Dropping it lets go.
pub struct SimpleFb {
    clks: Vec<Clk>,
    genpds: Vec<Attached>,
    regulator_count: usize,
}

impl SimpleFb {
    /// How many clocks, supplies and power domains it holds.
    pub fn held(&self) -> (usize, usize, usize) {
        (self.clks.len(), self.regulator_count, self.genpds.len())
    }
}

/// `simplefb_clocks_get` and `simplefb_clocks_enable`.
fn simplefb_clocks_get(dev: &Device<Bound>) -> Result<Vec<Clk>> {
    let Some(node) = dev.fwnode() else {
        return Ok(Vec::new());
    };
    let mut clks = Vec::new();
    for i in 0.. {
        match clk::of_get(node, i) {
            Ok(clock) => clks.push(clock),
            Err(error) if error == ENOENT => break,
            Err(error) if error == EPROBE_DEFER => return Err(error),
            Err(error) => {
                dev_err!(
                    dev,
                    "simplefb_clocks_get: clock {} not found: {:?}\n",
                    i,
                    error
                );
            }
        }
    }
    let mut enabled = Vec::with_capacity(clks.len());
    for (i, clock) in clks.into_iter().enumerate() {
        match clock.prepare_enable() {
            Ok(()) => enabled.push(clock),
            Err(error) => {
                dev_err!(
                    dev,
                    "simplefb_clocks_enable: failed to enable clock {}: {:?}\n",
                    i,
                    error
                );
            }
        }
    }
    Ok(enabled)
}

/// `simplefb_regulators_get` and `simplefb_regulators_enable`: every
/// `<name>-supply`, held until the driver is unbound.
fn simplefb_regulators_get(dev: &Device<Bound>) -> Result<usize> {
    let Some(node) = dev.fwnode() else {
        return Ok(0);
    };
    let mut count = 0;
    for (property, _) in node.node().properties() {
        let Some(name) = property.strip_suffix(SUPPLY_SUFFIX) else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        let name = CString::try_from_fmt(format_args!("{name}"))?;
        match regulator::devm_enable_optional(dev, &name) {
            Ok(()) => count += 1,
            Err(error) if error == EPROBE_DEFER => return Err(error),
            Err(error) => {
                dev_err!(dev, "regulator {} not found: {:?}\n", name, error);
            }
        }
    }
    Ok(count)
}

/// `simplefb_attach_genpds`: a node with one power domain is in it
/// through the bus; with several, the driver attaches each.
fn simplefb_attach_genpds(dev: &Device<Bound>) -> Result<Vec<Attached>> {
    let Some(node) = dev.fwnode() else {
        return Ok(Vec::new());
    };
    let num_genpds = pm_domain::count(node);
    if num_genpds <= 1 {
        return Ok(Vec::new());
    }
    let mut genpds = Vec::with_capacity(num_genpds);
    for i in 0..num_genpds as u32 {
        match Attached::by_index(dev, i) {
            Ok(attached) => genpds.push(attached),
            Err(error) if error == EPROBE_DEFER => return Err(error),
            Err(error) => {
                dev_warn!(dev, "failed to attach domain {}: {:?}\n", i, error);
            }
        }
    }
    Ok(genpds)
}

/// `simplefb_probe`, the part that holds the hardware on.
fn simplefb_probe(pdev: &platform::Device<Core<'_>>) -> Result<SimpleFb> {
    let dev: &Device<Bound> = pdev.as_ref();
    let clks = simplefb_clocks_get(dev)?;
    let regulator_count = simplefb_regulators_get(dev)?;
    let genpds = simplefb_attach_genpds(dev)?;
    Ok(SimpleFb {
        clks,
        genpds,
        regulator_count,
    })
}

kernel::of_device_table!(
    SIMPLEFB_OF_MATCH,
    (),
    [(of::DeviceId::new(c"simple-framebuffer"), ())]
);

struct SimplefbDriver;

impl platform::Driver for SimplefbDriver {
    type IdInfo = ();
    type Data<'bound> = SimpleFb;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&SIMPLEFB_OF_MATCH);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<SimpleFb, Error> + 'bound {
        simplefb_probe(pdev)
    }
}

kernel::module_platform_driver! {
    type: SimplefbDriver,
    name: "simple-framebuffer",
    authors: ["Stephen Warren <swarren@wwwdotorg.org>"],
    description: "Simple framebuffer driver",
    license: "GPL v2",
}
