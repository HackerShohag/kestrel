// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the Qualcomm SPMI PMIC driver on a controller whose
//! slaves are memory.

use std::boxed::Box;
use std::collections::BTreeMap;
use std::sync::Mutex;

use alloc::sync::Arc;

use kernel::device::Core;
use kernel::of;
use kernel::platform::{self, Adapter, Bus};
use kernel::prelude::*;
use kernel::spmi::{self, ControllerOps};
use kernel::testing::FdtBuilder;

use crate::qcom_spmi_pmic::{self, PM8941_SUBTYPE, PM8998_SUBTYPE, PMI8998_SUBTYPE, QcomSpmiPmic};

/// Slaves whose registers are memory.
struct Memory(Mutex<BTreeMap<(u8, u16), u8>>);

impl ControllerOps for Memory {
    fn read_cmd(&self, _opcode: u8, sid: u8, addr: u16, buf: &mut [u8]) -> Result {
        let memory = self.0.lock().unwrap();
        for (at, byte) in buf.iter_mut().enumerate() {
            *byte = *memory.get(&(sid, addr + at as u16)).unwrap_or(&0);
        }
        Ok(())
    }

    fn write_cmd(&self, _opcode: u8, sid: u8, addr: u16, buf: &[u8]) -> Result {
        let mut memory = self.0.lock().unwrap();
        for (at, byte) in buf.iter().enumerate() {
            memory.insert((sid, addr + at as u16), *byte);
        }
        Ok(())
    }
}

static MEMORY: Mutex<Option<Arc<Memory>>> = Mutex::new(None);

struct Controller;

kernel::of_device_table!(
    CONTROLLER_TABLE,
    (),
    [(of::DeviceId::new(c"test,spmi"), ())]
);

impl platform::Driver for Controller {
    type IdInfo = ();
    type Data<'bound> = spmi::Registration;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&CONTROLLER_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<spmi::Registration, Error> + 'bound {
        let memory = MEMORY.lock().unwrap().clone().ok_or(ENODEV)?;
        spmi::Registration::add(pdev, memory)
    }
}

static CONTROLLER: Adapter<Controller> = Adapter::new("test-spmi");

static SEEN: Mutex<Option<QcomSpmiPmic>> = Mutex::new(None);

/// A function of the PMIC's second slave: it finds the PMIC's revision
/// and writes through its slave's map.
struct Function;

kernel::of_device_table!(
    FUNCTION_TABLE,
    (),
    [(of::DeviceId::new(c"test,function"), ())]
);

impl platform::Driver for Function {
    type IdInfo = ();
    type Data<'bound> = ();
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&FUNCTION_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<(), Error> + 'bound {
        let dev = pdev.as_ref();
        *SEEN.lock().unwrap() = Some(qcom_spmi_pmic::qcom_pmic_get(dev)?);
        let parent = dev.parent().ok_or(ENODEV)?;
        let map = kernel::regmap::dev_get_regmap(&*parent).ok_or(ENODEV)?;
        map.write(0x4040, 0x80)?;
        Ok(())
    }
}

static FUNCTION: Adapter<Function> = Adapter::new("test-function");

fn tree() -> kestrel_core::fdt::Fdt<'static> {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[1]);
    tree.begin("spmi@c440000");
    tree.strings("compatible", &["test,spmi"]);
    tree.cells("#address-cells", &[2]);
    tree.cells("#size-cells", &[0]);
    // The second slave comes first: it waits for the first.
    for (name, usid, compatible) in [
        ("pmic@1", 1, "qcom,pm8998"),
        ("pmic@0", 0, "qcom,pm8998"),
        ("pmic@2", 2, "qcom,pmi8998"),
        ("pmic@4", 4, "qcom,pm8941"),
    ] {
        tree.begin(name);
        tree.strings("compatible", &[compatible, "qcom,spmi-pmic"]);
        tree.cells("reg", &[usid, 0]);
        tree.cells("#address-cells", &[1]);
        tree.cells("#size-cells", &[0]);
        if usid == 1 {
            tree.begin("function@4000");
            tree.strings("compatible", &["test,function"]);
            tree.cells("reg", &[0x4000]);
            tree.end();
        }
        tree.end();
    }
    tree.end();
    tree.end();
    tree.finish()
}

#[test]
fn pmics_read_their_revision_and_share_it_with_their_functions() {
    let mut registers = BTreeMap::new();
    for (sid, subtype, rev2, minor, major, fab) in [
        (0u8, PM8998_SUBTYPE, 0, 0, 2, 0),
        (2, PMI8998_SUBTYPE, 0, 1, 2, 0x30),
        (4, PM8941_SUBTYPE, 0, 0, 1, 0),
    ] {
        for (addr, value) in [
            (0x101, rev2),
            (0x102, minor),
            (0x103, major),
            (0x104, 0x51),
            (0x105, subtype),
            (0x1f2, fab),
        ] {
            registers.insert((sid, addr), value as u8);
        }
    }
    let memory = Arc::new(Memory(Mutex::new(registers)));
    *MEMORY.lock().unwrap() = Some(memory.clone());

    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.register(&FUNCTION);
    bus.register(&CONTROLLER);
    bus.populate(tree());
    qcom_spmi_pmic::THIS_MODULE.init();

    let pmics = qcom_spmi_pmic::pmics();
    let revision = |path: &str| {
        pmics
            .iter()
            .find(|(node, _)| node == path)
            .map(|(_, pmic)| *pmic)
            .unwrap()
    };
    assert_eq!(pmics.len(), 4, "every slave bound");
    let pm8998 = QcomSpmiPmic {
        r#type: 0x51,
        subtype: PM8998_SUBTYPE,
        major: 2,
        minor: 0,
        rev2: 0,
        fab_id: 0,
        name: "qcom,pm8998",
    };
    assert_eq!(revision("/spmi@c440000/pmic@0"), pm8998);
    // The second slave copied the first's.
    assert_eq!(revision("/spmi@c440000/pmic@1"), pm8998);
    // The PMI8998 has a foundry ID; an early PM8941 counts its major
    // revision from 0.
    let pmi8998 = revision("/spmi@c440000/pmic@2");
    assert_eq!((pmi8998.subtype, pmi8998.fab_id), (PMI8998_SUBTYPE, 0x30));
    assert_eq!(revision("/spmi@c440000/pmic@4").major, 2);

    // The function found its PMIC's revision and its slave's map.
    assert_eq!(*SEEN.lock().unwrap(), Some(pm8998));
    assert_eq!(memory.0.lock().unwrap().get(&(1, 0x4040)), Some(&0x80));

    // Unbinding the controller unlists them.
    let (controller, _, _) = bus
        .devices()
        .into_iter()
        .find(|(_, _, driver)| *driver == Some("test-spmi"))
        .unwrap();
    assert!(bus.unbind(&controller));
    assert!(qcom_spmi_pmic::pmics().is_empty());
}
