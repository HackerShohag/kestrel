// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the platform bus.

use core::sync::atomic::{AtomicU32, Ordering};

use rust_alloc::string::String;

use super::{Adapter, Bus, Device, Driver};
use crate::device::Core;
use crate::device::property::FwNode;
use crate::error::Error;
use crate::init::PinInit;
use crate::of;
use crate::testing::FdtBuilder;

static CHILDREN_MADE: AtomicU32 = AtomicU32::new(0);
/// What the children found their parent's driver shares, summed.
static CHILDREN_SHARED: AtomicU32 = AtomicU32::new(0);
/// The parent, as a child saw it.
static PARENT_SEEN: crate::sync::SpinLock<Option<crate::sync::aref::ARef<crate::device::Device>>> =
    crate::sync::SpinLock::__new(None);
static CHILDREN_DROPPED: AtomicU32 = AtomicU32::new(0);

struct ParentDriver;
struct ChildDriver;

struct ChildData;

impl Drop for ChildData {
    fn drop(&mut self) {
        CHILDREN_DROPPED.fetch_add(1, Ordering::AcqRel);
    }
}

crate::of_device_table!(
    PARENT_TABLE,
    (),
    [(of::DeviceId::new(c"test,populating-parent"), ())]
);
crate::of_device_table!(
    CHILD_TABLE,
    (),
    [(of::DeviceId::new(c"test,populated-child"), ())]
);

impl Driver for ParentDriver {
    type IdInfo = ();
    type Data<'bound> = ();
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&PARENT_TABLE);

    fn probe<'bound>(
        dev: &'bound Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<(), Error> + 'bound {
        dev.as_ref().share(rust_alloc::sync::Arc::new(7u32));
        CHILDREN_MADE.fetch_add(dev.populate_children()? as u32, Ordering::AcqRel);
        Ok(())
    }
}

impl Driver for ChildDriver {
    type IdInfo = ();
    type Data<'bound> = ChildData;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&CHILD_TABLE);

    fn probe<'bound>(
        dev: &'bound Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<ChildData, Error> + 'bound {
        let parent = dev.as_ref().parent().ok_or(crate::error::ENODEV)?;
        assert!(parent.shared::<u64>().is_none(), "only what was shared");
        let shared = parent.shared::<u32>().ok_or(crate::error::ENODEV)?;
        CHILDREN_SHARED.fetch_add(*shared, Ordering::AcqRel);
        *PARENT_SEEN.lock() = Some(parent);
        Ok(ChildData)
    }
}

static PARENT: Adapter<ParentDriver> = Adapter::new("populating-parent");
static CHILD: Adapter<ChildDriver> = Adapter::new("populated-child");

#[test]
fn a_driver_populates_its_children_and_they_go_with_it() {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[1]);
    tree.begin("rsc@40000");
    tree.strings("compatible", &["test,populating-parent"]);
    tree.cells("reg", &[0x40000, 0x1000]);
    tree.begin("clock-controller");
    tree.strings("compatible", &["test,populated-child"]);
    tree.end();
    tree.begin("power-controller");
    tree.strings("compatible", &["test,populated-child"]);
    tree.end();
    tree.begin("no-compatible");
    tree.end();
    tree.end();
    tree.end();
    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.register(&CHILD);
    assert_eq!(
        bus.populate(tree.finish()),
        1,
        "children are not top-level devices"
    );
    bus.register(&PARENT);
    assert_eq!(CHILDREN_MADE.load(Ordering::Acquire), 2);
    let devices = bus.devices();
    assert_eq!(devices.len(), 3);
    assert!(devices.iter().all(|(_, _, driver)| driver.is_some()));
    assert!(
        devices
            .iter()
            .any(|(name, _, _)| name.to_str() == Ok("clock-controller"))
    );

    assert_eq!(CHILDREN_SHARED.load(Ordering::Acquire), 14);

    assert!(bus.unbind(c"40000.rsc"));
    assert_eq!(CHILDREN_DROPPED.load(Ordering::Acquire), 2);
    let parent = PARENT_SEEN.lock().take().unwrap();
    assert!(parent.shared::<u32>().is_none(), "shared only while bound");
    assert_eq!(
        bus.devices().len(),
        1,
        "the children went with their parent's driver"
    );
    bus.reprobe();
    assert_eq!(CHILDREN_MADE.load(Ordering::Acquire), 4);
    assert_eq!(bus.devices().len(), 3);
}

struct DomainUser;

crate::of_device_table!(
    DOMAIN_TABLE,
    (),
    [(of::DeviceId::new(c"test,in-a-domain"), ())]
);

impl Driver for DomainUser {
    type IdInfo = ();
    type Data<'bound> = ();
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&DOMAIN_TABLE);

    fn probe<'bound>(
        _dev: &'bound Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<(), Error> + 'bound {
        Ok(())
    }
}

static DOMAIN_USER: Adapter<DomainUser> = Adapter::new("in-a-domain");

#[test]
fn a_device_waits_for_its_power_domain_and_keeps_it_on() {
    use crate::pm_domain::{self, AlwaysOn, GenericPmDomain};

    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[1]);
    tree.begin("power-controller");
    tree.cells("#power-domain-cells", &[1]);
    tree.cells("phandle", &[9]);
    tree.end();
    tree.begin("ufs@1d84000");
    tree.strings("compatible", &["test,in-a-domain"]);
    tree.cells("reg", &[0x1d8_4000, 0x1000]);
    tree.cells("power-domains", &[9, 1]);
    tree.end();
    tree.end();
    let fdt = tree.finish();
    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.register(&DOMAIN_USER);
    bus.populate(fdt);
    assert_eq!(
        bus.devices()[0].2,
        None,
        "the domain's provider has not come"
    );

    let root = crate::device::property::FwNode::root(fdt).unwrap();
    let controller = (*root.get_child_by_name(c"power-controller").unwrap()).clone();
    let domain = GenericPmDomain::new("cx", rust_alloc::sync::Arc::new(AlwaysOn), true).unwrap();
    pm_domain::add_provider_onecell(&controller, rust_alloc::vec![None, Some(domain.clone())]);
    bus.reprobe();
    assert_eq!(bus.devices()[0].2, Some("in-a-domain"));
    assert!(domain.is_on() && domain.users() == 1);
    assert!(bus.unbind(c"1d84000.ufs"));
    assert!(!domain.is_on());
}

#[test]
fn interrupts_go_to_the_nearest_controller_above() {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.cells("interrupt-parent", &[1]);
    tree.begin("intc");
    tree.flag("interrupt-controller");
    tree.cells("#interrupt-cells", &[3]);
    tree.cells("phandle", &[1]);
    tree.end();
    tree.begin("arbiter");
    tree.flag("interrupt-controller");
    tree.cells("#interrupt-cells", &[4]);
    tree.cells("interrupts", &[0, 481, 4]);
    tree.begin("pmic");
    tree.begin("pon");
    tree.cells("interrupts", &[0, 8, 0, 3]);
    tree.end();
    tree.end();
    tree.end();
    tree.begin("loop");
    tree.cells("interrupt-parent", &[2]);
    tree.cells("phandle", &[2]);
    tree.end();
    tree.end();
    let root = FwNode::root(tree.finish()).unwrap();
    let path = |node: Option<&FwNode>| node.map(|node| String::from(node.path()));
    let arbiter = root.get_child_by_name(c"arbiter").unwrap();
    let pon = arbiter
        .get_child_by_name(c"pmic")
        .and_then(|pmic| pmic.get_child_by_name(c"pon"))
        .unwrap();
    assert_eq!(
        path(super::interrupt_parent(&pon).as_ref()),
        path(Some(&arbiter))
    );
    // The controller's own interrupts go to the root's interrupt parent.
    assert_eq!(
        path(super::interrupt_parent(&arbiter).as_ref()),
        path(root.get_child_by_name(c"intc").as_deref())
    );
    assert!(super::interrupt_parent(&root.get_child_by_name(c"loop").unwrap()).is_none());
}

#[test]
fn the_chosen_framebuffer_is_a_device_and_opp_tables_are_not() {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.begin("chosen");
    tree.begin("fb-test-framebuffer");
    tree.strings("compatible", &["simple-framebuffer"]);
    tree.end();
    tree.begin("fb-test-other");
    tree.strings("compatible", &["test,not-a-framebuffer"]);
    tree.end();
    tree.end();
    tree.begin("fb-test-opp-table");
    tree.strings("compatible", &["operating-points-v2"]);
    tree.end();
    tree.end();
    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    assert_eq!(bus.populate(tree.finish()), 1);
    let devices = bus.devices();
    assert!(
        devices[0]
            .0
            .to_str()
            .unwrap()
            .contains("fb-test-framebuffer")
    );
}
