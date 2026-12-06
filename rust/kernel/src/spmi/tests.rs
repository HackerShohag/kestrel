// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the SPMI bus: a controller's slaves become devices, a
//! slave's driver reaches its registers through a register map, and its
//! functions find that map from their own drivers.

use core::sync::atomic::{AtomicU32, Ordering};

use rust_alloc::collections::BTreeMap;
use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use super::*;
use crate::device::Core;
use crate::error::Error;
use crate::init::PinInit;
use crate::platform;
use crate::sync::SpinLock;
use crate::testing::FdtBuilder;

/// A controller whose slaves are memory, recording every command.
struct FakeController {
    memory: SpinLock<BTreeMap<(u8, u16), u8>>,
    log: SpinLock<Vec<(u8, u8, u16, usize)>>,
}

impl ControllerOps for FakeController {
    fn read_cmd(&self, opcode: u8, sid: u8, addr: u16, buf: &mut [u8]) -> Result {
        self.log.lock().push((opcode, sid, addr, buf.len()));
        let memory = self.memory.lock();
        for (offset, byte) in buf.iter_mut().enumerate() {
            *byte = *memory.get(&(sid, addr + offset as u16)).unwrap_or(&0);
        }
        Ok(())
    }

    fn write_cmd(&self, opcode: u8, sid: u8, addr: u16, buf: &[u8]) -> Result {
        self.log.lock().push((opcode, sid, addr, buf.len()));
        let mut memory = self.memory.lock();
        for (offset, &byte) in buf.iter().enumerate() {
            memory.insert((sid, addr + offset as u16), byte);
        }
        Ok(())
    }
}

static CONTROLLER: SpinLock<Option<Arc<FakeController>>> = SpinLock::__new(None);
static TEST_BUS: Bus = Bus::new();

/// The platform driver of the controller.
struct Arbiter;

crate::of_device_table!(ARB_TABLE, (), [(of::DeviceId::new(c"test,spmi-arb"), ())]);

impl platform::Driver for Arbiter {
    type IdInfo = ();
    type Data<'bound> = Registration;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&ARB_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<Registration, Error> + 'bound {
        let ops = CONTROLLER.lock().clone().ok_or(ENODEV)?;
        Registration::add_on(&TEST_BUS, pdev, ops)
    }
}

static ARBITER: platform::Adapter<Arbiter> = platform::Adapter::new("test-spmi-arb");

static REVISIONS: AtomicU32 = AtomicU32::new(0);

/// The SPMI driver of a PMIC: a register map, then its functions.
struct Pmic;

crate::of_device_table!(PMIC_TABLE, (), [(of::DeviceId::new(c"test,spmi-pmic"), ())]);

impl Driver for Pmic {
    type IdInfo = ();
    type Data<'bound> = ();
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&PMIC_TABLE);

    fn probe<'bound>(
        sdev: &'bound Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<(), Error> + 'bound {
        let map = regmap_init_ext(sdev);
        // A revision ID block at 0x100, as Qualcomm's PMICs have.
        let mut revid = [0; 4];
        map.bulk_read(0x100, &mut revid)?;
        REVISIONS.fetch_add(u32::from(revid[3]), Ordering::AcqRel);
        map.register(sdev.as_ref());
        sdev.populate_children()?;
        Ok(())
    }
}

static PMIC: Adapter<Pmic> = Adapter::new("test-spmi-pmic");

/// A PMIC function's platform driver: it uses its parent's map.
struct Pon;

crate::of_device_table!(PON_TABLE, (), [(of::DeviceId::new(c"test,pon"), ())]);

impl platform::Driver for Pon {
    type IdInfo = ();
    type Data<'bound> = ();
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&PON_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<(), Error> + 'bound {
        let dev = pdev.as_ref();
        assert!(pdev.resource_by_index(0).is_none(), "nothing to translate");
        let parent = dev.parent().ok_or(ENODEV)?;
        let map = crate::regmap::dev_get_regmap(&*parent).ok_or(ENODEV)?;
        let base = dev
            .fwnode()
            .ok_or(ENODEV)?
            .property_read::<u32>(c"reg")
            .required_by(dev)?;
        map.write(base + 0x40, 0x5a)?;
        Ok(())
    }
}

static PON: platform::Adapter<Pon> = platform::Adapter::new("test-pon");

fn tree() -> kestrel_core::fdt::Fdt<'static> {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[1]);
    tree.begin("spmi@c440000");
    tree.strings("compatible", &["test,spmi-arb"]);
    tree.cells("reg", &[0x0c44_0000, 0x1100]);
    tree.cells("#address-cells", &[2]);
    tree.cells("#size-cells", &[0]);
    for (name, reg, status) in [
        ("pmic@0", [0, 0], "okay"),
        ("pmic@2", [2, 0], "okay"),
        ("pmic@1", [1, 1], "okay"),
        ("pmic@3", [3, 0], "disabled"),
        ("pmic@10", [16, 0], "okay"),
    ] {
        tree.begin(name);
        tree.strings("compatible", &["test,spmi-pmic"]);
        tree.cells("reg", &reg);
        tree.strings("status", &[status]);
        tree.cells("#address-cells", &[1]);
        tree.cells("#size-cells", &[0]);
        tree.begin("pon@800");
        tree.strings("compatible", &["test,pon"]);
        tree.cells("reg", &[0x800]);
        tree.end();
        tree.end();
    }
    tree.end();
    tree.end();
    tree.finish()
}

#[test]
fn slaves_become_devices_and_their_functions_share_the_map() {
    let controller = Arc::new(FakeController {
        memory: SpinLock::__new(BTreeMap::new()),
        log: SpinLock::__new(Vec::new()),
    });
    controller.memory.lock().insert((0, 0x103), 1);
    controller.memory.lock().insert((2, 0x103), 2);
    *CONTROLLER.lock() = Some(controller.clone());

    let bus: &'static platform::Bus = Box::leak(Box::new(platform::Bus::new()));
    TEST_BUS.register(&PMIC);
    bus.register(&PON);
    bus.register(&ARBITER);
    bus.populate(tree());

    // Slaves 0 and 2; not the one with a group address, the disabled one
    // or the one past slave 15.
    let names: Vec<_> = TEST_BUS
        .devices()
        .into_iter()
        .map(|(name, _, driver)| (name, driver))
        .collect();
    assert_eq!(names.len(), 2);
    assert!(names[0].0.to_str().unwrap().ends_with("-00"));
    assert!(names[1].0.to_str().unwrap().ends_with("-02"));
    assert!(
        names
            .iter()
            .all(|(_, driver)| *driver == Some("test-spmi-pmic"))
    );
    assert_eq!(REVISIONS.load(Ordering::Acquire), 3);

    // Each PMIC's function found its PMIC's map and wrote through it.
    let pons = bus
        .devices()
        .into_iter()
        .filter(|(_, _, driver)| *driver == Some("test-pon"))
        .count();
    assert_eq!(pons, 2);
    assert_eq!(controller.memory.lock().get(&(0, 0x840)), Some(&0x5a));
    assert_eq!(controller.memory.lock().get(&(2, 0x840)), Some(&0x5a));
    let writes: Vec<_> = controller
        .log
        .lock()
        .iter()
        .filter(|(opcode, ..)| *opcode == SPMI_CMD_EXT_WRITEL)
        .cloned()
        .collect();
    assert_eq!(
        writes,
        [
            (SPMI_CMD_EXT_WRITEL, 0, 0x840, 1),
            (SPMI_CMD_EXT_WRITEL, 2, 0x840, 1)
        ]
    );

    // Below 0x100 the short command reads 16 bytes at a time, running on
    // past 0xff as Linux's does; the rest is read with the long one.
    // Access sizes are checked.
    let first = TEST_BUS.devices()[0].0.clone();
    let sdev: Device = SpmiFamily::make::<Normal>(TEST_BUS.base(&first).unwrap());
    controller.log.lock().clear();
    let mut buf = [0; 20];
    regmap_init_ext(&sdev).bulk_read(0xf8, &mut buf).unwrap();
    assert_eq!(buf[11], 1, "0x103 read back");
    assert_eq!(
        *controller.log.lock(),
        [
            (SPMI_CMD_EXT_READ, 0, 0xf8, 16),
            (SPMI_CMD_EXT_READL, 0, 0x108, 4),
        ]
    );
    assert_eq!(sdev.register_read(0x20), Err(EINVAL));
    assert_eq!(sdev.ext_register_read(0, &mut [0; 17]), Err(EINVAL));
    assert_eq!(sdev.ext_register_writel(0, &[0; 9]), Err(EINVAL));
    assert_eq!(sdev.command_reset(), Err(EINVAL), "no command operation");

    // The slaves and their functions go with the controller.
    assert!(bus.unbind(c"c440000.spmi"));
    assert!(TEST_BUS.devices().is_empty());
    assert_eq!(bus.devices().len(), 1, "only the controller is left");
}
