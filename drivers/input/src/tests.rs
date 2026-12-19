// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the PMIC power key, on a PMIC whose registers are memory
//! behind a simulated SPMI controller. The key's interrupt comes from a
//! GIC here, so that the test can raise it.

use std::boxed::Box;
use std::collections::BTreeMap;
use std::sync::Mutex;

use alloc::sync::Arc;
use alloc::vec::Vec;

use core::time::Duration;

use kernel::device::Core;
use kernel::input::{self, EV_KEY, EV_SYN, InputDevice, InputValue, KEY_VOLUMEUP, SYN_REPORT};
use kernel::irq;
use kernel::of;
use kernel::platform::{self, Adapter, Bus};
use kernel::prelude::*;
use kernel::reboot::{SYS_POWER_OFF, SYS_RESTART, call_reboot_notifiers};
use kernel::spmi::{self, ControllerOps};
use kernel::sync::SpinLock;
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

/// The power key's interrupt, as the GIC numbers it.
const IRQ: u32 = 60 + 32;

fn tree() -> kestrel_core::fdt::Fdt<'static> {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[1]);
    tree.begin("intc@17a00000");
    tree.strings("compatible", &["arm,gic-v3"]);
    tree.cells("#interrupt-cells", &[3]);
    tree.flag("interrupt-controller");
    tree.cells("phandle", &[1]);
    tree.end();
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
    tree.begin("pwrkey");
    tree.strings("compatible", &["qcom,pm8941-pwrkey"]);
    tree.cells("interrupt-parent", &[1]);
    tree.cells("interrupts", &[0, 60, 1]);
    tree.cells("debounce", &[15625]);
    tree.flag("bias-pull-up");
    tree.cells("linux,code", &[u32::from(KEY_VOLUMEUP)]);
    tree.end();
    tree.begin("resin");
    tree.strings("compatible", &["qcom,pm8941-resin"]);
    tree.strings("status", &["disabled"]);
    tree.end();
    tree.end();
    tree.end();
    tree.end();
    tree.end();
    tree.finish()
}

/// A handler that records the frames of the devices called `pm8941_pwrkey`.
struct Recorder(SpinLock<Vec<Vec<InputValue>>>);

impl input::Handler for Recorder {
    fn connect(&self, _device: &Arc<InputDevice>) {}
    fn disconnect(&self, _device: &Arc<InputDevice>) {}
    fn events(&self, device: &InputDevice, frame: &[InputValue], _time: Duration) {
        if device.name() == c"pm8941_pwrkey" {
            self.0.lock().push(frame.to_vec());
        }
    }
}

static RECORDER: Recorder = Recorder(SpinLock::__new(Vec::new()));

fn key(value: i32) -> Vec<InputValue> {
    alloc::vec![
        InputValue {
            r#type: EV_KEY,
            code: KEY_VOLUMEUP,
            value,
        },
        InputValue {
            r#type: EV_SYN,
            code: SYN_REPORT,
            value: 0,
        },
    ]
}

#[test]
fn pwrkey_reports_the_key_and_sets_ps_hold() {
    let _serial = crate::SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let memory = Arc::new(Memory(Mutex::new(BTreeMap::from([
        // PON revision 1, a second-generation primary PON.
        ((0, 0x801), 1),
        ((0, 0x805), 4),
        // A debounce the driver changes, a pull-down it changes, PS_HOLD
        // set to shut down.
        ((0, 0x871), 0x02),
        ((0, 0x870), 0x01),
        ((0, 0x85a), 0x04),
        ((0, 0x85b), 0x80),
    ]))));
    *MEMORY.lock().unwrap() = Some(memory.clone());
    let register = |addr: u16| *memory.0.lock().unwrap().get(&(0, addr)).unwrap_or(&0);
    let set_status = |down: bool| {
        memory
            .0
            .lock()
            .unwrap()
            .insert((0, 0x810), if down { 0x01 } else { 0x00 });
    };
    input::register_handler(&RECORDER);
    let frames = || core::mem::take(&mut *RECORDER.0.lock());

    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.register(&CONTROLLER);
    bus.populate(tree());
    kestrel_mfd::qcom_spmi_pmic::THIS_MODULE.init();
    kestrel_power_reset::qcom_pon::THIS_MODULE.init_on(bus);
    crate::pm8941_pwrkey::THIS_MODULE.init_on(bus);
    let devices = bus.devices();
    let bound = |name: &str| {
        devices
            .iter()
            .filter(|(_, _, driver)| *driver == Some(name))
            .count()
    };
    assert_eq!(bound("pm8941-pwrkey"), 1, "the disabled resin is not bound");

    // 15625 us is 2^8 of the second generation's 1/16384 s steps, and the
    // pull-up is on; the bits around them are kept.
    assert_eq!(register(0x871), 0x08);
    assert_eq!(register(0x870), 0x03);
    let device = input::devices()
        .into_iter()
        .find(|device| device.name() == c"pm8941_pwrkey")
        .unwrap();
    assert_eq!(device.phys(), Some(c"pm8941_pwrkey/input0"));
    assert!(device.capabilities(EV_KEY).unwrap().test(KEY_VOLUMEUP));

    // A press and a release.
    set_status(true);
    assert!(irq::fake::raise(IRQ));
    assert_eq!(frames(), [key(1)]);
    set_status(false);
    assert!(irq::fake::raise(IRQ));
    assert_eq!(frames(), [key(0)]);
    // A press that soon after a release is a bounce.
    set_status(true);
    assert!(irq::fake::raise(IRQ));
    assert_eq!(frames(), [] as [Vec<InputValue>; 0]);
    // Later (the host's clock moves only when told) it is a press; its release came without an interrupt, so the
    // next release brings a press of its own.
    kernel::time::delay::msleep(20);
    assert!(irq::fake::raise(IRQ));
    assert_eq!(frames(), [key(1)]);
    set_status(false);
    kernel::time::delay::msleep(20);
    assert!(irq::fake::raise(IRQ));
    kernel::time::delay::msleep(20);
    assert!(irq::fake::raise(IRQ));
    assert_eq!(frames(), [key(0), key(1), key(0)]);

    // A restart leaves PS_HOLD set to a hard reset, a power-off to
    // shutting down, each time enabled again afterwards.
    call_reboot_notifiers(SYS_RESTART, None);
    assert_eq!((register(0x85a), register(0x85b)), (0x07, 0x80));
    call_reboot_notifiers(SYS_POWER_OFF, None);
    assert_eq!((register(0x85a), register(0x85b)), (0x04, 0x80));

    // Unbound, the key is gone and PS_HOLD left alone.
    let (controller, _, _) = devices
        .iter()
        .find(|(_, _, driver)| *driver == Some("test-spmi"))
        .unwrap();
    assert!(bus.unbind(controller));
    assert!(!irq::fake::raise(IRQ));
    assert!(
        !input::devices()
            .iter()
            .any(|device| device.name() == c"pm8941_pwrkey")
    );
    call_reboot_notifiers(SYS_RESTART, None);
    assert_eq!(register(0x85a), 0x04);
}
