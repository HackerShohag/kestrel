// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

use rust_alloc::format;
use rust_alloc::string::String;

use super::consumer::{GpioDesc, GpiodFlags};
use super::*;
use crate::pinctrl::{self, MapType, PinDesc, PinFunction, PinctrlDesc, PinctrlOps};
use crate::testing::FdtBuilder;

static LOG: SpinLock<Vec<String>> = SpinLock::__new(Vec::new());

fn take() -> Vec<String> {
    core::mem::take(&mut *LOG.lock())
}

/// Eight lines that remember their levels.
struct Chip {
    levels: SpinLock<[bool; 8]>,
    out: SpinLock<[bool; 8]>,
}

impl GpioChipOps for Chip {
    fn get_direction(&self, offset: u32) -> Result<Direction> {
        Ok(if self.out.lock()[offset as usize] {
            Direction::Out
        } else {
            Direction::In
        })
    }
    fn direction_input(&self, offset: u32) -> Result {
        self.out.lock()[offset as usize] = false;
        LOG.lock().push(format!("in {offset}"));
        Ok(())
    }
    fn direction_output(&self, offset: u32, value: bool) -> Result {
        self.out.lock()[offset as usize] = true;
        self.levels.lock()[offset as usize] = value;
        LOG.lock().push(format!("out {offset} {}", value as u8));
        Ok(())
    }
    fn get(&self, offset: u32) -> Result<bool> {
        Ok(self.levels.lock()[offset as usize])
    }
    fn set(&self, offset: u32, value: bool) -> Result {
        self.levels.lock()[offset as usize] = value;
        LOG.lock().push(format!("set {offset} {}", value as u8));
        Ok(())
    }
}

static PINS: [PinDesc; 8] = [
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
    PinDesc {
        number: 4,
        name: "gpio4",
    },
    PinDesc {
        number: 5,
        name: "gpio5",
    },
    PinDesc {
        number: 6,
        name: "gpio6",
    },
    PinDesc {
        number: 7,
        name: "gpio7",
    },
];

static FUNCTIONS: [PinFunction; 1] = [PinFunction {
    name: "gpio",
    groups: &[],
    is_gpio: true,
}];

/// A pin controller that only records which pins become GPIOs.
struct Pins;

impl PinctrlOps for Pins {
    fn get_groups_count(&self) -> usize {
        0
    }
    fn get_group_name(&self, _selector: usize) -> &str {
        ""
    }
    fn get_group_pins(&self, _selector: usize) -> &[u32] {
        &[]
    }
    fn set_mux(&self, _function: usize, _group: usize) -> Result {
        Ok(())
    }
    fn gpio_request_enable(&self, pin: u32) -> Result {
        LOG.lock().push(format!("pin {pin} gpio"));
        Ok(())
    }
    fn gpio_disable_free(&self, pin: u32) {
        LOG.lock().push(format!("pin {pin} free"));
    }
}

#[test]
fn consumers_get_lines_with_their_polarity_and_never_reserved_ones() {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.begin("gpio-test-chip");
    tree.flag("gpio-controller");
    tree.cells("#gpio-cells", &[2]);
    tree.cells("gpio-reserved-ranges", &[2, 2]);
    tree.cells("gpio-ranges", &[60, 0, 0, 8]);
    tree.cells("phandle", &[60]);
    tree.end();
    tree.begin("consumer");
    // GPIO_ACTIVE_LOW
    tree.cells("reset-gpios", &[60, 1, 1]);
    tree.cells("enable-gpios", &[60, 3, 0]);
    tree.cells("irq-gpios", &[60, 5, 0]);
    tree.end();
    tree.begin("fixed");
    tree.strings("compatible", &["regulator-fixed"]);
    // Active low in the specifier, but enable-active-high decides.
    tree.cells("gpio", &[60, 4, 1]);
    tree.flag("enable-active-high");
    tree.end();
    tree.end();
    let tree = tree.finish();
    let root = FwNode::root(tree).unwrap();
    let node = |name: &CStr| (*root.get_child_by_name(name).unwrap()).clone();
    let consumer = node(c"consumer");
    let chip_node = node(c"gpio-test-chip");

    // No chip yet: the consumer waits.
    assert_eq!(
        GpioDesc::fwnode_get_index(&consumer, Some(c"reset"), 0, GpiodFlags::Asis, c"reset").err(),
        Some(EPROBE_DEFER)
    );

    let _pins = pinctrl::register(
        &chip_node,
        PinctrlDesc {
            name: CString::try_from_str("gpio-test-pins").unwrap(),
            pins: &PINS,
            functions: &FUNCTIONS,
            strict: true,
            dt_map_type: MapType::ConfigsGroup,
            custom_params: &[],
        },
        Arc::new(Pins),
    )
    .unwrap();
    let chip = add(
        GpioChip {
            label: CString::try_from_str("gpio-test").unwrap(),
            ngpio: 8,
            node: chip_node.clone(),
            invalid: rust_alloc::vec![7],
        },
        Arc::new(Chip {
            levels: SpinLock::__new([false; 8]),
            out: SpinLock::__new([false; 8]),
        }),
    )
    .unwrap();
    let gdev = chip.device();
    // Reserved by the device tree (2 and 3) and by the driver (7).
    let valid: Vec<bool> = (0..8).map(|line| gdev.line_is_valid(line)).collect();
    assert_eq!(valid, [true, true, false, false, true, true, true, false]);

    // Levels can be read without requesting a line (its pin is not made
    // a GPIO), but never those of reserved lines.
    assert_eq!(gdev.get_raw_value(6), Ok(false));
    assert_eq!(gdev.get_raw_value(2), Err(EINVAL));
    assert_eq!(gdev.get_raw_value(8), Err(EINVAL));
    assert_eq!(take(), [] as [&str; 0]);

    // An active-low line: logical high is a low level.
    let reset =
        GpioDesc::fwnode_get_index(&consumer, Some(c"reset"), 0, GpiodFlags::OutHigh, c"reset")
            .unwrap();
    assert_eq!(take(), ["pin 1 gpio", "out 1 0"]);
    reset.set_value(false).unwrap();
    assert_eq!(take(), ["set 1 1"]);
    assert_eq!(reset.get_value(), Ok(false));
    assert_eq!(gdev.get_raw_value(1), Ok(true));
    // A line is requested once.
    assert_eq!(
        GpioDesc::fwnode_get_index(&consumer, Some(c"reset"), 0, GpiodFlags::Asis, c"again").err(),
        Some(EBUSY)
    );
    // A reserved line is never handed out.
    assert_eq!(
        GpioDesc::fwnode_get_index(&consumer, Some(c"enable"), 0, GpiodFlags::Asis, c"enable")
            .err(),
        Some(EINVAL)
    );
    assert_eq!(take(), [] as [&str; 0]);

    // A fixed regulator's line: enable-active-high wins over the flags.
    let fixed = node(c"fixed");
    let enable =
        GpioDesc::fwnode_get_index(&fixed, None, 0, GpiodFlags::OutHigh, c"fixed").unwrap();
    assert!(!enable.is_active_low());
    assert_eq!(take(), ["pin 4 gpio", "out 4 1"]);

    // A line used for an interrupt stays an input.
    let irq =
        GpioDesc::fwnode_get_index(&consumer, Some(c"irq"), 0, GpiodFlags::In, c"irq").unwrap();
    gdev.lock_as_irq(5).unwrap();
    assert_eq!(irq.direction_output(true), Err(EIO));
    gdev.unlock_as_irq(5);
    assert_eq!(take(), ["pin 5 gpio", "in 5"]);

    // Dropping a descriptor frees its line and its pin.
    drop(reset);
    assert_eq!(take(), ["pin 1 free"]);
    let again =
        GpioDesc::fwnode_get_index(&consumer, Some(c"reset"), 0, GpiodFlags::Asis, c"again")
            .unwrap();
    assert!(again.is_active_low());
    assert_eq!(take(), ["pin 1 gpio"]);
}
