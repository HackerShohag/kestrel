// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

use std::boxed::Box;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::vec::Vec;

use kernel::clk::provider::{self, ClkInitData, ClkOps, OneCell};
use kernel::device::property::FwNode;
use kernel::platform::Bus;
use kernel::pm_domain::{self, GenericPmDomain, PowerDomainOps};
use kernel::prelude::*;
use kernel::regulator::driver::{self, RegulatorConfig, RegulatorDesc, RegulatorOps};
use kernel::str::CString;
use kernel::testing::FdtBuilder;

/// A gate: on while enabled.
struct Gate(AtomicBool);

impl ClkOps for Gate {
    fn enable(&self) -> Result {
        self.0.store(true, Ordering::Release);
        Ok(())
    }
    fn disable(&self) {
        self.0.store(false, Ordering::Release);
    }
    fn is_enabled(&self) -> Option<bool> {
        Some(self.0.load(Ordering::Acquire))
    }
}

/// A switched supply.
struct Switch(AtomicBool);

impl RegulatorOps for Switch {
    fn enable(&self) -> Result {
        self.0.store(true, Ordering::Release);
        Ok(())
    }
    fn disable(&self) -> Result {
        self.0.store(false, Ordering::Release);
        Ok(())
    }
    fn is_enabled(&self) -> Result<bool> {
        Ok(self.0.load(Ordering::Acquire))
    }
}

/// A power domain that counts how often it was powered on.
struct Domain(AtomicU32);

impl PowerDomainOps for Domain {
    fn power_on(&self) -> Result {
        self.0.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

#[test]
fn the_boot_framebuffer_keeps_its_clocks_supplies_and_domains_on() {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.begin("fb-clocks");
    tree.cells("#clock-cells", &[1]);
    tree.cells("phandle", &[1]);
    tree.end();
    tree.begin("fb-vddio");
    tree.cells("phandle", &[2]);
    tree.end();
    tree.begin("fb-domains");
    tree.cells("#power-domain-cells", &[1]);
    tree.cells("phandle", &[3]);
    tree.end();
    tree.begin("chosen");
    tree.begin("framebuffer");
    tree.strings("compatible", &["simple-framebuffer"]);
    // The second clock has no provider entry: complained about, not a
    // reason to fail.
    tree.cells("clocks", &[1, 0, 1, 5]);
    tree.cells("vddio-supply", &[2]);
    // A supply nothing provides: likewise.
    tree.cells("vci-supply", &[9]);
    tree.cells("power-domains", &[3, 0, 3, 1]);
    tree.end();
    tree.end();
    tree.end();
    let fdt = tree.finish();
    let root = FwNode::root(fdt).unwrap();
    let child = |name: &CStr| (*root.get_child_by_name(name).unwrap()).clone();

    let gate = Arc::new(Gate(AtomicBool::new(false)));
    let hw = provider::register(
        Some(&child(c"fb-clocks")),
        ClkInitData {
            name: CString::try_from_str("fb-gate").unwrap(),
            parents: Vec::new(),
            flags: 0,
        },
        gate.clone(),
    )
    .unwrap();
    provider::add_hw_provider(&child(c"fb-clocks"), Arc::new(OneCell(vec![Some(hw)])));

    let supply = Arc::new(Switch(AtomicBool::new(false)));
    let desc = RegulatorDesc::new(CString::try_from_str("fb-vddio").unwrap());
    let node = child(c"fb-vddio");
    let _vddio = driver::register(
        desc.clone(),
        supply.clone(),
        RegulatorConfig {
            constraints: driver::of_get_regulator_init_data(&node, &desc),
            node: Some(node),
            dev_node: None,
            ena_gpiod: None,
        },
    )
    .unwrap();

    let ops: Vec<Arc<Domain>> = (0..2)
        .map(|_| Arc::new(Domain(AtomicU32::new(0))))
        .collect();
    let domains: Vec<GenericPmDomain> = ops
        .iter()
        .enumerate()
        .map(|(index, ops)| {
            GenericPmDomain::new(&format!("fb-pd{index}"), ops.clone(), true).unwrap()
        })
        .collect();
    pm_domain::add_provider_onecell(
        &child(c"fb-domains"),
        domains.iter().cloned().map(Some).collect(),
    );

    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.populate(fdt);
    crate::simplefb::THIS_MODULE.init_on(bus);
    let name = bus
        .devices()
        .into_iter()
        .find(|(_, _, bound)| *bound == Some("simple-framebuffer"))
        .map(|(name, _, _)| name)
        .expect("simple-framebuffer bound");

    assert!(gate.0.load(Ordering::Acquire));
    assert!(supply.0.load(Ordering::Acquire));
    for (domain, ops) in domains.iter().zip(&ops) {
        assert!(domain.is_on());
        assert_eq!(domain.users(), 1);
        assert_eq!(ops.0.load(Ordering::Acquire), 1);
    }

    // Unbound, it lets go of all of them.
    assert!(bus.unbind(&name));
    assert!(!gate.0.load(Ordering::Acquire));
    assert!(!supply.0.load(Ordering::Acquire));
    for domain in &domains {
        assert_eq!(domain.users(), 0);
        assert!(!domain.is_on());
    }
    pm_domain::del_provider(&child(c"fb-domains"));
    provider::del_provider(&child(c"fb-clocks"));
}
