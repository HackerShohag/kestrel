// SPDX-License-Identifier: GPL-2.0-only

// Copyright 2005 Phil Blundell
// Copyright 2010, 2011 David Jander <david@protonic.nl>

// Translated from Linux 7.3.5's drivers/input/keyboard/gpio_keys.c
// (GPL-2.0), onto kestrel-rfl.

//! Keys on GPIO lines capable of generating interrupts: each child node
//! of a `gpio-keys` node is a button with its `linux,code`, read from a
//! GPIO line (`gpios`) whose interrupt says it changed, or only an
//! interrupt (pressed when it fires, released a little later).
//!
//! The OnePlus 6's volume keys are such buttons on PMIC GPIOs; QEMU's
//! `virt` machine has its power button on a PL061 line.
//!
//! Differences from Linux: there are no kernel timers or work queues, and
//! interrupt handlers run in tasks of their own, so the software debounce
//! is a sleep in the handler before the line is read, and an
//! interrupt-only button's release is a sleep after its press (interrupts
//! during it press the button again afterwards, where Linux would extend
//! the press). The input core has no `open` callback, so the buttons'
//! state is reported once at probe, as Linux reports it when the device
//! is first opened. There is no sysfs (`disabled_keys`) and no suspend
//! (`wakeup-source`, wake-up interrupts).

use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::device::Core;
use kernel::device::property::FwNode;
use kernel::gpio::consumer::{GpioDesc, GpiodFlags};
use kernel::input::{self, BUS_HOST, EV_ABS, EV_KEY, InputDev, InputDevice, InputId};
use kernel::irq::{self, IrqRequest, IrqReturn, ThreadedHandler, ThreadedRegistration};
use kernel::of;
use kernel::platform;
use kernel::prelude::*;
use kernel::str::CString;
use kernel::sync::SpinLock;
use kernel::time::{Delta, delay};

/// A button as the device tree describes it, `struct gpio_keys_button`.
struct GpioKeysButton {
    node: FwNode,
    code: u32,
    desc: Option<CString>,
    r#type: u32,
    /// What an `EV_ABS` button reports while it is active.
    value: i32,
    can_disable: bool,
    debounce_interval: u32,
    /// Its own interrupt, if its node names one.
    irq: bool,
}

/// What a button's interrupt does, `struct gpio_button_data`.
enum Button {
    /// A line read after the debounce time, on both edges.
    Gpio {
        gpiod: GpioDesc,
        r#type: u16,
        code: u16,
        value: i32,
        software_debounce: u32,
    },
    /// An interrupt that presses the button, released after
    /// `release_delay` ms.
    Irq {
        code: u16,
        release_delay: u32,
        key_pressed: SpinLock<bool>,
    },
}

/// A button's interrupt handler.
struct ButtonIrq {
    input: Arc<InputDevice>,
    button: Button,
}

impl ButtonIrq {
    /// `gpio_keys_gpio_report_event`.
    fn gpio_report_event(&self) {
        let Button::Gpio {
            gpiod,
            r#type,
            code,
            value,
            ..
        } = &self.button
        else {
            return;
        };
        match gpiod.get_value() {
            // An axis button reports its value while active and nothing
            // when inactive: of a slider's positions, one is active.
            Ok(state) if *r#type == EV_ABS => {
                if state {
                    self.input.event(EV_ABS, *code, *value);
                }
            }
            Ok(state) => self.input.event(*r#type, *code, i32::from(state)),
            Err(error) => pr_err!("failed to get gpio state: {:?}\n", error),
        }
    }
}

impl ThreadedHandler for ButtonIrq {
    fn handle_threaded(&self) -> IrqReturn {
        match &self.button {
            // gpio_keys_gpio_isr, then gpio_keys_debounce_event once the
            // debounce time has passed.
            Button::Gpio {
                software_debounce, ..
            } => {
                if *software_debounce != 0 {
                    delay::fsleep(Delta::from_millis(i64::from(*software_debounce)));
                }
                self.gpio_report_event();
                self.input.sync();
            }
            // gpio_keys_irq_isr, then gpio_keys_irq_timer.
            Button::Irq {
                code,
                release_delay,
                key_pressed,
            } => {
                {
                    let mut pressed = key_pressed.lock();
                    if *pressed {
                        return IrqReturn::Handled;
                    }
                    self.input.report_key(*code, 1);
                    self.input.sync();
                    if *release_delay == 0 {
                        self.input.report_key(*code, 0);
                        self.input.sync();
                        return IrqReturn::Handled;
                    }
                    *pressed = true;
                }
                delay::fsleep(Delta::from_millis(i64::from(*release_delay)));
                let mut pressed = key_pressed.lock();
                if *pressed {
                    self.input.report_key(*code, 0);
                    self.input.sync();
                    *pressed = false;
                }
            }
        }
        IrqReturn::Handled
    }
}

/// The buttons of a `gpio-keys` node, `gpio_keys_get_devtree_pdata`.
fn get_devtree_pdata(
    dev: &kernel::device::Device<Core<'_>>,
    node: &FwNode,
) -> Result<(Option<CString>, Vec<GpioKeysButton>)> {
    let mut buttons = Vec::new();
    for child in node.children().filter(|child| child.is_available()) {
        let child = (*child).clone();
        // The button's own interrupt: one called "irq", else the first
        // unless only a wake-up one is named.
        let named = |name: &CStr| {
            child
                .node()
                .property("interrupt-names")
                .is_some_and(|names| {
                    names
                        .split(|&byte| byte == 0)
                        .any(|entry| entry == name.to_bytes())
                })
        };
        let has_interrupts =
            child.property_present(c"interrupts") || child.property_present(c"interrupts-extended");
        let irq = has_interrupts && (named(c"irq") || !named(c"wakeup"));
        let Some(code) = child.property_read::<u32>(c"linux,code").optional() else {
            dev_err!(dev, "Button without keycode\n");
            return Err(EINVAL);
        };
        let desc = match child.node().string("label") {
            Some(label) => Some(CString::try_from_str(label)?),
            None => None,
        };
        buttons.push(GpioKeysButton {
            code,
            desc,
            r#type: child
                .property_read::<u32>(c"linux,input-type")
                .or(u32::from(EV_KEY)),
            value: child.property_read::<u32>(c"linux,input-value").or(0) as i32,
            can_disable: child.property_read_bool(c"linux,can-disable"),
            debounce_interval: child.property_read::<u32>(c"debounce-interval").or(5),
            irq,
            node: child,
        });
    }
    if buttons.is_empty() {
        return Err(ENODEV);
    }
    let name = match node.node().string("label") {
        Some(label) => Some(CString::try_from_str(label)?),
        None => None,
    };
    Ok((name, buttons))
}

/// A bound `gpio-keys` device: the interrupts go before the input device.
pub struct GpioKeys<'bound> {
    _buttons: Vec<ThreadedRegistration<'bound, ButtonIrq>>,
    input: input::Registration,
}

impl GpioKeys<'_> {
    /// The keys' input device.
    pub fn input(&self) -> &Arc<InputDevice> {
        self.input.device()
    }
}

/// What `gpio_keys_setup_key` decides for a button before its interrupt
/// is requested: the handler's part and the interrupt.
fn setup_key<'bound>(
    pdev: &'bound platform::Device<Core<'_>>,
    button: &GpioKeysButton,
    idx: u32,
) -> Result<(Button, IrqRequest<'bound>, irq::Flags)> {
    let dev = pdev.as_ref();
    let desc = button.desc.as_deref().unwrap_or(c"gpio_keys");
    let code = u16::try_from(button.code)
        .ok()
        .filter(|&code| code <= input::KEY_MAX)
        .ok_or(EINVAL)?;
    let gpiod = match GpioDesc::fwnode_get_index(&button.node, None, 0, GpiodFlags::In, desc) {
        Ok(gpiod) => Some(gpiod),
        // GPIO is optional, we may be dealing with purely
        // interrupt-driven setup.
        Err(error) if error == ENOENT => None,
        Err(error) => {
            dev_err!(dev, "failed to get gpio\n");
            return Err(error);
        }
    };
    let own_irq = if button.irq {
        Some(
            IrqRequest::of_irq_get_byname(dev, &button.node, c"irq")
                .or_else(|_| IrqRequest::of_irq_get(dev, &button.node, 0))?,
        )
    } else {
        None
    };
    let mut flags = irq::Flags::TRIGGER_NONE;
    let (state, request) = match gpiod {
        Some(gpiod) => {
            // The lines here have no hardware debounce.
            let software_debounce = button.debounce_interval;
            // If an interrupt was specified, use it instead of the gpio
            // interrupt and use the gpio for reading the state.
            let request = match own_irq {
                Some(request) => request,
                None => {
                    let virq = gpiod.to_irq().inspect_err(|_| {
                        dev_err!(dev, "Unable to get irq number for GPIO\n");
                    })?;
                    IrqRequest::from_virq(dev, virq)
                }
            };
            flags = flags | irq::Flags::TRIGGER_RISING | irq::Flags::TRIGGER_FALLING;
            (
                Button::Gpio {
                    gpiod,
                    r#type: button.r#type as u16,
                    code,
                    value: button.value,
                    software_debounce,
                },
                request,
            )
        }
        None => {
            let request = match own_irq {
                Some(request) => request,
                None => pdev.optional_irq_by_index(idx).inspect_err(|_| {
                    dev_err!(dev, "Unable to determine IRQ# for button #{}", idx);
                })?,
            };
            if button.r#type != u32::from(EV_KEY) {
                dev_err!(dev, "Only EV_KEY allowed for IRQ buttons.\n");
                return Err(EINVAL);
            }
            (
                Button::Irq {
                    code,
                    release_delay: button.debounce_interval,
                    key_pressed: SpinLock::__new(false),
                },
                request,
            )
        }
    };
    // If platform has specified that the button can be disabled, we don't
    // want it to share the interrupt line.
    if !button.can_disable {
        flags = flags | irq::Flags::SHARED;
    }
    Ok((state, request, flags))
}

/// `gpio_keys_probe`.
fn gpio_keys_probe<'bound>(pdev: &'bound platform::Device<Core<'_>>) -> Result<GpioKeys<'bound>> {
    let dev = pdev.as_ref();
    let node = dev.fwnode().ok_or(ENODEV)?;
    let (name, buttons) = get_devtree_pdata(dev, node)?;

    let mut input = InputDev::new();
    match &name {
        Some(name) => input.set_name(name)?,
        None => input.set_name(dev.name())?,
    }
    input.set_phys(c"gpio-keys/input0")?;
    input.set_id(InputId {
        bustype: BUS_HOST,
        vendor: 0x0001,
        product: 0x0001,
        version: 0x0100,
    });

    if node.property_read_bool(c"autorepeat") {
        input.enable_autorepeat();
    }

    let mut setups = Vec::new();
    for (idx, button) in buttons.iter().enumerate() {
        if button.r#type > u32::from(input::EV_MAX) {
            return Err(EINVAL);
        }
        let (state, request, flags) = setup_key(pdev, button, idx as u32)?;
        input.set_capability(button.r#type as u16, button.code as u16);
        setups.push((state, request, flags));
    }

    let input = input.register().inspect_err(|error| {
        dev_err!(dev, "Unable to register input device, error: {:?}\n", error);
    })?;
    let mut registrations = Vec::new();
    for (state, request, flags) in setups {
        let name: &'static CStr = c"gpio_keys";
        let irq = request.irq();
        let registration = ThreadedRegistration::new(
            request,
            flags,
            name,
            ButtonIrq {
                input: input.device().clone(),
                button: state,
            },
        )
        .__pinned_init()
        .inspect_err(|error| {
            dev_err!(dev, "Unable to claim irq {}; error {:?}\n", irq, error);
        })?;
        registrations.push(registration);
    }
    // gpio_keys_open: report the current state of the buttons connected
    // to GPIOs.
    for registration in &registrations {
        registration.handler().gpio_report_event();
    }
    input.device().sync();
    Ok(GpioKeys {
        _buttons: registrations,
        input,
    })
}

kernel::of_device_table!(
    GPIO_KEYS_OF_MATCH,
    (),
    [(of::DeviceId::new(c"gpio-keys"), ())]
);

struct GpioKeysDriver;

impl platform::Driver for GpioKeysDriver {
    type IdInfo = ();
    type Data<'bound> = GpioKeys<'bound>;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&GPIO_KEYS_OF_MATCH);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<GpioKeys<'bound>, Error> + 'bound {
        gpio_keys_probe(pdev)
    }
}

kernel::module_platform_driver! {
    type: GpioKeysDriver,
    name: "gpio-keys",
    authors: ["Phil Blundell <pb@handhelds.org>"],
    description: "Keyboard driver for GPIOs",
    license: "GPL",
}
