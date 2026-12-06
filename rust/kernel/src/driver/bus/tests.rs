// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the bus core: devices on one bus made by a driver on
//! another go when that driver is unbound.

use core::sync::atomic::{AtomicU32, Ordering};

use rust_alloc::sync::Arc;

use super::{AnyDriver, Bus, BusType};
use crate::device::property::FwNode;
use crate::device::{Core, DeviceInner};
use crate::driver::{Binding, report};
use crate::error::{Error, Result};
use crate::init::PinInit;
use crate::of;
use crate::platform::{self, Adapter};
use crate::str::CString;
use crate::testing::FdtBuilder;

/// A bus whose devices are only names.
struct Side;

impl BusType for Side {
    const NAME: &'static str = "side";
    type Base = Arc<DeviceInner>;
    fn device(base: &Arc<DeviceInner>) -> &Arc<DeviceInner> {
        base
    }
}

static SIDE: Bus<Side> = Bus::new();

static SIDE_BOUND: AtomicU32 = AtomicU32::new(0);
static SIDE_UNBOUND: AtomicU32 = AtomicU32::new(0);

/// Binds every side device called "side-child".
struct SideDriver;

impl AnyDriver<Side> for SideDriver {
    fn name(&self) -> &'static str {
        "side-child"
    }
    fn match_node(&self, _node: &FwNode) -> Option<usize> {
        None
    }
    fn bind(&self, _base: Arc<DeviceInner>, _id: Option<usize>) -> Result<Binding> {
        Binding::start(|unbound, outcome| async move {
            report(&outcome, Ok(()));
            SIDE_BOUND.fetch_add(1, Ordering::AcqRel);
            unbound.await;
            SIDE_UNBOUND.fetch_add(1, Ordering::AcqRel);
        })
    }
}

static SIDE_DRIVER: SideDriver = SideDriver;

/// A platform driver that makes a device on the side bus.
struct Maker;

crate::of_device_table!(
    MAKER_TABLE,
    (),
    [(of::DeviceId::new(c"test,side-maker"), ())]
);

impl platform::Driver for Maker {
    type IdInfo = ();
    type Data<'bound> = ();
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&MAKER_TABLE);

    fn probe<'bound>(
        dev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<(), Error> + 'bound {
        let parent = dev.as_ref().inner_arc().clone();
        let name = CString::try_from_str("side-child")?;
        SIDE.add(|adder| adder.push(DeviceInner::new(name, None), None, Some(parent)));
        SIDE.probe_all();
        Ok(())
    }
}

static MAKER: Adapter<Maker> = Adapter::new("side-maker");

#[test]
fn children_on_another_bus_go_with_their_parent() {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.begin("maker");
    tree.strings("compatible", &["test,side-maker"]);
    tree.end();
    tree.end();
    let bus: &'static platform::Bus = Box::leak(Box::new(platform::Bus::new()));
    SIDE.register(&SIDE_DRIVER);
    bus.register(&MAKER);
    assert_eq!(bus.populate(tree.finish()), 1);
    assert_eq!(SIDE_BOUND.load(Ordering::Acquire), 1);
    assert_eq!(SIDE.devices().len(), 1);
    assert_eq!(SIDE.devices()[0].2, Some("side-child"));

    assert!(bus.unbind(c"maker"));
    assert_eq!(SIDE_UNBOUND.load(Ordering::Acquire), 1);
    assert!(SIDE.devices().is_empty(), "the child went with its parent");

    // Binding the maker again makes a new child.
    bus.reprobe();
    assert_eq!(SIDE_BOUND.load(Ordering::Acquire), 2);
    assert_eq!(SIDE.devices().len(), 1);
}
