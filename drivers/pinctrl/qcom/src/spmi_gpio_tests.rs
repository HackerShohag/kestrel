// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the PMIC GPIOs, on a PMIC whose registers are memory
//! behind a simulated SPMI controller, which is also the interrupt
//! controller the pins' interrupts go to.

use std::boxed::Box;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use core::sync::atomic::{AtomicU32, Ordering};

use kernel::device::Core;
use kernel::gpio::consumer::{GpioDesc, GpiodFlags};
use kernel::irq::domain::{self, IrqChip, Xlate};
use kernel::irq::{self, IrqReturn};
use kernel::of;
use kernel::pinctrl::{self, pinconf_generic};
use kernel::platform::{self, Adapter, Bus};
use kernel::prelude::*;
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

/// The peripherals' interrupts, numbered as the arbiter's specifier
/// gives them: slave, peripheral, interrupt.
struct Interrupts(Mutex<Vec<(&'static str, u32)>>);

impl IrqChip for Interrupts {
    fn irq_mask(&self, hwirq: u32) {
        self.0.lock().unwrap().push(("mask", hwirq));
    }
    fn irq_unmask(&self, hwirq: u32) {
        self.0.lock().unwrap().push(("unmask", hwirq));
    }
    fn irq_set_type(&self, hwirq: u32, _flow_type: u32) -> Result {
        self.0.lock().unwrap().push(("type", hwirq));
        Ok(())
    }
    fn irq_domain_translate(&self, specifier: &[u32]) -> Result<(u32, u32)> {
        let [sid, per, irq, flow_type] = specifier else {
            return Err(EINVAL);
        };
        Ok((sid << 16 | per << 8 | irq, *flow_type))
    }
}

static MEMORY: Mutex<Option<Arc<Memory>>> = Mutex::new(None);
static INTERRUPTS: Mutex<Option<Arc<Interrupts>>> = Mutex::new(None);

struct Controller;

kernel::of_device_table!(
    CONTROLLER_TABLE,
    (),
    [(of::DeviceId::new(c"test,spmi"), ())]
);

struct ControllerData {
    _spmi: spmi::Registration,
    _domain: domain::Registration,
}

impl platform::Driver for Controller {
    type IdInfo = ();
    type Data<'bound> = ControllerData;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&CONTROLLER_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<ControllerData, Error> + 'bound {
        let memory = MEMORY.lock().unwrap().clone().ok_or(ENODEV)?;
        let interrupts = INTERRUPTS.lock().unwrap().clone().ok_or(ENODEV)?;
        let node = pdev.as_ref().fwnode().ok_or(ENODEV)?;
        let domain = domain::add_tree(node, interrupts, Xlate::Chip)?;
        Ok(ControllerData {
            _spmi: spmi::Registration::add(pdev, memory)?,
            _domain: domain,
        })
    }
}

static CONTROLLER: Adapter<Controller> = Adapter::new("test-spmi");

static FIRED: AtomicU32 = AtomicU32::new(0);

struct Count;

impl irq::Handler for Count {
    fn handle(&self) -> IrqReturn {
        FIRED.fetch_add(1, Ordering::AcqRel);
        IrqReturn::Handled
    }
}

/// What the consumer saw at probe: the key's logical value and its
/// interrupt.
static SEEN: Mutex<Option<(bool, u32)>> = Mutex::new(None);

/// A consumer of two lines: a key (input, active low, with an interrupt)
/// and an output.
struct Consumer;

kernel::of_device_table!(CONSUMER_TABLE, (), [(of::DeviceId::new(c"test,keys"), ())]);

struct ConsumerData<'bound> {
    _irq: irq::Registration<'bound, Count>,
    _key: GpioDesc,
    _out: GpioDesc,
}

impl platform::Driver for Consumer {
    type IdInfo = ();
    type Data<'bound> = ConsumerData<'bound>;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&CONSUMER_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<ConsumerData<'bound>, Error> + 'bound {
        let dev = pdev.as_ref();
        let key = GpioDesc::get(dev, Some(c"key"), GpiodFlags::In)?;
        let out = GpioDesc::get(dev, Some(c"out"), GpiodFlags::OutHigh)?;
        let virq = key.to_irq()?;
        *SEEN.lock().unwrap() = Some((key.get_value()?, virq));
        let irq = irq::Registration::new(
            irq::IrqRequest::from_virq(dev, virq),
            irq::Flags::TRIGGER_FALLING,
            c"test-key",
            Count,
        )
        .__pinned_init()?;
        Ok(ConsumerData {
            _irq: irq,
            _key: key,
            _out: out,
        })
    }
}

static CONSUMER: Adapter<Consumer> = Adapter::new("test-keys");

fn tree() -> kestrel_core::fdt::Fdt<'static> {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[1]);
    tree.begin("spmi@c440000");
    tree.strings("compatible", &["test,spmi"]);
    tree.cells("#address-cells", &[2]);
    tree.cells("#size-cells", &[0]);
    tree.flag("interrupt-controller");
    tree.cells("#interrupt-cells", &[4]);
    tree.begin("pmic@2");
    tree.strings("compatible", &["qcom,pm8998", "qcom,spmi-pmic"]);
    tree.cells("reg", &[2, 0]);
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[0]);
    tree.begin("gpio@c000");
    tree.strings("compatible", &["qcom,pm8998-gpio", "qcom,spmi-gpio"]);
    tree.cells("reg", &[0xc000]);
    tree.flag("gpio-controller");
    tree.cells("gpio-ranges", &[7, 0, 0, 26]);
    tree.cells("#gpio-cells", &[2]);
    tree.flag("interrupt-controller");
    tree.cells("#interrupt-cells", &[2]);
    tree.cells("phandle", &[7]);
    tree.begin("key-state");
    tree.cells("phandle", &[8]);
    tree.begin("pinconf");
    tree.strings("pins", &["gpio6"]);
    tree.strings("function", &["normal"]);
    tree.flag("input-enable");
    tree.flag("bias-pull-up");
    tree.cells("qcom,drive-strength", &[3]);
    tree.end();
    tree.end();
    tree.end();
    tree.end();
    tree.end();
    tree.begin("keys");
    tree.strings("compatible", &["test,keys"]);
    tree.strings("pinctrl-names", &["default"]);
    tree.cells("pinctrl-0", &[8]);
    tree.cells("key-gpios", &[7, 6, 1]);
    tree.cells("out-gpios", &[7, 3, 0]);
    tree.end();
    tree.end();
    tree.finish()
}

/// Pad `pin`'s register `offset`, on slave 2.
fn reg(pin: u16, offset: u16) -> (u8, u16) {
    (2, 0xc000 + 0x100 * pin + offset)
}

#[test]
fn pmic_gpios_are_pins_lines_and_interrupts() {
    let mut registers = BTreeMap::new();
    for pin in 0..26 {
        registers.insert(reg(pin, 0x04), 0x10);
        // Four power sources and a buffer; the volume key's is LV/MV.
        registers.insert(reg(pin, 0x05), if pin == 5 { 0x11 } else { 0x01 });
    }
    // The key's pad as a boot loader might leave it: no pull, medium
    // drive, disabled; the input reads low (pressed, active low).
    registers.insert(reg(5, 0x42), 5);
    registers.insert(reg(5, 0x45), 0x02);
    registers.insert(reg(5, 0x46), 0x00);
    registers.insert(reg(5, 0x10), 0x00);
    let memory = Arc::new(Memory(Mutex::new(registers)));
    *MEMORY.lock().unwrap() = Some(memory.clone());
    let interrupts = Arc::new(Interrupts(Mutex::new(Vec::new())));
    *INTERRUPTS.lock().unwrap() = Some(interrupts.clone());
    let register = |pin: u16, offset: u16| {
        *memory
            .0
            .lock()
            .unwrap()
            .get(&reg(pin, offset))
            .unwrap_or(&0)
    };

    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.register(&CONTROLLER);
    bus.register(&CONSUMER);
    bus.populate(tree());
    kestrel_mfd::qcom_spmi_pmic::THIS_MODULE.init();
    crate::pinctrl_spmi_gpio::THIS_MODULE.init_on(bus);
    let devices = bus.devices();
    let bound = |name: &str| devices.iter().any(|(_, _, driver)| *driver == Some(name));
    assert!(bound("qcom-spmi-gpio"));
    assert!(bound("test-keys"), "the consumer got its pins and lines");

    // The key's pin state: pulled up (30 uA), low drive strength,
    // enabled, a digital input with the normal function.
    assert_eq!(register(5, 0x42), 0);
    assert_eq!(register(5, 0x45), 0x01);
    assert_eq!(register(5, 0x46), 0x80);
    assert_eq!(register(5, 0x40), 0);
    let gpio_node = {
        let root = kernel::device::property::FwNode::root(tree()).unwrap();
        (*root
            .get_child_by_name(c"spmi@c440000")
            .unwrap()
            .get_child_by_name(c"pmic@2")
            .unwrap()
            .get_child_by_name(c"gpio@c000")
            .unwrap())
        .clone()
    };
    assert_eq!(
        pinctrl::pin_config_get(
            &gpio_node,
            5,
            pinconf_generic::packed(pinconf_generic::PIN_CONFIG_END + 2, 0)
        ),
        Ok(pinconf_generic::packed(
            pinconf_generic::PIN_CONFIG_END + 2,
            3
        )),
        "qcom,drive-strength reads back as given"
    );
    // Line 3 of the device tree is pin 2: driven high, a push-pull
    // digital output.
    assert_eq!(register(2, 0x40), 1 << 4 | 1);
    assert_eq!(register(2, 0x46), 0x80);

    // The key read pressed; its interrupt is the arbiter's for slave 2,
    // peripheral 0xc5.
    let (pressed, virq) = SEEN.lock().unwrap().unwrap();
    assert!(pressed);
    let hwirq = 2 << 16 | 0xc5 << 8;
    let arbiter = domain::find_host(&gpio_node.parent().unwrap().parent().unwrap()).unwrap();
    assert_eq!(arbiter.find_mapping(hwirq), Some(virq));
    assert!(interrupts.0.lock().unwrap().contains(&("unmask", hwirq)));
    assert!(arbiter.handle(hwirq));
    assert_eq!(FIRED.load(Ordering::Acquire), 1);

    let chip = kernel::gpio::gpio_device_find_by_fwnode(&gpio_node).unwrap();
    assert_eq!(chip.chip().ngpio, 26);
    drop(chip);

    // The consumer goes, giving its interrupt back; then the controller,
    // taking the chip.
    assert!(bus.unbind(c"keys"));
    assert!(!arbiter.handle(hwirq));
    assert_eq!(FIRED.load(Ordering::Acquire), 1);
    let (controller, _, _) = devices
        .iter()
        .find(|(_, _, driver)| *driver == Some("test-spmi"))
        .unwrap();
    assert!(bus.unbind(controller));
    assert!(kernel::gpio::gpio_device_find_by_fwnode(&gpio_node).is_none());
}
