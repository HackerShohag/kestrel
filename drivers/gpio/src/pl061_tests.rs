// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host test of `gpio-pl061` on a PL061 modelled as QEMU models it, with
//! QEMU `virt`'s power button on line 3 (a `gpio-keys` button).

use std::sync::Mutex;

use alloc::sync::Arc;
use alloc::vec::Vec;

use core::time::Duration;

use kernel::device::property::FwNode;
use kernel::gpio::consumer::{GpioDesc, GpiodFlags};
use kernel::input::{self, EV_KEY, EV_SYN, InputDevice, InputValue, KEY_POWER, SYN_REPORT};
use kernel::io::fake;
use kernel::platform::Bus;
use kernel::sync::SpinLock;
use kernel::testing::FdtBuilder;

const AT: u32 = 0x0903_0000;
/// The parent interrupt: SPI 7.
const IRQ: u32 = 7 + 32;

const GPIODIR: usize = 0x400;
const GPIOIS: usize = 0x404;
const GPIOIBE: usize = 0x408;
const GPIOIEV: usize = 0x40c;
const GPIOIE: usize = 0x410;
const GPIORIS: usize = 0x414;
const GPIOMIS: usize = 0x418;
const GPIOIC: usize = 0x41c;

/// The PL061 (QEMU's `hw/gpio/pl061.c`): the data register is read and
/// written through the address mask, outputs only; inputs are driven by
/// [`Pl061::drive`], and their edges and levels raise the interrupt
/// status.
struct Pl061 {
    region: Arc<fake::Region>,
    data: Arc<Mutex<u8>>,
}

impl Pl061 {
    fn new() -> Pl061 {
        let region = fake::add(AT as usize, 0x1000);
        for (index, id) in [0x61, 0x10, 0x04, 0x00, 0x0d, 0xf0, 0x05, 0xb1]
            .iter()
            .enumerate()
        {
            region.set(0xfe0 + 4 * index, 4, *id);
        }
        let data = Arc::new(Mutex::new(0u8));
        let shared = data.clone();
        region.set_model(Box::new(move |region, offset, _, write| {
            let mut data = shared.lock().unwrap();
            match (offset, write) {
                (0..0x400, None) => Some(u64::from(*data & (offset >> 2) as u8)),
                (0..0x400, Some(value)) => {
                    let mask = (offset >> 2) as u8 & region.get(GPIODIR, 1) as u8;
                    *data = *data & !mask | value as u8 & mask;
                    Some(0)
                }
                (GPIOMIS, None) => Some(region.get(GPIORIS, 1) & region.get(GPIOIE, 1)),
                (GPIOIC, Some(value)) => {
                    region.set(GPIORIS, 1, region.get(GPIORIS, 1) & !value);
                    Some(0)
                }
                _ => None,
            }
        }));
        Pl061 { region, data }
    }

    fn reg(&self, offset: usize) -> u8 {
        self.region.get(offset, 1) as u8
    }

    /// Drive input `line` at `level`; true if that raised the interrupt
    /// and a handler took it.
    fn drive(&self, line: u32, level: bool) -> bool {
        let mask = 1u8 << line;
        if self.reg(GPIODIR) & mask != 0 {
            return false;
        }
        let ris = {
            let mut data = self.data.lock().unwrap();
            let old = *data;
            *data = if level { old | mask } else { old & !mask };
            let (is, ibe, iev) = (self.reg(GPIOIS), self.reg(GPIOIBE), self.reg(GPIOIEV));
            let mut ris = self.reg(GPIORIS);
            if (old ^ *data) & mask != 0 && is & mask == 0 {
                ris |= if ibe & mask != 0 {
                    mask
                } else {
                    !(*data ^ iev) & mask
                };
            }
            ris |= !(*data ^ iev) & is;
            self.region.set(GPIORIS, 1, u64::from(ris));
            ris
        };
        ris & self.reg(GPIOIE) != 0 && kernel::irq::fake::raise(IRQ)
    }
}

/// QEMU `virt`'s nodes, and a consumer of an output line.
fn tree() -> kestrel_core::fdt::Fdt<'static> {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[1]);
    tree.begin("intc@8000000");
    tree.strings("compatible", &["arm,gic-v3"]);
    tree.cells("#interrupt-cells", &[3]);
    tree.flag("interrupt-controller");
    tree.cells("phandle", &[1]);
    tree.end();
    tree.begin("gpio-keys");
    tree.strings("compatible", &["gpio-keys"]);
    tree.begin("poweroff");
    tree.cells("gpios", &[2, 3, 0]);
    tree.cells("linux,code", &[u32::from(KEY_POWER)]);
    tree.strings("label", &["GPIO Key Poweroff"]);
    tree.end();
    tree.end();
    tree.begin(&format!("pl061@{AT:x}"));
    tree.cells("phandle", &[2]);
    tree.cells("interrupt-parent", &[1]);
    tree.cells("interrupts", &[0, 7, 4]);
    tree.flag("gpio-controller");
    tree.cells("#gpio-cells", &[2]);
    tree.strings("compatible", &["arm,pl061", "arm,primecell"]);
    tree.cells("reg", &[AT, 0x1000]);
    tree.end();
    tree.begin("led");
    tree.cells("led-gpios", &[2, 0, 0]);
    tree.end();
    tree.end();
    tree.finish()
}

/// The frames of the device called `gpio-keys`.
struct Recorder(SpinLock<Vec<Vec<InputValue>>>);

impl input::Handler for Recorder {
    fn connect(&self, _device: &Arc<InputDevice>) {}
    fn disconnect(&self, _device: &Arc<InputDevice>) {}
    fn events(&self, device: &InputDevice, frame: &[InputValue], _time: Duration) {
        if device.name() == c"gpio-keys" {
            self.0.lock().push(frame.to_vec());
        }
    }
}

static RECORDER: Recorder = Recorder(SpinLock::__new(Vec::new()));

fn power(value: i32) -> Vec<InputValue> {
    alloc::vec![
        InputValue {
            r#type: EV_KEY,
            code: KEY_POWER,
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
fn pl061_lines_and_the_power_button() {
    let pl061 = Pl061::new();
    // The boot loader left an interrupt enabled: probe disables it.
    pl061.region.set(GPIOIE, 1, 0xff);
    input::register_handler(&RECORDER);
    let frames = || core::mem::take(&mut *RECORDER.0.lock());

    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.populate(tree());
    crate::gpio_pl061::THIS_MODULE.init_on(bus);
    kestrel_input::gpio_keys::THIS_MODULE.init_on(bus);
    let bound = |name: &str| {
        bus.devices()
            .iter()
            .any(|(_, _, driver)| *driver == Some(name))
    };
    assert!(bound("pl061_gpio") && bound("gpio-keys"));

    // The button's line is an input interrupting on both edges, enabled.
    assert_eq!(pl061.reg(GPIODIR) & 1 << 3, 0);
    assert_eq!(pl061.reg(GPIOIS) & 1 << 3, 0);
    assert_eq!(pl061.reg(GPIOIBE) & 1 << 3, 1 << 3);
    assert_eq!(pl061.reg(GPIOIE), 1 << 3, "only the button's interrupt");
    // Released at probe: the state changes nothing, nothing is reported.
    assert_eq!(frames(), [] as [Vec<InputValue>; 0]);

    // QEMU's system_powerdown: the line goes high, then low 100 ms later.
    assert!(pl061.drive(3, true));
    assert_eq!(pl061.reg(GPIORIS), 0, "the edge was acknowledged");
    assert_eq!(frames(), [power(1)]);
    assert!(pl061.drive(3, false));
    assert_eq!(frames(), [power(0)]);

    // An output line: set through the masked data address.
    let led = FwNode::root(tree())
        .unwrap()
        .get_child_by_name(c"led")
        .unwrap();
    let desc =
        GpioDesc::fwnode_get_index(&led, Some(c"led"), 0, GpiodFlags::OutHigh, c"led").unwrap();
    assert_eq!(pl061.reg(GPIODIR), 1);
    assert_eq!(*pl061.data.lock().unwrap() & 1, 1);
    assert_eq!(desc.get_value(), Ok(true));
    desc.set_value(false).unwrap();
    assert_eq!(*pl061.data.lock().unwrap() & 1, 0);
    // Writing line 0 does not touch the button's line.
    assert_eq!(pl061.reg(GPIODIR) & 1 << 3, 0);
    drop(desc);

    // Unbound, the button's interrupt is masked and its parent free.
    assert!(bus.unbind(c"gpio-keys"));
    assert_eq!(pl061.reg(GPIOIE), 0);
    assert!(bus.unbind(c"9030000.pl061"));
    assert!(!kernel::irq::fake::raise(IRQ));
}
