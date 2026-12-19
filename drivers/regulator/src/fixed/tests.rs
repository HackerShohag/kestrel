// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

use std::boxed::Box;
use std::sync::{Arc, Mutex};

use kernel::device::Core;
use kernel::device::property::FwNode;
use kernel::gpio::{self, Direction, GpioChip, GpioChipOps};
use kernel::platform::{self, Adapter, Bus};
use kernel::prelude::*;
use kernel::regulator::{Enabled, Regulator};
use kernel::testing::FdtBuilder;

/// Eight lines: `None` while an input, else the level driven.
static LINES: Mutex<[Option<bool>; 8]> = Mutex::new([None; 8]);

struct Chip;

impl GpioChipOps for Chip {
    fn get_direction(&self, offset: u32) -> Result<Direction> {
        Ok(match LINES.lock().unwrap()[offset as usize] {
            Some(_) => Direction::Out,
            None => Direction::In,
        })
    }
    fn direction_input(&self, offset: u32) -> Result {
        LINES.lock().unwrap()[offset as usize] = None;
        Ok(())
    }
    fn direction_output(&self, offset: u32, value: bool) -> Result {
        LINES.lock().unwrap()[offset as usize] = Some(value);
        Ok(())
    }
    fn get(&self, offset: u32) -> Result<bool> {
        Ok(LINES.lock().unwrap()[offset as usize] == Some(true))
    }
    fn set(&self, offset: u32, value: bool) -> Result {
        LINES.lock().unwrap()[offset as usize] = Some(value);
        Ok(())
    }
}

static VOLTAGE: Mutex<Option<i32>> = Mutex::new(None);

/// A touchscreen with `vdd-supply`, which it keeps on while bound.
struct Touch;

kernel::of_device_table!(
    TOUCH_TABLE,
    (),
    [(kernel::of::DeviceId::new(c"test,fixed-consumer"), ())]
);

impl platform::Driver for Touch {
    type IdInfo = ();
    type Data<'bound> = Regulator<Enabled>;
    const OF_ID_TABLE: Option<kernel::of::IdTable<()>> = Some(&TOUCH_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<Regulator<Enabled>, Error> + 'bound {
        let regulator = Regulator::<Enabled>::get(pdev.as_ref(), c"vdd")?;
        *VOLTAGE.lock().unwrap() = Some(regulator.get_voltage()?.as_microvolts());
        Ok(regulator)
    }
}

static TOUCH: Adapter<Touch> = Adapter::new("fixed-consumer");

fn fixed(tree: &mut FdtBuilder, name: &str, uv: u32, phandle: u32) {
    tree.begin(name);
    tree.strings("compatible", &["regulator-fixed"]);
    tree.strings("regulator-name", &[name]);
    tree.cells("regulator-min-microvolt", &[uv]);
    tree.cells("regulator-max-microvolt", &[uv]);
    tree.cells("phandle", &[phandle]);
}

#[test]
fn fixed_regulators_drive_their_enable_lines_as_linux_does() {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.begin("fixed-test-gpio");
    tree.flag("gpio-controller");
    tree.cells("#gpio-cells", &[2]);
    tree.cells("phandle", &[80]);
    tree.end();
    // The battery rail: nothing switches it.
    fixed(&mut tree, "fixed-test-vph", 3_700_000, 81);
    tree.end();
    // An always-on rail behind it.
    fixed(&mut tree, "fixed-test-s4a", 1_800_000, 82);
    tree.flag("regulator-always-on");
    tree.flag("regulator-boot-on");
    tree.cells("vin-supply", &[81]);
    tree.end();
    // A load switch: off until a consumer enables it.
    fixed(&mut tree, "fixed-test-ts", 1_800_000, 83);
    tree.cells("gpio", &[80, 3, 0]);
    tree.flag("enable-active-high");
    tree.cells("vin-supply", &[82]);
    tree.end();
    // A load switch the boot loader left on.
    fixed(&mut tree, "fixed-test-panel", 3_300_000, 84);
    tree.cells("gpio", &[80, 5, 0]);
    tree.flag("enable-active-high");
    tree.flag("regulator-boot-on");
    tree.end();
    // Not a fixed regulator at all.
    tree.begin("fixed-test-variable");
    tree.strings("compatible", &["regulator-fixed"]);
    tree.strings("regulator-name", &["variable"]);
    tree.cells("regulator-min-microvolt", &[1_800_000]);
    tree.cells("regulator-max-microvolt", &[3_300_000]);
    tree.end();
    tree.begin("fixed-test-touch");
    tree.strings("compatible", &["test,fixed-consumer"]);
    tree.cells("vdd-supply", &[83]);
    tree.end();
    tree.end();
    let tree = tree.finish();

    let root = FwNode::root(tree).unwrap();
    let _chip = gpio::add(
        GpioChip {
            label: CString::try_from_str("fixed-test-gpio").unwrap(),
            ngpio: 8,
            node: (*root.get_child_by_name(c"fixed-test-gpio").unwrap()).clone(),
            invalid: Vec::new(),
        },
        Arc::new(Chip),
    )
    .unwrap();

    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.populate(tree);
    crate::fixed::THIS_MODULE.init_on(bus);
    let bound = |name: &str| {
        bus.devices()
            .iter()
            .find(|(device, _, _)| device.to_str() == Ok(name))
            .and_then(|(_, _, driver)| *driver)
    };
    for name in [
        "fixed-test-vph",
        "fixed-test-s4a",
        "fixed-test-ts",
        "fixed-test-panel",
    ] {
        assert_eq!(bound(name), Some("reg-fixed-voltage"), "{name}");
    }
    assert_eq!(bound("fixed-test-variable"), None);
    // Requested low unless on at boot.
    assert_eq!(LINES.lock().unwrap()[3], Some(false));
    assert_eq!(LINES.lock().unwrap()[5], Some(true));

    // A consumer turns the switch on, and it reads its one voltage.
    bus.register(&TOUCH);
    assert_eq!(bound("fixed-test-touch"), Some("fixed-consumer"));
    assert_eq!(LINES.lock().unwrap()[3], Some(true));
    assert_eq!(*VOLTAGE.lock().unwrap(), Some(1_800_000));
    // And off when it lets go; the always-on rail behind stays.
    assert!(bus.unbind(c"fixed-test-touch"));
    assert_eq!(LINES.lock().unwrap()[3], Some(false));
}
