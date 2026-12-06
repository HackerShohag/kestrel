// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

use rust_alloc::format;
use rust_alloc::string::String;

use super::pinconf_generic::*;
use super::*;
use crate::device::Core;
use crate::error::Error;
use crate::init::PinInit;
use crate::of;
use crate::platform::{self, Adapter, Bus};
use crate::testing::FdtBuilder;

static LOG: SpinLock<Vec<String>> = SpinLock::__new(Vec::new());

fn take() -> Vec<String> {
    core::mem::take(&mut *LOG.lock())
}

static PINS: [PinDesc; 4] = [
    PinDesc {
        number: 0,
        name: "gpio0",
    },
    PinDesc {
        number: 1,
        name: "gpio1",
    },
    PinDesc {
        number: 2,
        name: "gpio2",
    },
    PinDesc {
        number: 3,
        name: "gpio3",
    },
];

/// One group per pin, as Qualcomm's controllers, and a two-pin group.
const GROUPS: [(&str, &[u32]); 5] = [
    ("gpio0", &[0]),
    ("gpio1", &[1]),
    ("gpio2", &[2]),
    ("gpio3", &[3]),
    ("uart", &[2, 3]),
];

static FUNCTIONS: [PinFunction; 3] = [
    PinFunction {
        name: "gpio",
        groups: &["gpio0", "gpio1", "gpio2", "gpio3"],
        is_gpio: true,
    },
    PinFunction {
        name: "uart",
        groups: &["uart"],
        is_gpio: false,
    },
    PinFunction {
        name: "spi",
        groups: &["gpio0", "gpio1"],
        is_gpio: false,
    },
];

struct Ops;

impl PinctrlOps for Ops {
    fn get_groups_count(&self) -> usize {
        GROUPS.len()
    }
    fn get_group_name(&self, selector: usize) -> &str {
        GROUPS[selector].0
    }
    fn get_group_pins(&self, selector: usize) -> &[u32] {
        GROUPS[selector].1
    }
    fn request(&self, pin: u32) -> Result {
        LOG.lock().push(format!("request {pin}"));
        Ok(())
    }
    fn free(&self, pin: u32) {
        LOG.lock().push(format!("free {pin}"));
    }
    fn set_mux(&self, function: usize, group: usize) -> Result {
        LOG.lock().push(format!(
            "mux {} {}",
            GROUPS[group].0, FUNCTIONS[function].name
        ));
        Ok(())
    }
    fn gpio_request_enable(&self, pin: u32) -> Result {
        LOG.lock().push(format!("gpio {pin}"));
        Ok(())
    }
    fn pin_config_group_set(&self, group: usize, configs: &[u64]) -> Result {
        for &config in configs {
            LOG.lock().push(format!(
                "config {} {} {}",
                GROUPS[group].0,
                param(config),
                argument(config)
            ));
        }
        Ok(())
    }
}

struct Controller;

crate::of_device_table!(
    CONTROLLER_TABLE,
    (),
    [(of::DeviceId::new(c"test,pinctrl"), ())]
);

impl platform::Driver for Controller {
    type IdInfo = ();
    type Data<'bound> = Registration;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&CONTROLLER_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<Registration, Error> + 'bound {
        let node = pdev.as_ref().fwnode().ok_or(EINVAL)?;
        let desc = PinctrlDesc {
            name: CString::try_from_str("test-pinctrl")?,
            pins: &PINS,
            functions: &FUNCTIONS,
            strict: true,
            dt_map_type: MapType::ConfigsGroup,
            custom_params: &[("vendor,strength", PIN_CONFIG_END + 1, 0)],
        };
        register(node, desc, Arc::new(Ops))
    }
}

struct User;

crate::of_device_table!(
    USER_TABLE,
    (),
    [(of::DeviceId::new(c"test,pinctrl-user"), ())]
);

impl platform::Driver for User {
    type IdInfo = ();
    type Data<'bound> = ();
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&USER_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<(), Error> + 'bound {
        LOG.lock().push(format!(
            "probe {}",
            pdev.as_ref().name().to_str().unwrap_or("?")
        ));
        Ok(())
    }
}

static CONTROLLER: Adapter<Controller> = Adapter::new("test-pinctrl");
static USER: Adapter<User> = Adapter::new("test-pinctrl-user");

#[test]
fn devices_get_their_pins_before_probe_and_own_them_while_bound() {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.begin("pinctrl-test");
    tree.strings("compatible", &["test,pinctrl"]);
    tree.strings("pinctrl-names", &["default"]);
    tree.cells("pinctrl-0", &[41]);
    tree.begin("hog-state");
    tree.cells("phandle", &[41]);
    tree.strings("pins", &["gpio0"]);
    tree.strings("function", &["gpio"]);
    tree.flag("output-high");
    tree.end();
    tree.begin("dev-default");
    tree.cells("phandle", &[42]);
    tree.begin("uart-pins");
    tree.strings("pins", &["uart"]);
    tree.strings("function", &["uart"]);
    tree.end();
    tree.begin("cfg");
    tree.strings("pins", &["gpio1"]);
    tree.cells("drive-strength", &[8]);
    tree.flag("bias-pull-up");
    tree.cells("vendor,strength", &[3]);
    tree.end();
    tree.end();
    tree.begin("dev-init");
    tree.cells("phandle", &[43]);
    tree.strings("pins", &["gpio1"]);
    tree.strings("function", &["spi"]);
    tree.end();
    tree.begin("other");
    tree.cells("phandle", &[44]);
    tree.strings("pins", &["uart"]);
    tree.strings("function", &["uart"]);
    tree.end();
    tree.end();
    tree.begin("device-a");
    tree.strings("compatible", &["test,pinctrl-user"]);
    tree.strings("pinctrl-names", &["init", "default"]);
    tree.cells("pinctrl-0", &[43]);
    tree.cells("pinctrl-1", &[42]);
    tree.end();
    tree.begin("device-b");
    tree.strings("compatible", &["test,pinctrl-user"]);
    tree.strings("pinctrl-names", &["default"]);
    tree.cells("pinctrl-0", &[44]);
    tree.end();
    tree.end();
    let tree = tree.finish();

    let bus: &'static Bus = rust_alloc::boxed::Box::leak(rust_alloc::boxed::Box::new(Bus::new()));
    bus.populate(tree);
    // The users wait for their pin controller.
    bus.register(&USER);
    assert_eq!(take(), [] as [&str; 0]);
    bus.register(&CONTROLLER);
    assert_eq!(
        take(),
        [
            // The controller's hog: muxed, then configured.
            "request 0",
            "mux gpio0 gpio",
            format!("config gpio0 {PIN_CONFIG_LEVEL} 1").as_str(),
            // device-a: its init state before probe, its default after.
            "request 1",
            "mux gpio1 spi",
            "probe device-a",
            "free 1",
            "request 2",
            "request 3",
            "mux uart uart",
            // In the order of Linux's table of properties.
            format!("config gpio1 {PIN_CONFIG_BIAS_PULL_UP} 1").as_str(),
            format!("config gpio1 {PIN_CONFIG_DRIVE_STRENGTH} 8").as_str(),
            // Then the controller's own.
            format!("config gpio1 {} 3", PIN_CONFIG_END + 1).as_str(),
            // device-b wants the UART pins device-a holds: it does not
            // probe.
        ]
    );

    let root = FwNode::root(tree).unwrap();
    let controller = (*root.get_child_by_name(c"pinctrl-test").unwrap()).clone();
    // A strict controller: a pin muxed to the UART is no GPIO; a pin
    // muxed to its GPIO function is.
    assert_eq!(gpio_request(&controller, 2, c"gpio-user"), Err(EBUSY));
    assert_eq!(gpio_request(&controller, 0, c"gpio-user"), Ok(()));
    assert_eq!(take(), ["gpio 0"]);

    // Unbinding device-a frees its pins: the UART pins can be a GPIO now.
    assert!(bus.unbind(c"device-a"));
    assert_eq!(take(), ["free 2", "free 3"]);
    assert_eq!(gpio_request(&controller, 2, c"gpio-user"), Ok(()));
    assert_eq!(take(), ["gpio 2"]);
}
