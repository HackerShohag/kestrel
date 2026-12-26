// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of sync_state: a supplier is told once all the devices
//! whose nodes refer to it are bound, and not for nodes that are off,
//! inside it, or never devices.

use core::sync::atomic::{AtomicU32, Ordering};

use rust_alloc::sync::Arc;

use crate::device::Core;
use crate::device::property::FwNode;
use crate::error::{EBUSY, Error};
use crate::init::PinInit;
use crate::of;
use crate::platform::{Adapter, Bus, Device, Driver};
use crate::testing::FdtBuilder;

/// The count `hook` has reached once it is `expected`, or after a few
/// seconds: another test's bind can claim a hook that is due and call it a
/// moment after our own bind returns.
fn settled(count: &AtomicU32, expected: u32) -> u32 {
    let start = std::time::Instant::now();
    while count.load(Ordering::Acquire) < expected
        && start.elapsed() < std::time::Duration::from_secs(5)
    {
        std::thread::yield_now();
    }
    count.load(Ordering::Acquire)
}

macro_rules! test_driver {
    ($driver:ident, $table:ident, $adapter:ident, $compatible:literal, $name:literal) => {
        struct $driver;
        crate::of_device_table!($table, (), [(of::DeviceId::new($compatible), ())]);
        impl Driver for $driver {
            type IdInfo = ();
            type Data<'bound> = ();
            const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&$table);
            fn probe<'bound>(
                _dev: &'bound Device<Core<'_>>,
                _info: Option<&'bound ()>,
            ) -> impl PinInit<(), Error> + 'bound {
                Ok(())
            }
        }
        static $adapter: Adapter<$driver> = Adapter::new($name);
    };
}

test_driver!(
    SupplierDriver,
    SUPPLIER_TABLE,
    SUPPLIER,
    c"test,ss-supplier",
    "ss-supplier"
);
test_driver!(
    ConsumerDriver,
    CONSUMER_TABLE,
    CONSUMER,
    c"test,ss-consumer",
    "ss-consumer"
);
test_driver!(LateDriver, LATE_TABLE, LATE, c"test,ss-late", "ss-late");
test_driver!(
    HolderDriver,
    HOLDER_TABLE,
    HOLDER,
    c"test,ss-holder",
    "ss-holder"
);

#[test]
fn a_supplier_is_synced_once_its_consumers_are_bound() {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.begin("ss-supplier");
    tree.strings("compatible", &["test,ss-supplier"]);
    tree.cells("#clock-cells", &[1]);
    tree.cells("phandle", &[1]);
    tree.begin("ss-opp");
    tree.cells("phandle", &[2]);
    tree.end();
    // Inside the supplier: not a consumer.
    tree.begin("ss-inner");
    tree.cells("clocks", &[1, 3]);
    tree.end();
    tree.end();
    tree.begin("ss-a");
    tree.strings("compatible", &["test,ss-consumer"]);
    tree.cells("clocks", &[1, 5]);
    tree.end();
    // A supply to a node inside the supplier.
    tree.begin("ss-b");
    tree.strings("compatible", &["test,ss-late"]);
    tree.cells("vdd-supply", &[2]);
    tree.end();
    tree.begin("ss-off");
    tree.strings("compatible", &["test,ss-late"]);
    tree.strings("status", &["disabled"]);
    tree.cells("clocks", &[1, 0]);
    tree.end();
    // Never a device, nor anything above it.
    tree.begin("ss-nothing");
    tree.begin("ss-deep");
    tree.cells("required-opps", &[2]);
    tree.end();
    tree.end();
    // A device whose child node (not a device itself) uses the supplier.
    tree.begin("ss-holder");
    tree.strings("compatible", &["test,ss-holder"]);
    tree.begin("ss-port");
    tree.cells("clocks", &[0, 1, 2]);
    tree.end();
    tree.end();
    tree.end();
    let fdt = tree.finish();
    let supplier = FwNode::root(fdt)
        .unwrap()
        .get_child_by_name(c"ss-supplier")
        .map(|node| (*node).clone())
        .unwrap();

    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.register(&SUPPLIER);
    bus.register(&CONSUMER);
    bus.populate(fdt);
    let synced = Arc::new(AtomicU32::new(0));
    let count = synced.clone();
    super::set(
        &supplier,
        Arc::new(move || {
            count.fetch_add(1, Ordering::AcqRel);
        }),
    )
    .unwrap();
    assert_eq!(super::set(&supplier, Arc::new(|| {})), Err(EBUSY));
    super::resume();

    // ss-b and ss-holder have no driver yet.
    assert_eq!(synced.load(Ordering::Acquire), 0);
    assert!(!super::is_synced(&supplier));
    let pending = super::pending();
    let ours = pending
        .iter()
        .find(|(node, _)| *node == supplier)
        .expect("pending");
    assert!(ours.1.to_str().unwrap().starts_with("ss-b"), "{:?}", ours.1);

    bus.register(&LATE);
    assert_eq!(synced.load(Ordering::Acquire), 0, "ss-holder is unbound");
    let pending = super::pending();
    let ours = pending.iter().find(|(node, _)| *node == supplier).unwrap();
    assert!(ours.1.to_str().unwrap().starts_with("ss-holder"));

    bus.register(&HOLDER);
    assert_eq!(settled(&synced, 1), 1);
    assert!(super::is_synced(&supplier));
    assert!(!super::pending().iter().any(|(node, _)| *node == supplier));
    // Once only.
    bus.reprobe();
    assert!(bus.unbind(c"ss-a"));
    bus.reprobe();
    assert_eq!(synced.load(Ordering::Acquire), 1);
    super::clear(&supplier);
    assert!(!super::is_synced(&supplier));
}

#[test]
fn references_follow_the_cells_of_what_they_refer_to() {
    assert!(super::within("/soc/gcc", "/soc/gcc"));
    assert!(super::within("/soc/gcc/opp", "/soc/gcc"));
    assert!(!super::within("/soc/gcc2", "/soc/gcc"));
    assert!(super::within("/soc", "/"));
    assert_eq!(super::cells_property("reset-gpios"), Some("#gpio-cells"));
    assert_eq!(super::cells_property("nr-gpios"), None);
    assert!(super::is_phandle_list("pinctrl-0"));
    assert!(!super::is_phandle_list("pinctrl-names"));
    assert!(super::is_phandle_list("vdda-pll-supply"));
}

#[test]
fn suppliers_of_several_trees_have_their_own_consumers() {
    // The same nodes in each tree, and another consumer.
    let tree = |consumer: &str| {
        let mut tree = FdtBuilder::new();
        tree.begin("");
        tree.begin("ss-source");
        tree.cells("#clock-cells", &[0]);
        tree.cells("phandle", &[1]);
        tree.end();
        tree.begin(consumer);
        tree.cells("clocks", &[1]);
        tree.end();
        tree.end();
        let root = FwNode::root(tree.finish()).unwrap();
        let source = root.get_child_by_name(c"ss-source").unwrap();
        (*source).clone()
    };
    let (one, two) = (tree("ss-one"), tree("ss-two"));
    assert!(one != two);
    let found = super::consumers_of(&[one, two]);
    let paths: Vec<Vec<&str>> = found
        .iter()
        .map(|nodes| nodes.iter().map(|node| node.path()).collect())
        .collect();
    assert_eq!(paths, [["/ss-one"], ["/ss-two"]]);
}

#[test]
fn a_supplier_does_not_wait_for_its_own_device() {
    // ss-wrap is a device without a driver; ss-cluster, inside it, is the
    // supplier, and its only consumer is ss-cpu, inside the same device
    // (as PSCI's CPU domains are in the psci node).
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.begin("ss-wrap");
    tree.strings("compatible", &["test,ss-nobody"]);
    tree.begin("ss-cluster");
    tree.cells("#power-domain-cells", &[0]);
    tree.cells("phandle", &[1]);
    tree.end();
    tree.begin("ss-cpu");
    tree.cells("power-domains", &[1]);
    tree.end();
    tree.end();
    tree.end();
    let fdt = tree.finish();
    let cluster = FwNode::root(fdt)
        .unwrap()
        .get_child_by_name(c"ss-wrap")
        .and_then(|wrap| wrap.get_child_by_name(c"ss-cluster"))
        .map(|node| (*node).clone())
        .unwrap();
    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.populate(fdt);
    super::resume();
    let synced = Arc::new(AtomicU32::new(0));
    let count = synced.clone();
    super::set(
        &cluster,
        Arc::new(move || {
            count.fetch_add(1, Ordering::AcqRel);
        }),
    )
    .unwrap();
    assert_eq!(settled(&synced, 1), 1);
    super::clear(&cluster);
}

test_driver!(TwinDriver, TWIN_TABLE, TWIN, c"test,ss-twin", "ss-twin");

#[test]
fn a_consumer_bound_on_one_bus_is_bound_whatever_other_buses_hold() {
    // A self-test makes a bus of its own from the kernel's tree before
    // the kernel's bus binds its devices: ss-twin's node is a device on
    // both, bound only on the second.
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.begin("ss-source");
    tree.cells("#clock-cells", &[0]);
    tree.cells("phandle", &[1]);
    tree.end();
    tree.begin("ss-twin");
    tree.strings("compatible", &["test,ss-twin"]);
    tree.cells("clocks", &[1]);
    tree.end();
    tree.end();
    let fdt = tree.finish();
    let source = FwNode::root(fdt)
        .unwrap()
        .get_child_by_name(c"ss-source")
        .map(|node| (*node).clone())
        .unwrap();
    let copy: &'static Bus = Box::leak(Box::new(Bus::new()));
    copy.populate(fdt);
    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.populate(fdt);
    super::resume();
    let synced = Arc::new(AtomicU32::new(0));
    let count = synced.clone();
    super::set(
        &source,
        Arc::new(move || {
            count.fetch_add(1, Ordering::AcqRel);
        }),
    )
    .unwrap();
    assert_eq!(synced.load(Ordering::Acquire), 0);
    bus.register(&TWIN);
    assert_eq!(settled(&synced, 1), 1);
    super::clear(&source);
}
