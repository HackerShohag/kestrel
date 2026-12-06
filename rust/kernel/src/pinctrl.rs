// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Pin control, Linux's pinctrl subsystem: which function a pin serves
//! (its mux) and how it is configured (bias, drive strength, output
//! level).
//!
//! A pin controller's driver registers its pins, groups and functions
//! with [`PinctrlOps`]. A device's states come from its device tree node
//! (`pinctrl-names`, `pinctrl-0`, ...): each names configuration nodes
//! under a controller, read as Linux's `pinconf_generic_dt_node_to_map`
//! reads them (`pins` or `groups`, `function`, and the generic
//! configuration properties). The platform bus selects a device's
//! `default` state (or `init`, then `default`) before its driver probes,
//! as Linux's `pinctrl_bind_pins`, and the pins stay claimed until it is
//! unbound. A controller's own states (hogs) are selected when it
//! registers.
//!
//! Pins are owned as in Linux: a pin muxed for one device cannot be
//! muxed for another, and a strict controller does not give a pin to a
//! GPIO user and a mux user at once.

use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use crate::device::Device;
use crate::device::property::FwNode;
use crate::error::{EBUSY, EINVAL, ENODEV, ENOTSUPP, EPROBE_DEFER, Result};
use crate::str::{CStr, CString};
use crate::sync::SpinLock;

/// Generic pin configuration, Linux's `pinconf-generic.h`: a
/// configuration is a parameter in the low 8 bits and its argument in the
/// 24 bits above.
pub mod pinconf_generic {
    /// Weakly latch the pin's last driven level.
    pub const PIN_CONFIG_BIAS_BUS_HOLD: u32 = 0;
    /// No bias.
    pub const PIN_CONFIG_BIAS_DISABLE: u32 = 1;
    /// High impedance.
    pub const PIN_CONFIG_BIAS_HIGH_IMPEDANCE: u32 = 2;
    /// Pulled down.
    pub const PIN_CONFIG_BIAS_PULL_DOWN: u32 = 3;
    /// Pulled as the pin's default.
    pub const PIN_CONFIG_BIAS_PULL_PIN_DEFAULT: u32 = 4;
    /// Pulled up.
    pub const PIN_CONFIG_BIAS_PULL_UP: u32 = 5;
    /// Open drain.
    pub const PIN_CONFIG_DRIVE_OPEN_DRAIN: u32 = 6;
    /// Open source.
    pub const PIN_CONFIG_DRIVE_OPEN_SOURCE: u32 = 7;
    /// Push-pull.
    pub const PIN_CONFIG_DRIVE_PUSH_PULL: u32 = 8;
    /// Drive strength in mA.
    pub const PIN_CONFIG_DRIVE_STRENGTH: u32 = 9;
    /// Drive strength in µA.
    pub const PIN_CONFIG_DRIVE_STRENGTH_UA: u32 = 10;
    /// Input debounce time.
    pub const PIN_CONFIG_INPUT_DEBOUNCE: u32 = 11;
    /// Input enabled (1) or disabled (0).
    pub const PIN_CONFIG_INPUT_ENABLE: u32 = 12;
    /// Schmitt trigger.
    pub const PIN_CONFIG_INPUT_SCHMITT: u32 = 13;
    /// Schmitt trigger on (1) or off (0).
    pub const PIN_CONFIG_INPUT_SCHMITT_ENABLE: u32 = 14;
    /// Schmitt trigger threshold.
    pub const PIN_CONFIG_INPUT_SCHMITT_UV: u32 = 15;
    /// Input voltage level.
    pub const PIN_CONFIG_INPUT_VOLTAGE_UV: u32 = 16;
    /// Low power mode.
    pub const PIN_CONFIG_MODE_LOW_POWER: u32 = 17;
    /// PWM mode.
    pub const PIN_CONFIG_MODE_PWM: u32 = 18;
    /// Driven as an output at this level.
    pub const PIN_CONFIG_LEVEL: u32 = 19;
    /// Output enabled (1) or disabled (0).
    pub const PIN_CONFIG_OUTPUT_ENABLE: u32 = 20;
    /// Output impedance.
    pub const PIN_CONFIG_OUTPUT_IMPEDANCE_OHMS: u32 = 21;
    /// Kept across sleep.
    pub const PIN_CONFIG_PERSIST_STATE: u32 = 22;
    /// Power source.
    pub const PIN_CONFIG_POWER_SOURCE: u32 = 23;
    /// Skew delay.
    pub const PIN_CONFIG_SKEW_DELAY: u32 = 24;
    /// Input skew delay.
    pub const PIN_CONFIG_SKEW_DELAY_INPUT_PS: u32 = 25;
    /// Output skew delay.
    pub const PIN_CONFIG_SKEW_DELAY_OUTPUT_PS: u32 = 26;
    /// A sleep state.
    pub const PIN_CONFIG_SLEEP_HARDWARE_STATE: u32 = 27;
    /// Slew rate.
    pub const PIN_CONFIG_SLEW_RATE: u32 = 28;

    /// The last generic parameter; drivers number their own above it.
    pub const PIN_CONFIG_END: u32 = 0x7f;

    /// `pinconf_to_config_packed`.
    pub const fn packed(param: u32, argument: u32) -> u64 {
        ((argument as u64) << 8) | (param as u64 & 0xff)
    }

    /// `pinconf_to_config_param`.
    pub const fn param(config: u64) -> u32 {
        (config & 0xff) as u32
    }

    /// `pinconf_to_config_argument`.
    pub const fn argument(config: u64) -> u32 {
        ((config >> 8) & 0xff_ffff) as u32
    }

    /// The device tree properties and what they set, Linux's `dt_params`:
    /// a property without a value gives the default.
    pub(super) const DT_PARAMS: &[(&str, u32, u32)] = &[
        ("bias-bus-hold", PIN_CONFIG_BIAS_BUS_HOLD, 0),
        ("bias-disable", PIN_CONFIG_BIAS_DISABLE, 0),
        ("bias-high-impedance", PIN_CONFIG_BIAS_HIGH_IMPEDANCE, 0),
        ("bias-pull-up", PIN_CONFIG_BIAS_PULL_UP, 1),
        ("bias-pull-pin-default", PIN_CONFIG_BIAS_PULL_PIN_DEFAULT, 1),
        ("bias-pull-down", PIN_CONFIG_BIAS_PULL_DOWN, 1),
        ("drive-open-drain", PIN_CONFIG_DRIVE_OPEN_DRAIN, 0),
        ("drive-open-source", PIN_CONFIG_DRIVE_OPEN_SOURCE, 0),
        ("drive-push-pull", PIN_CONFIG_DRIVE_PUSH_PULL, 0),
        ("drive-strength", PIN_CONFIG_DRIVE_STRENGTH, 0),
        ("drive-strength-microamp", PIN_CONFIG_DRIVE_STRENGTH_UA, 0),
        ("input-debounce", PIN_CONFIG_INPUT_DEBOUNCE, 0),
        ("input-disable", PIN_CONFIG_INPUT_ENABLE, 0),
        ("input-enable", PIN_CONFIG_INPUT_ENABLE, 1),
        ("input-schmitt", PIN_CONFIG_INPUT_SCHMITT, 0),
        ("input-schmitt-disable", PIN_CONFIG_INPUT_SCHMITT_ENABLE, 0),
        ("input-schmitt-enable", PIN_CONFIG_INPUT_SCHMITT_ENABLE, 1),
        ("input-schmitt-microvolts", PIN_CONFIG_INPUT_SCHMITT_UV, 0),
        ("low-power-disable", PIN_CONFIG_MODE_LOW_POWER, 0),
        ("low-power-enable", PIN_CONFIG_MODE_LOW_POWER, 1),
        ("output-disable", PIN_CONFIG_OUTPUT_ENABLE, 0),
        ("output-enable", PIN_CONFIG_OUTPUT_ENABLE, 1),
        ("output-high", PIN_CONFIG_LEVEL, 1),
        ("output-impedance-ohms", PIN_CONFIG_OUTPUT_IMPEDANCE_OHMS, 0),
        ("output-low", PIN_CONFIG_LEVEL, 0),
        ("power-source", PIN_CONFIG_POWER_SOURCE, 0),
        ("sleep-hardware-state", PIN_CONFIG_SLEEP_HARDWARE_STATE, 0),
        ("slew-rate", PIN_CONFIG_SLEW_RATE, 0),
        ("skew-delay", PIN_CONFIG_SKEW_DELAY, 0),
        ("skew-delay-input-ps", PIN_CONFIG_SKEW_DELAY_INPUT_PS, 0),
        ("skew-delay-output-ps", PIN_CONFIG_SKEW_DELAY_OUTPUT_PS, 0),
        (
            "input-threshold-voltage-microvolt",
            PIN_CONFIG_INPUT_VOLTAGE_UV,
            0,
        ),
    ];
}

/// A pin, Linux's `struct pinctrl_pin_desc`.
pub struct PinDesc {
    /// Its number in the controller.
    pub number: u32,
    /// Its name.
    pub name: &'static str,
}

/// A mux function and the groups that can serve it, Linux's
/// `struct pinfunction`.
pub struct PinFunction {
    /// Its name.
    pub name: &'static str,
    /// The groups that can be muxed to it.
    pub groups: &'static [&'static str],
    /// The function is the pins' GPIO function.
    pub is_gpio: bool,
}

/// What a device tree configuration node's `pins` name, Linux's
/// `enum pinctrl_map_type` as `dt_node_to_map` takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapType {
    /// `pins` are pins, `groups` are groups
    /// (`pinconf_generic_dt_node_to_map_all`).
    Invalid,
    /// `pins` and `groups` both name groups
    /// (`pinconf_generic_dt_node_to_map_group`).
    ConfigsGroup,
    /// `pins` and `groups` both name pins
    /// (`pinconf_generic_dt_node_to_map_pin`).
    ConfigsPin,
}

/// A pin controller, Linux's `struct pinctrl_desc` without the ops.
pub struct PinctrlDesc {
    /// Its name.
    pub name: CString,
    /// Its pins.
    pub pins: &'static [PinDesc],
    /// Its mux functions (Linux's generic pinmux functions).
    pub functions: &'static [PinFunction],
    /// A pin is never both muxed and a GPIO.
    pub strict: bool,
    /// How its configuration nodes are read.
    pub dt_map_type: MapType,
    /// Its own configuration properties (name, parameter, default),
    /// read after the generic ones: Linux's `custom_params`.
    pub custom_params: &'static [(&'static str, u32, u32)],
}

/// What a pin controller driver does: Linux's `pinctrl_ops`,
/// `pinmux_ops` and `pinconf_ops` in one. Unimplemented configuration
/// operations return `ENOTSUPP`.
pub trait PinctrlOps: Send + Sync + 'static {
    /// How many groups there are.
    fn get_groups_count(&self) -> usize;
    /// Group `selector`'s name.
    fn get_group_name(&self, selector: usize) -> &str;
    /// Group `selector`'s pins.
    fn get_group_pins(&self, selector: usize) -> &[u32];

    /// Pin `pin` is about to be muxed.
    fn request(&self, _pin: u32) -> Result {
        Ok(())
    }
    /// Pin `pin` is no longer muxed.
    fn free(&self, _pin: u32) {}
    /// Mux group `group` to function `function`.
    fn set_mux(&self, function: usize, group: usize) -> Result;
    /// Make pin `pin` a GPIO for the GPIO subsystem.
    fn gpio_request_enable(&self, _pin: u32) -> Result {
        Ok(())
    }
    /// Pin `pin` is no longer a GPIO.
    fn gpio_disable_free(&self, _pin: u32) {}

    /// Read configuration `config` (a parameter) of pin `pin`.
    fn pin_config_get(&self, _pin: u32, _config: u64) -> Result<u64> {
        Err(ENOTSUPP)
    }
    /// Configure pin `pin`.
    fn pin_config_set(&self, _pin: u32, _configs: &[u64]) -> Result {
        Err(ENOTSUPP)
    }
    /// Read configuration `config` of group `group`.
    fn pin_config_group_get(&self, _group: usize, _config: u64) -> Result<u64> {
        Err(ENOTSUPP)
    }
    /// Configure group `group`.
    fn pin_config_group_set(&self, _group: usize, _configs: &[u64]) -> Result {
        Err(ENOTSUPP)
    }
}

/// Who holds a pin, Linux's fields of `struct pin_desc`.
#[derive(Default)]
struct PinOwner {
    mux_usecount: u32,
    mux_owner: Option<CString>,
    /// The mux setting the pin serves (group, function).
    mux_setting: Option<(usize, usize)>,
    gpio_owner: Option<CString>,
}

/// A registered pin controller, Linux's `struct pinctrl_dev`.
pub(crate) struct PinctrlDev {
    node: FwNode,
    desc: PinctrlDesc,
    ops: Arc<dyn PinctrlOps>,
    owners: SpinLock<Vec<PinOwner>>,
}

/// The registered pin controllers.
static PINCTRL_DEVS: SpinLock<Vec<Arc<PinctrlDev>>> = SpinLock::__new(Vec::new());

/// Serialises state changes, as Linux's `pinctrl_mutex`.
static PINCTRL_MUTEX: crate::sync::Mutex<()> = crate::sync::Mutex::__new(());

fn get_pinctrl_dev_from_of_node(node: &FwNode) -> Option<Arc<PinctrlDev>> {
    PINCTRL_DEVS
        .lock()
        .iter()
        .find(|pctldev| pctldev.node.path() == node.path())
        .cloned()
}

impl PinctrlDev {
    fn pin_index(&self, pin: u32) -> Option<usize> {
        self.desc.pins.iter().position(|desc| desc.number == pin)
    }

    fn pin_by_name(&self, name: &str) -> Option<u32> {
        self.desc
            .pins
            .iter()
            .find(|desc| desc.name == name)
            .map(|desc| desc.number)
    }

    fn group_selector(&self, name: &str) -> Option<usize> {
        (0..self.ops.get_groups_count()).find(|&group| self.ops.get_group_name(group) == name)
    }

    fn function_selector(&self, name: &str) -> Option<usize> {
        self.desc
            .functions
            .iter()
            .position(|function| function.name == name)
    }

    /// `pin_request`: claim `pin` for a mux user (`gpio` false) or a GPIO
    /// user.
    fn pin_request(&self, pin: u32, owner: &CStr, gpio: bool) -> Result {
        let index = self.pin_index(pin).ok_or(EINVAL)?;
        {
            let mut owners = self.owners.lock();
            let desc = &mut owners[index];
            let gpio_ok = desc
                .mux_setting
                .is_none_or(|(_, function)| self.desc.functions[function].is_gpio);
            let strict = self.desc.strict;
            if (!gpio || strict)
                && !gpio_ok
                && desc.mux_usecount > 0
                && desc.mux_owner.as_deref() != Some(owner)
            {
                crate::pr_err!(
                    "{}: pin {} already requested by {:?}; cannot claim for {:?}\n",
                    self.desc.name,
                    pin,
                    desc.mux_owner,
                    owner
                );
                return Err(EBUSY);
            }
            if (gpio || strict) && !gpio_ok && desc.gpio_owner.is_some() {
                crate::pr_err!(
                    "{}: pin {} already requested by {:?}; cannot claim for {:?}\n",
                    self.desc.name,
                    pin,
                    desc.gpio_owner,
                    owner
                );
                return Err(EBUSY);
            }
            if gpio {
                desc.gpio_owner = Some(crate::str::CStrExt::to_cstring(owner)?);
            } else {
                desc.mux_usecount += 1;
                if desc.mux_usecount > 1 {
                    return Ok(());
                }
                desc.mux_owner = Some(crate::str::CStrExt::to_cstring(owner)?);
            }
        }
        let status = if gpio {
            self.ops.gpio_request_enable(pin)
        } else {
            self.ops.request(pin)
        };
        if status.is_err() {
            let mut owners = self.owners.lock();
            let desc = &mut owners[index];
            if gpio {
                desc.gpio_owner = None;
            } else {
                desc.mux_usecount -= 1;
                if desc.mux_usecount == 0 {
                    desc.mux_owner = None;
                }
            }
        }
        status
    }

    /// `pin_free`.
    fn pin_free(&self, pin: u32, gpio: bool) {
        let Some(index) = self.pin_index(pin) else {
            return;
        };
        {
            let mut owners = self.owners.lock();
            let desc = &mut owners[index];
            if gpio {
                desc.gpio_owner = None;
            } else {
                if desc.mux_usecount == 0 {
                    return;
                }
                desc.mux_usecount -= 1;
                if desc.mux_usecount > 0 {
                    return;
                }
                desc.mux_owner = None;
                desc.mux_setting = None;
            }
        }
        if gpio {
            self.ops.gpio_disable_free(pin);
        } else {
            self.ops.free(pin);
        }
    }

    /// `pinmux_enable_setting`.
    fn enable_mux(&self, group: usize, function: usize, owner: &CStr) -> Result {
        let pins: Vec<u32> = self.ops.get_group_pins(group).to_vec();
        for (taken, &pin) in pins.iter().enumerate() {
            if let Err(error) = self.pin_request(pin, owner, false) {
                for &pin in &pins[..taken] {
                    self.pin_free(pin, false);
                }
                return Err(error);
            }
        }
        {
            let mut owners = self.owners.lock();
            for &pin in &pins {
                if let Some(index) = self.pin_index(pin) {
                    owners[index].mux_setting = Some((group, function));
                }
            }
        }
        self.ops.set_mux(function, group).inspect_err(|_| {
            for &pin in &pins {
                self.pin_free(pin, false);
            }
        })
    }

    /// `pinmux_disable_setting`: free the pins that still serve this
    /// setting.
    fn disable_mux(&self, group: usize, function: usize) {
        for &pin in self.ops.get_group_pins(group).to_vec().iter() {
            let serves = self.pin_index(pin).is_some_and(|index| {
                self.owners.lock()[index].mux_setting == Some((group, function))
            });
            if serves {
                self.pin_free(pin, false);
            }
        }
    }
}

/// What one setting of a state does, Linux's `struct pinctrl_setting`.
enum Setting {
    Mux {
        pctldev: Arc<PinctrlDev>,
        group: usize,
        function: usize,
    },
    ConfigsPin {
        pctldev: Arc<PinctrlDev>,
        pin: u32,
        configs: Vec<u64>,
    },
    ConfigsGroup {
        pctldev: Arc<PinctrlDev>,
        group: usize,
        configs: Vec<u64>,
    },
}

/// A named state, Linux's `struct pinctrl_state`.
struct State {
    name: CString,
    settings: Vec<Setting>,
}

/// A state of a [`Pinctrl`], by position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PinctrlState(usize);

/// A device's pin states, Linux's `struct pinctrl`. Dropping it frees the
/// pins its current state muxed.
pub struct Pinctrl {
    owner: CString,
    states: Vec<State>,
    current: SpinLock<Option<usize>>,
}

/// A string list property.
fn string_list(node: &FwNode, name: &str) -> Option<Vec<&'static str>> {
    let value = node.node().property(name)?;
    Some(
        value
            .split(|&byte| byte == 0)
            .filter(|entry| !entry.is_empty())
            .filter_map(|entry| core::str::from_utf8(entry).ok())
            .collect(),
    )
}

/// `pinconf_generic_parse_dt_config`: the generic properties, then the
/// controller's own.
fn parse_dt_config(node: &FwNode, custom: &[(&'static str, u32, u32)]) -> Vec<u64> {
    let mut configs = Vec::new();
    for &(property, param, default) in pinconf_generic::DT_PARAMS.iter().chain(custom) {
        let Some(value) = node.node().property(property) else {
            continue;
        };
        let argument = match value {
            [a, b, c, d, ..] => u32::from_be_bytes([*a, *b, *c, *d]),
            _ => default,
        };
        configs.push(pinconf_generic::packed(param, argument));
    }
    configs
}

/// `pinconf_generic_dt_subnode_to_map` turned into settings.
fn subnode_to_settings(
    pctldev: &Arc<PinctrlDev>,
    node: &FwNode,
    settings: &mut Vec<Setting>,
) -> Result {
    let mut map_type = pctldev.desc.dt_map_type;
    let targets = match string_list(node, "pins") {
        Some(pins) => {
            if map_type == MapType::Invalid {
                map_type = MapType::ConfigsPin;
            }
            pins
        }
        None => match string_list(node, "groups") {
            Some(groups) => {
                if map_type == MapType::Invalid {
                    map_type = MapType::ConfigsGroup;
                }
                groups
            }
            // Skip this node; may contain config child nodes.
            None => return Ok(()),
        },
    };
    let function = node.node().string("function");
    let configs = parse_dt_config(node, pctldev.desc.custom_params);
    for target in targets {
        if let Some(function) = function {
            // `pinmux_map_to_setting`.
            let function_selector = pctldev.function_selector(function).ok_or_else(|| {
                crate::pr_err!("{}: invalid function {}\n", pctldev.desc.name, function);
                EINVAL
            })?;
            let groups = pctldev.desc.functions[function_selector].groups;
            if !groups.contains(&target) {
                crate::pr_err!(
                    "{}: invalid group \"{}\" for function \"{}\"\n",
                    pctldev.desc.name,
                    target,
                    function
                );
                return Err(EINVAL);
            }
            let group = pctldev.group_selector(target).ok_or(EINVAL)?;
            settings.push(Setting::Mux {
                pctldev: pctldev.clone(),
                group,
                function: function_selector,
            });
        }
        if !configs.is_empty() {
            settings.push(match map_type {
                MapType::ConfigsPin => Setting::ConfigsPin {
                    pctldev: pctldev.clone(),
                    pin: pctldev.pin_by_name(target).ok_or(EINVAL)?,
                    configs: configs.clone(),
                },
                _ => Setting::ConfigsGroup {
                    pctldev: pctldev.clone(),
                    group: pctldev.group_selector(target).ok_or(EINVAL)?,
                    configs: configs.clone(),
                },
            });
        }
    }
    Ok(())
}

/// What a configuration node is to the device that names it.
enum Config {
    /// Settings of a registered controller.
    Settings(Vec<Setting>),
    /// A node under the device itself: a hog, applied when the device (a
    /// controller) registers.
    Hog,
}

/// `dt_to_map_one_config`: find the controller containing `config` and
/// read its settings. `EPROBE_DEFER` while the controller is not
/// registered (as Linux with modules).
fn dt_to_map_one_config(
    dev_node: &FwNode,
    config: &FwNode,
    hog: Option<&Arc<PinctrlDev>>,
) -> Result<Config> {
    let mut at = config.clone();
    let pctldev = loop {
        let Some(parent) = at.parent() else {
            return Err(EPROBE_DEFER);
        };
        if parent.path() == "/" {
            return Err(EPROBE_DEFER);
        }
        if let Some(hog) = hog
            && parent.path() == dev_node.path()
        {
            break hog.clone();
        }
        if let Some(pctldev) = get_pinctrl_dev_from_of_node(&parent) {
            break pctldev;
        }
        // Do not defer probing of hogs (circular loop).
        if parent.path() == dev_node.path() {
            return Ok(Config::Hog);
        }
        at = parent;
    };
    // `pinconf_generic_dt_node_to_map`: the node, then its children.
    let mut settings = Vec::new();
    subnode_to_settings(&pctldev, config, &mut settings)?;
    for child in config.children().filter(|child| child.is_available()) {
        subnode_to_settings(&pctldev, &child, &mut settings)?;
    }
    Ok(Config::Settings(settings))
}

impl Pinctrl {
    /// The pin states of node `node` (Linux's `pinctrl_get` with
    /// `pinctrl_dt_to_map`). `ENODEV` if it has none. `hog` is the
    /// controller being registered for its own states.
    fn of_get(node: &FwNode, hog: Option<&Arc<PinctrlDev>>) -> Result<Pinctrl> {
        let names = string_list(node, "pinctrl-names").unwrap_or_default();
        let mut states = Vec::new();
        for state in 0.. {
            let property = rust_alloc::format!("pinctrl-{state}");
            let Some(phandles) = node.node().property(&property) else {
                break;
            };
            // `pinctrl-names` is optional; a state without one is named
            // by its number.
            let name = match names.get(state) {
                Some(name) => CString::try_from_str(name)?,
                None => CString::try_from_fmt(format_args!("{state}"))?,
            };
            let mut settings = Vec::new();
            for phandle in phandles.as_chunks::<4>().0 {
                let phandle = u32::from_be_bytes([phandle[0], phandle[1], phandle[2], phandle[3]]);
                // A phandle of 0 is a placeholder for no configuration.
                if phandle == 0 {
                    continue;
                }
                let config =
                    crate::device::property::find_phandle(node.tree(), phandle).ok_or(EINVAL)?;
                match dt_to_map_one_config(node, &config, hog)? {
                    Config::Settings(found) => settings.extend(found),
                    Config::Hog => {}
                }
            }
            states.push(State { name, settings });
        }
        if states.is_empty() {
            return Err(ENODEV);
        }
        Ok(Pinctrl {
            owner: CString::try_from_str(node.path())?,
            states,
            current: SpinLock::__new(None),
        })
    }

    /// The pin states of `dev`, Linux's `pinctrl_get`.
    pub fn get(dev: &Device) -> Result<Pinctrl> {
        Pinctrl::of_get(dev.fwnode().ok_or(ENODEV)?, None)
    }

    /// The state called `name`, Linux's `pinctrl_lookup_state`.
    pub fn lookup_state(&self, name: &CStr) -> Result<PinctrlState> {
        self.states
            .iter()
            .position(|state| *state.name == name)
            .map(PinctrlState)
            .ok_or(ENODEV)
    }

    /// Select `state`, Linux's `pinctrl_select_state`: muxes first, then
    /// configurations.
    pub fn select_state(&self, state: PinctrlState) -> Result {
        let _guard = PINCTRL_MUTEX.lock();
        let old = *self.current.lock();
        if old == Some(state.0) {
            return Ok(());
        }
        // Forget the old state's mux ownership; what the new state keeps
        // is claimed again below.
        if let Some(old) = old {
            self.disable_muxes(old);
        }
        *self.current.lock() = None;
        let new = self.states.get(state.0).ok_or(EINVAL)?;
        for (applied, setting) in new.settings.iter().enumerate() {
            if let Setting::Mux {
                pctldev,
                group,
                function,
            } = setting
                && let Err(error) = pctldev.enable_mux(*group, *function, &self.owner)
            {
                for setting in &new.settings[..applied] {
                    if let Setting::Mux {
                        pctldev,
                        group,
                        function,
                    } = setting
                    {
                        pctldev.disable_mux(*group, *function);
                    }
                }
                return Err(error);
            }
        }
        for setting in &new.settings {
            let result = match setting {
                Setting::Mux { .. } => Ok(()),
                Setting::ConfigsPin {
                    pctldev,
                    pin,
                    configs,
                } => pctldev.ops.pin_config_set(*pin, configs),
                Setting::ConfigsGroup {
                    pctldev,
                    group,
                    configs,
                } => pctldev.ops.pin_config_group_set(*group, configs),
            };
            if let Err(error) = result {
                self.disable_muxes(state.0);
                return Err(error);
            }
        }
        *self.current.lock() = Some(state.0);
        Ok(())
    }

    fn disable_muxes(&self, state: usize) {
        for setting in &self.states[state].settings {
            if let Setting::Mux {
                pctldev,
                group,
                function,
            } = setting
            {
                pctldev.disable_mux(*group, *function);
            }
        }
    }
}

impl Drop for Pinctrl {
    fn drop(&mut self) {
        let _guard = PINCTRL_MUTEX.lock();
        if let Some(current) = self.current.lock().take() {
            self.disable_muxes(current);
        }
    }
}

/// A device's pins while its driver is bound, Linux's `dev_pin_info`.
pub(crate) struct DevPinInfo {
    p: Pinctrl,
    init_state: Option<PinctrlState>,
    default_state: Option<PinctrlState>,
}

/// Select a device's initial pin state before its driver probes, Linux's
/// `pinctrl_bind_pins`: `init` if it has one, otherwise `default`. None
/// if the device has no pin states.
pub(crate) fn bind_pins(dev: &Device) -> Result<Option<DevPinInfo>> {
    let Some(node) = dev.fwnode() else {
        return Ok(None);
    };
    let p = match Pinctrl::of_get(node, None) {
        Ok(p) => p,
        Err(error) if error == ENODEV => return Ok(None),
        Err(error) => return Err(error),
    };
    let default_state = p.lookup_state(c"default").ok();
    let init_state = p.lookup_state(c"init").ok();
    let first = init_state.or(default_state);
    if let Some(state) = first {
        p.select_state(state).inspect_err(|error| {
            if *error != EPROBE_DEFER {
                crate::pr_err!(
                    "{}: failed to activate initial pinctrl state: {:?}\n",
                    dev.name(),
                    error
                );
            }
        })?;
    }
    Ok(Some(DevPinInfo {
        p,
        init_state,
        default_state,
    }))
}

/// After a successful probe: from `init` to `default`, Linux's
/// `pinctrl_init_done`.
pub(crate) fn init_done(info: &DevPinInfo) -> Result {
    if let (Some(init), Some(default)) = (info.init_state, info.default_state)
        && *info.p.current.lock() == Some(init.0)
    {
        return info.p.select_state(default);
    }
    Ok(())
}

/// A registered pin controller; removed when dropped.
pub struct Registration {
    pctldev: Arc<PinctrlDev>,
    hogs: Option<Pinctrl>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        drop(self.hogs.take());
        PINCTRL_DEVS
            .lock()
            .retain(|pctldev| !Arc::ptr_eq(pctldev, &self.pctldev));
    }
}

/// Register a pin controller for `node` and select its own `default`
/// state (its hogs), Linux's `devm_pinctrl_register_and_init` and
/// `pinctrl_enable`.
pub fn register(
    node: &FwNode,
    desc: PinctrlDesc,
    ops: Arc<dyn PinctrlOps>,
) -> Result<Registration> {
    let mut owners = Vec::new();
    owners.resize_with(desc.pins.len(), PinOwner::default);
    let pctldev = Arc::new(PinctrlDev {
        node: node.clone(),
        desc,
        ops,
        owners: SpinLock::__new(owners),
    });
    {
        let mut pctldevs = PINCTRL_DEVS.lock();
        if pctldevs
            .iter()
            .any(|other| other.node.path() == node.path())
        {
            return Err(EBUSY);
        }
        pctldevs.push(pctldev.clone());
    }
    let mut registration = Registration {
        pctldev: pctldev.clone(),
        hogs: None,
    };
    match Pinctrl::of_get(node, Some(&pctldev)) {
        Ok(hogs) => {
            if let Ok(state) = hogs.lookup_state(c"default") {
                hogs.select_state(state)?;
            }
            registration.hogs = Some(hogs);
        }
        Err(error) if error == ENODEV => {}
        Err(error) => return Err(error),
    }
    Ok(registration)
}

/// Claim pin `pin` of the controller of `node` as a GPIO, Linux's
/// `pinctrl_gpio_request` through a GPIO range.
pub fn gpio_request(node: &FwNode, pin: u32, owner: &CStr) -> Result {
    let pctldev = get_pinctrl_dev_from_of_node(node).ok_or(EPROBE_DEFER)?;
    let _guard = PINCTRL_MUTEX.lock();
    pctldev.pin_request(pin, owner, true)
}

/// Give back GPIO pin `pin`, Linux's `pinctrl_gpio_free`.
pub fn gpio_free(node: &FwNode, pin: u32) {
    if let Some(pctldev) = get_pinctrl_dev_from_of_node(node) {
        let _guard = PINCTRL_MUTEX.lock();
        pctldev.pin_free(pin, true);
    }
}

/// Read configuration `config` of pin `pin` of the controller of
/// `node`, Linux's `pin_config_get`.
pub fn pin_config_get(node: &FwNode, pin: u32, config: u64) -> Result<u64> {
    let pctldev = get_pinctrl_dev_from_of_node(node).ok_or(ENODEV)?;
    pctldev.ops.pin_config_get(pin, config)
}

#[cfg(test)]
mod tests;
