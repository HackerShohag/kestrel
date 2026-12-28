// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of `gpio-keys` on a simulated GPIO chip whose lines are
//! levels the test sets, and whose interrupts it raises.

use std::boxed::Box;
use std::sync::Mutex;

use alloc::sync::Arc;
use alloc::vec::Vec;

use core::time::Duration;

use kernel::device::Core;
use kernel::gpio::{self, Direction, GpioChip, GpioChipOps};
use kernel::input::{
    self, ABS_SND_PROFILE, EV_ABS, EV_KEY, EV_SW, EV_SYN, InputDevice, InputValue, KEY_POWER,
    KEY_VOLUMEDOWN, KEY_VOLUMEUP, SW_LID, SYN_REPORT,
};
use kernel::irq::domain::{self, IRQ_TYPE_NONE, IrqChip, IrqDomain, Xlate};
use kernel::of;
use kernel::platform::{self, Adapter, Bus};
use kernel::prelude::*;
use kernel::str::CString;
use kernel::sync::SpinLock;
use kernel::testing::FdtBuilder;
use kernel::time::{Instant, Monotonic};

/// Eight lines whose levels the test sets.
struct Lines {
    levels: Mutex<[bool; 8]>,
    domain: Mutex<Option<Arc<IrqDomain>>>,
}

impl GpioChipOps for Lines {
    fn get_direction(&self, _offset: u32) -> Result<Direction> {
        Ok(Direction::In)
    }
    fn direction_input(&self, _offset: u32) -> Result {
        Ok(())
    }
    fn direction_output(&self, _offset: u32, _value: bool) -> Result {
        Err(EINVAL)
    }
    fn get(&self, offset: u32) -> Result<bool> {
        Ok(self.levels.lock().unwrap()[offset as usize])
    }
    fn set(&self, _offset: u32, _value: bool) -> Result {
        Err(EINVAL)
    }
    fn to_irq(&self, offset: u32) -> Result<u32> {
        let domain = self.domain.lock().unwrap().clone().ok_or(ENXIO)?;
        domain.create_mapping(offset, IRQ_TYPE_NONE)
    }
}

/// The lines' interrupts, which need nothing done.
struct Interrupts;

impl IrqChip for Interrupts {
    fn irq_mask(&self, _hwirq: u32) {}
    fn irq_unmask(&self, _hwirq: u32) {}
    fn irq_set_type(&self, _hwirq: u32, _flow_type: u32) -> Result {
        Ok(())
    }
}

static LINES: Mutex<Option<Arc<Lines>>> = Mutex::new(None);

struct Chip;

kernel::of_device_table!(CHIP_TABLE, (), [(of::DeviceId::new(c"test,gpio"), ())]);

struct ChipData {
    _gpio: gpio::Registration,
    _domain: domain::Registration,
}

impl platform::Driver for Chip {
    type IdInfo = ();
    type Data<'bound> = ChipData;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&CHIP_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<ChipData, Error> + 'bound {
        let node = pdev.as_ref().fwnode().ok_or(ENODEV)?;
        let lines = LINES.lock().unwrap().clone().ok_or(ENODEV)?;
        let domain = domain::add_linear(node, 8, Arc::new(Interrupts), Xlate::TwoCell)?;
        *lines.domain.lock().unwrap() = Some(domain.domain().clone());
        let chip = GpioChip {
            label: CString::try_from_str("test-gpio")?,
            ngpio: 8,
            node: node.clone(),
            invalid: Vec::new(),
        };
        Ok(ChipData {
            _gpio: gpio::add(chip, lines)?,
            _domain: domain,
        })
    }
}

static CHIP: Adapter<Chip> = Adapter::new("test-gpio");

fn tree() -> kestrel_core::fdt::Fdt<'static> {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.begin("gpio");
    tree.strings("compatible", &["test,gpio"]);
    tree.flag("gpio-controller");
    tree.cells("#gpio-cells", &[2]);
    tree.flag("interrupt-controller");
    tree.cells("#interrupt-cells", &[2]);
    tree.cells("phandle", &[1]);
    tree.end();
    tree.begin("gpio-keys");
    tree.strings("compatible", &["gpio-keys"]);
    tree.strings("label", &["Volume keys"]);
    tree.flag("autorepeat");
    for (name, code, line) in [
        ("key-vol-down", KEY_VOLUMEDOWN, 5),
        ("key-vol-up", KEY_VOLUMEUP, 6),
    ] {
        tree.begin(name);
        tree.cells("linux,code", &[u32::from(code)]);
        tree.cells("gpios", &[1, line, 1]);
        tree.cells("debounce-interval", &[15]);
        tree.end();
    }
    // A button that is only an interrupt, released 10 ms after it.
    tree.begin("key-power");
    tree.cells("linux,code", &[u32::from(KEY_POWER)]);
    tree.cells("interrupt-parent", &[1]);
    tree.cells("interrupts", &[7, 1]);
    tree.cells("debounce-interval", &[10]);
    tree.end();
    tree.begin("key-disabled");
    tree.cells("linux,code", &[1]);
    tree.strings("status", &["disabled"]);
    tree.end();
    tree.end();
    // The OnePlus 6's alert slider: one of three lines is active, and
    // says where the slider is; with a lid switch, as its hall sensor.
    tree.begin("alert-slider");
    tree.strings("compatible", &["gpio-keys"]);
    tree.strings("label", &["Alert slider"]);
    for (name, line, position) in [("top", 0, 0), ("middle", 1, 1), ("bottom", 2, 2)] {
        tree.begin(name);
        tree.cells("linux,input-type", &[u32::from(EV_ABS)]);
        tree.cells("linux,code", &[u32::from(ABS_SND_PROFILE)]);
        tree.cells("linux,input-value", &[position]);
        tree.cells("gpios", &[1, line, 1]);
        tree.flag("linux,can-disable");
        tree.end();
    }
    tree.begin("lid");
    tree.cells("linux,input-type", &[u32::from(EV_SW)]);
    tree.cells("linux,code", &[u32::from(SW_LID)]);
    tree.cells("gpios", &[1, 3, 1]);
    tree.end();
    tree.end();
    tree.end();
    tree.finish()
}

/// A handler that records the frames of the devices called
/// `Volume keys`, and of the alert slider.
struct Recorder(
    SpinLock<Vec<Vec<InputValue>>>,
    SpinLock<Vec<Vec<InputValue>>>,
);

impl input::Handler for Recorder {
    fn connect(&self, _device: &Arc<InputDevice>) {}
    fn disconnect(&self, _device: &Arc<InputDevice>) {}
    fn events(&self, device: &InputDevice, frame: &[InputValue], _time: Duration) {
        if device.name() == c"Volume keys" {
            self.0.lock().push(frame.to_vec());
        } else if device.name() == c"Alert slider" {
            self.1.lock().push(frame.to_vec());
        }
    }
}

static RECORDER: Recorder = Recorder(SpinLock::__new(Vec::new()), SpinLock::__new(Vec::new()));

fn key(code: u16, value: i32) -> Vec<InputValue> {
    one(EV_KEY, code, value)
}

/// A frame of one event.
fn one(r#type: u16, code: u16, value: i32) -> Vec<InputValue> {
    alloc::vec![
        InputValue {
            r#type,
            code,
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
fn gpio_keys_report_lines_and_interrupts() {
    let _serial = crate::SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Active low: volume down is held at boot, volume up is not; the
    // slider is in the middle and the lid open.
    let lines = Arc::new(Lines {
        levels: Mutex::new([true, false, true, true, true, false, true, true]),
        domain: Mutex::new(None),
    });
    *LINES.lock().unwrap() = Some(lines.clone());
    input::register_handler(&RECORDER);
    let frames = || core::mem::take(&mut *RECORDER.0.lock());

    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.register(&CHIP);
    bus.populate(tree());
    crate::gpio_keys::THIS_MODULE.init_on(bus);
    assert!(
        bus.devices()
            .iter()
            .any(|(_, _, driver)| *driver == Some("gpio-keys"))
    );
    let device = input::devices()
        .into_iter()
        .find(|device| device.name() == c"Volume keys")
        .unwrap();
    assert_eq!(device.phys(), Some(c"gpio-keys/input0"));
    let keys = device.capabilities(EV_KEY).unwrap();
    assert!(keys.test(KEY_VOLUMEDOWN) && keys.test(KEY_VOLUMEUP) && keys.test(KEY_POWER));
    assert!(!keys.test(1), "a disabled button is no button");
    assert_eq!(device.autorepeat(), Some((250, 33)));
    // The state at probe: volume down is down.
    assert_eq!(frames(), [key(KEY_VOLUMEDOWN, 1)]);

    let gpio = kernel::device::property::FwNode::root(tree())
        .unwrap()
        .get_child_by_name(c"gpio")
        .unwrap();
    let domain = domain::find_host(&gpio).unwrap();

    // Volume up goes down: read once the 15 ms debounce time has passed.
    lines.levels.lock().unwrap()[6] = false;
    let before = Instant::<Monotonic>::now();
    assert!(domain.handle(6));
    assert!(before.elapsed().as_millis() >= 15);
    assert_eq!(frames(), [key(KEY_VOLUMEUP, 1)]);
    // A bounce that changes nothing reports nothing.
    assert!(domain.handle(6));
    assert_eq!(frames(), [] as [Vec<InputValue>; 0]);
    lines.levels.lock().unwrap()[6] = true;
    assert!(domain.handle(6));
    assert_eq!(frames(), [key(KEY_VOLUMEUP, 0)]);

    // The interrupt-only button: pressed, then released 10 ms later.
    let before = Instant::<Monotonic>::now();
    assert!(domain.handle(7));
    assert!(before.elapsed().as_millis() >= 10);
    let power: Vec<Vec<InputValue>> = RECORDER.0.lock().drain(..).collect();
    assert_eq!(power, [key(KEY_POWER, 1), key(KEY_POWER, 0)]);

    // The slider: the position it starts in, then where it moves to; the
    // line it leaves reports nothing.
    let slider = || core::mem::take(&mut *RECORDER.1.lock());
    let profile = |value| one(EV_ABS, ABS_SND_PROFILE, value);
    assert_eq!(slider(), [profile(1)]);
    lines.levels.lock().unwrap()[1] = true;
    assert!(domain.handle(1));
    assert_eq!(slider(), [] as [Vec<InputValue>; 0]);
    lines.levels.lock().unwrap()[2] = false;
    assert!(domain.handle(2));
    assert_eq!(slider(), [profile(2)]);
    lines.levels.lock().unwrap()[3] = false;
    assert!(domain.handle(3));
    assert_eq!(slider(), [one(EV_SW, SW_LID, 1)]);
    assert!(bus.unbind(c"alert-slider"));

    // Unbound, the held key is released and the interrupts are free.
    assert!(bus.unbind(c"gpio-keys"));
    assert_eq!(frames(), [key(KEY_VOLUMEDOWN, 0)]);
    assert!(!domain.handle(6));
    assert!(!domain.handle(7));
}
