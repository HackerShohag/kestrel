// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the PON driver and reboot modes, on a PMIC whose
//! registers are memory behind a simulated SPMI controller.

use std::boxed::Box;
use std::collections::BTreeMap;
use std::sync::Mutex;

use alloc::sync::Arc;

use kernel::device::Core;
use kernel::of;
use kernel::platform::{self, Adapter, Bus};
use kernel::prelude::*;
use kernel::reboot::{SYS_POWER_OFF, SYS_RESTART, call_reboot_notifiers};
use kernel::spmi::{self, ControllerOps};
use kernel::testing::FdtBuilder;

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

fn tree() -> kestrel_core::fdt::Fdt<'static> {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[1]);
    tree.begin("spmi@c440000");
    tree.strings("compatible", &["test,spmi"]);
    tree.cells("#address-cells", &[2]);
    tree.cells("#size-cells", &[0]);
    tree.begin("pmic@0");
    tree.strings("compatible", &["qcom,pm8998", "qcom,spmi-pmic"]);
    tree.cells("reg", &[0, 0]);
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[0]);
    tree.begin("pon@800");
    tree.strings("compatible", &["qcom,pm8998-pon"]);
    tree.cells("reg", &[0x800]);
    tree.cells("mode-bootloader", &[2]);
    tree.cells("mode-recovery", &[1]);
    tree.cells("mode-user-space", &[3]);
    tree.flag("mode-nothing");
    tree.begin("pwrkey");
    tree.strings("compatible", &["qcom,pm8941-pwrkey"]);
    tree.end();
    tree.end();
    tree.end();
    tree.end();
    tree.end();
    tree.finish()
}

#[test]
fn pon_leaves_the_reboot_reason() {
    // Bit 0 of the spare register is not the reason's.
    let memory = Arc::new(Memory(Mutex::new(BTreeMap::from([((0, 0x88f), 0x01)]))));
    *MEMORY.lock().unwrap() = Some(memory.clone());
    let spare = || memory.0.lock().unwrap()[&(0, 0x88f)];

    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.register(&CONTROLLER);
    bus.populate(tree());
    kestrel_mfd::qcom_spmi_pmic::THIS_MODULE.init();
    crate::qcom_pon::THIS_MODULE.init_on(bus);
    let devices = bus.devices();
    let bound = |name: &str| devices.iter().any(|(_, _, driver)| *driver == Some(name));
    assert!(bound("qcom-pon"));
    // The power key's device was made, for its driver to find.
    assert!(
        devices
            .iter()
            .any(|(dev, _, _)| dev.to_str().unwrap().contains("pwrkey"))
    );

    call_reboot_notifiers(SYS_RESTART, Some("bootloader"));
    assert_eq!(spare(), 2 << 1 | 1);
    call_reboot_notifiers(SYS_RESTART, Some("recovery"));
    assert_eq!(spare(), 1 << 1 | 1);
    // A command with characters a property name cannot have.
    call_reboot_notifiers(SYS_RESTART, Some("user space"));
    assert_eq!(spare(), 3 << 1 | 1);
    // No mode is called "normal", nor "nothing" (it has no number): the
    // register is left alone.
    call_reboot_notifiers(SYS_RESTART, None);
    call_reboot_notifiers(SYS_POWER_OFF, Some("nothing"));
    assert_eq!(spare(), 3 << 1 | 1);

    // Unbound, the PON leaves the register alone.
    let (controller, _, _) = devices
        .iter()
        .find(|(_, _, driver)| *driver == Some("test-spmi"))
        .unwrap();
    assert!(bus.unbind(controller));
    call_reboot_notifiers(SYS_RESTART, Some("bootloader"));
    assert_eq!(spare(), 3 << 1 | 1);
}
