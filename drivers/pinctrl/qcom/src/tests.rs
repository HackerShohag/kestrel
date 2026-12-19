// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the SDM845 TLMM against a simulated register range.

use core::sync::atomic::{AtomicU32, Ordering};
use std::boxed::Box;

use kernel::device::Core;
use kernel::device::property::FwNode;
use kernel::gpio::consumer::{GpioDesc, GpiodFlags};
use kernel::io::fake;
use kernel::irq::domain::IRQ_TYPE_EDGE_RISING;
use kernel::irq::{self, IrqReturn};
use kernel::of;
use kernel::platform::{self, Adapter, Bus};
use kernel::prelude::*;
use kernel::testing::FdtBuilder;

const TLMM: usize = 0x0340_0000;
const NORTH: usize = 0x0050_0000;
const EAST: usize = 0x0010_0000;

/// The offsets of GPIO `id`'s control, I/O, interrupt configuration and
/// interrupt status registers in tile `tile`.
fn regs(tile: usize, id: usize) -> [usize; 4] {
    let ctl = tile + 0x1000 * id;
    [ctl, ctl + 4, ctl + 8, ctl + 0xc]
}

static FIRED: AtomicU32 = AtomicU32::new(0);

struct Count;

impl irq::Handler for Count {
    fn handle(&self) -> IrqReturn {
        FIRED.fetch_add(1, Ordering::AcqRel);
        IrqReturn::Handled
    }
}

struct User;

kernel::of_device_table!(USER_TABLE, (), [(of::DeviceId::new(c"test,tlmm-user"), ())]);

impl platform::Driver for User {
    type IdInfo = ();
    type Data<'bound> = irq::Registration<'bound, Count>;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&USER_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<irq::Registration<'bound, Count>, Error> + 'bound {
        pdev.request_irq_by_index(irq::Flags::TRIGGER_NONE, 0, c"tlmm-user", Count)
    }
}

static USER: Adapter<User> = Adapter::new("tlmm-user");

fn tree() -> kestrel_core::fdt::Fdt<'static> {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[1]);
    tree.begin("interrupt-controller@17a00000");
    tree.strings("compatible", &["arm,gic-v3"]);
    tree.flag("interrupt-controller");
    tree.cells("#interrupt-cells", &[3]);
    tree.cells("phandle", &[1]);
    tree.end();
    tree.begin("pinctrl@3400000");
    tree.strings("compatible", &["qcom,sdm845-pinctrl"]);
    tree.cells("reg", &[TLMM as u32, 0xc0_0000]);
    tree.cells("interrupt-parent", &[1]);
    // GIC_SPI 208 IRQ_TYPE_LEVEL_HIGH
    tree.cells("interrupts", &[0, 208, 4]);
    tree.flag("gpio-controller");
    tree.cells("#gpio-cells", &[2]);
    tree.flag("interrupt-controller");
    tree.cells("#interrupt-cells", &[2]);
    // The phone's: lines the secure world owns.
    tree.cells("gpio-reserved-ranges", &[0, 4, 81, 4]);
    tree.cells("phandle", &[2]);
    tree.begin("user-default-state");
    tree.cells("phandle", &[3]);
    tree.begin("uart-pins");
    tree.strings("pins", &["gpio4", "gpio5"]);
    tree.strings("function", &["qup9"]);
    tree.end();
    tree.begin("cfg-pins");
    tree.strings("pins", &["gpio6"]);
    tree.flag("bias-pull-up");
    tree.cells("drive-strength", &[8]);
    tree.end();
    tree.end();
    tree.begin("reserved-state");
    tree.cells("phandle", &[4]);
    tree.strings("pins", &["gpio1"]);
    tree.strings("function", &["qup0"]);
    tree.end();
    tree.end();
    tree.begin("user");
    tree.strings("compatible", &["test,tlmm-user"]);
    tree.strings("pinctrl-names", &["default"]);
    tree.cells("pinctrl-0", &[3]);
    tree.cells("interrupts-extended", &[2, 30, IRQ_TYPE_EDGE_RISING]);
    tree.cells("reset-gpios", &[2, 31, 0]);
    tree.cells("secure-gpios", &[2, 2, 0, 2, 82, 0]);
    tree.end();
    tree.begin("intruder");
    tree.strings("compatible", &["test,tlmm-user"]);
    tree.strings("pinctrl-names", &["default"]);
    tree.cells("pinctrl-0", &[4]);
    tree.cells("interrupts-extended", &[2, 7, IRQ_TYPE_EDGE_RISING]);
    tree.end();
    tree.end();
    tree.finish()
}

#[test]
fn the_tlmm_muxes_configures_drives_and_interrupts_but_never_touches_reserved_lines() {
    let region = fake::add(TLMM, 0xc0_0000);
    let get = |offset: usize| region.get(offset, 4) as u32;
    let tree = tree();
    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.register(&USER);
    bus.populate(tree);
    crate::pinctrl_sdm845::THIS_MODULE.init_on(bus);
    let bound = |name: &str| {
        bus.devices()
            .iter()
            .find(|(device, _, _)| device.to_str() == Ok(name))
            .and_then(|(_, _, driver)| *driver)
    };
    assert_eq!(bound("3400000.pinctrl"), Some("sdm845-pinctrl"));
    assert_eq!(bound("user"), Some("tlmm-user"));
    // A state that names a reserved pin fails, and nothing is written.
    assert_eq!(bound("intruder"), None);
    for id in 0..4 {
        assert_eq!(get(regs(EAST, id)[0]), 0, "gpio{id}");
    }

    // The default state: gpio4 and gpio5 muxed to qup9 (function 1 at
    // bit 2), gpio6 pulled up (3 at bit 0) with 8 mA (3 at bit 6).
    assert_eq!(get(regs(NORTH, 4)[0]), 1 << 2);
    assert_eq!(get(regs(NORTH, 5)[0]), 1 << 2);
    assert_eq!(get(regs(NORTH, 6)[0]), 0xc3);

    // gpio30's interrupt: a GPIO input, routed to the application
    // processor (3 at bit 5), raw status, rising edge (1 at bit 2,
    // polarity bit 1), enabled.
    let [ctl30, _, cfg30, status30] = regs(EAST, 30);
    assert_eq!(get(ctl30), 0);
    assert_eq!(get(cfg30), (3 << 5) | (1 << 4) | (1 << 2) | (1 << 1) | 1);
    region.set(status30, 4, 1);
    assert!(irq::fake::raise(208 + 32));
    assert_eq!(FIRED.load(Ordering::Acquire), 1);
    assert_eq!(get(status30), 0, "acknowledged");
    // A summary interrupt with nothing pending is not handled twice.
    assert!(irq::fake::raise(208 + 32));
    assert_eq!(FIRED.load(Ordering::Acquire), 1);

    // An output line: the level first, then the output enable (bit 9).
    let root = FwNode::root(tree).unwrap();
    let user = (*root.get_child_by_name(c"user").unwrap()).clone();
    let reset = GpioDesc::fwnode_get_index(&user, Some(c"reset"), 0, GpiodFlags::OutHigh, c"reset")
        .unwrap();
    let [ctl31, io31, _, _] = regs(NORTH, 31);
    assert_eq!(get(io31), 1 << 1);
    assert_eq!(get(ctl31), 1 << 9);
    reset.set_value(false).unwrap();
    assert_eq!(get(io31), 0);
    region.set(io31, 4, 1);
    assert_eq!(reset.get_value(), Ok(true));
    reset.direction_input().unwrap();
    assert_eq!(get(ctl31), 0);

    // Reserved lines are never handed out.
    for index in 0..2 {
        assert_eq!(
            GpioDesc::fwnode_get_index(&user, Some(c"secure"), index, GpiodFlags::In, c"secure")
                .err(),
            Some(EINVAL)
        );
    }

    // Unbinding the user masks its interrupt: the edge still latches
    // (raw status stays on) but does not reach the summary.
    assert!(bus.unbind(c"user"));
    assert_eq!(get(cfg30), (3 << 5) | (1 << 4) | (1 << 2) | (1 << 1));
    region.set(status30, 4, 1);
    assert!(irq::fake::raise(208 + 32));
    assert_eq!(FIRED.load(Ordering::Acquire), 1);

    // Unbinding the TLMM frees it and gives its registers back, once the
    // last line taken from it is let go.
    drop(reset);
    assert!(bus.unbind(c"3400000.pinctrl"));
    assert!(!region.is_claimed());
}
