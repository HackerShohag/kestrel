// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the platform bus.

use core::sync::atomic::{AtomicU32, Ordering};

use super::{Adapter, Bus, Device, Driver};
use crate::device::Core;
use crate::error::Error;
use crate::init::PinInit;
use crate::of;
use crate::testing::FdtBuilder;

static CHILDREN_MADE: AtomicU32 = AtomicU32::new(0);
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
        CHILDREN_MADE.fetch_add(dev.populate_children()? as u32, Ordering::AcqRel);
        Ok(())
    }
}

impl Driver for ChildDriver {
    type IdInfo = ();
    type Data<'bound> = ChildData;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&CHILD_TABLE);

    fn probe<'bound>(
        _dev: &'bound Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<ChildData, Error> + 'bound {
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

    assert!(bus.unbind(c"40000.rsc"));
    assert_eq!(CHILDREN_DROPPED.load(Ordering::Acquire), 2);
    assert_eq!(
        bus.devices().len(),
        1,
        "the children went with their parent's driver"
    );
    bus.reprobe();
    assert_eq!(CHILDREN_MADE.load(Ordering::Acquire), 4);
    assert_eq!(bus.devices().len(), 3);
}
