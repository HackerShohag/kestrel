// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Voltage and current regulators.
//!
//! Consumers use Linux's Rust API (`rust/kernel/regulator.rs`):
//! [`Regulator<Disabled>`] and [`Regulator<Enabled>`] handles,
//! [`Regulator::set_voltage`], [`Regulator::get_voltage`], [`devm_enable`].
//!
//! Linux's Rust crate has no provider API yet; [`driver`] is Kestrel's,
//! shaped like Linux's C one: a driver describes a regulator
//! ([`driver::RegulatorDesc`], `struct regulator_desc`), implements
//! [`driver::RegulatorOps`] (`struct regulator_ops`), reads its
//! constraints from the device tree ([`driver::of_get_regulator_init_data`])
//! and registers it ([`driver::register`], `regulator_register`).
//!
//! The rules between them are Linux's (`drivers/regulator/core.c`), for
//! what drivers and device trees use: machine constraints applied at
//! registration (the voltage brought into range, the initial mode, always-on
//! and boot-on regulators enabled); enable counts, with a regulator's supply
//! enabled while it is; voltage requests of all consumers combined within
//! the constraints; loads summed into an operating mode; supplies found by
//! `<name>-supply` in the regulator's node or its device's node, waited for
//! while they have not registered; an enable GPIO the core drives in place
//! of the driver's operations; a regulator nothing can switch always on
//! when its supply is. A consumer whose device names no supply gets a
//! dummy regulator that is always on, as in Linux with full constraints.
//!
//! Left out: coupled regulators, suspend states, protection limits and
//! their notifications, the voltage drop to the supply, ramp and off-on
//! delays, enable GPIOs shared between regulators, and turning off unused
//! regulators late in boot (they stay as they are).

use core::marker::PhantomData;
use core::sync::atomic::{AtomicU64, Ordering};

use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use crate::device::property::{FwNode, NArgs};
use crate::device::{Bound, Device};
use crate::error::{
    EINVAL, EIO, ENODEV, ENOENT, ENOTRECOVERABLE, ENOTSUPP, EPERM, EPROBE_DEFER, Error as KError,
    Result,
};
use crate::str::{CStr, CString};

use driver::{
    Constraints, REGULATOR_CHANGE_DRMS, REGULATOR_CHANGE_MODE, REGULATOR_CHANGE_STATUS,
    REGULATOR_CHANGE_VOLTAGE, REGULATOR_MODE_FAST, REGULATOR_MODE_IDLE, REGULATOR_MODE_NORMAL,
    REGULATOR_MODE_STANDBY, RegulatorDesc, RegulatorOps,
};

/// The regulator provider API.
pub mod driver {
    use rust_alloc::sync::Arc;

    use super::Rdev;
    use crate::device::property::FwNode;
    use crate::error::{EINVAL, ENOTSUPP, Result};
    use crate::str::CString;

    /// The regulator may change its voltage.
    pub const REGULATOR_CHANGE_VOLTAGE: u32 = 0x1;
    /// The regulator may change its current limit.
    pub const REGULATOR_CHANGE_CURRENT: u32 = 0x2;
    /// The regulator may change its mode.
    pub const REGULATOR_CHANGE_MODE: u32 = 0x4;
    /// The regulator may be turned on and off.
    pub const REGULATOR_CHANGE_STATUS: u32 = 0x8;
    /// The regulator's mode may follow its load.
    pub const REGULATOR_CHANGE_DRMS: u32 = 0x10;
    /// The regulator may be bypassed.
    pub const REGULATOR_CHANGE_BYPASS: u32 = 0x20;

    /// No mode.
    pub const REGULATOR_MODE_INVALID: u32 = 0x0;
    /// The most power-hungry mode, for fast load changes.
    pub const REGULATOR_MODE_FAST: u32 = 0x1;
    /// The usual mode.
    pub const REGULATOR_MODE_NORMAL: u32 = 0x2;
    /// An efficient mode for light loads.
    pub const REGULATOR_MODE_IDLE: u32 = 0x4;
    /// The most efficient mode, for the lightest loads.
    pub const REGULATOR_MODE_STANDBY: u32 = 0x8;

    /// A range of voltages, one per selector, Linux's `struct linear_range`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct LinearRange {
        /// The voltage of the first selector, in microvolts.
        pub min: u32,
        /// The first selector.
        pub min_sel: u32,
        /// The last selector.
        pub max_sel: u32,
        /// The voltage step between selectors, in microvolts.
        pub step: u32,
    }

    /// Linux's `REGULATOR_LINEAR_RANGE`.
    pub const fn regulator_linear_range(
        min_uv: u32,
        min_sel: u32,
        max_sel: u32,
        step_uv: u32,
    ) -> LinearRange {
        LinearRange {
            min: min_uv,
            min_sel,
            max_sel,
            step: step_uv,
        }
    }

    /// What a regulator is, Linux's `struct regulator_desc`, without the
    /// ops (given with it to [`register`]).
    #[derive(Clone)]
    pub struct RegulatorDesc {
        /// Its name, when the constraints give none.
        pub name: CString,
        /// The name of its supply: the regulator in `<name>-supply`.
        pub supply_name: Option<CString>,
        /// How many voltage selectors it has.
        pub n_voltages: u32,
        /// Its voltages by selector.
        pub linear_ranges: &'static [LinearRange],
        /// Its voltage, for a regulator of one voltage without ranges.
        pub fixed_uv: u32,
        /// Turns a device tree mode (`regulator-initial-mode`) into a
        /// `REGULATOR_MODE_*`.
        pub of_map_mode: Option<fn(u32) -> u32>,
        /// Microseconds it takes to come up once enabled.
        pub enable_time: u32,
    }

    impl RegulatorDesc {
        /// A description with only a name.
        pub fn new(name: CString) -> RegulatorDesc {
            RegulatorDesc {
                name,
                supply_name: None,
                n_voltages: 0,
                linear_ranges: &[],
                fixed_uv: 0,
                of_map_mode: None,
                enable_time: 0,
            }
        }

        /// The voltage of `selector` by the linear ranges, Linux's
        /// `regulator_list_voltage_linear_range`.
        pub fn list_voltage_linear_range(&self, selector: u32) -> Result<i32> {
            if self.linear_ranges.is_empty() {
                return Err(EINVAL);
            }
            for range in self.linear_ranges {
                if (range.min_sel..=range.max_sel).contains(&selector) {
                    let uv = u64::from(range.min)
                        + u64::from(selector - range.min_sel) * u64::from(range.step);
                    return i32::try_from(uv).map_err(|_| EINVAL);
                }
            }
            Err(EINVAL)
        }

        /// The lowest selector whose voltage is in `min_uv..=max_uv`,
        /// Linux's `regulator_map_voltage_linear_range`.
        pub fn map_voltage_linear_range(&self, min_uv: i32, max_uv: i32) -> Result<u32> {
            if self.linear_ranges.is_empty() {
                return Err(EINVAL);
            }
            let min_uv = min_uv.max(0) as u64;
            for range in self.linear_ranges {
                let top = u64::from(range.min)
                    + u64::from(range.max_sel - range.min_sel) * u64::from(range.step);
                if top < min_uv {
                    continue;
                }
                let selector = if min_uv <= u64::from(range.min) {
                    range.min_sel
                } else if range.step == 0 {
                    continue;
                } else {
                    let steps = (min_uv - u64::from(range.min)).div_ceil(u64::from(range.step));
                    range.min_sel + steps as u32
                };
                if selector > range.max_sel {
                    continue;
                }
                let uv = self.list_voltage_linear_range(selector)?;
                if uv <= max_uv {
                    return Ok(selector);
                }
            }
            Err(EINVAL)
        }
    }

    /// What a regulator driver does, Linux's `struct regulator_ops`. An
    /// operation a regulator does not have returns `ENOTSUPP` (the
    /// default), which the core takes as Linux takes a missing function
    /// pointer.
    pub trait RegulatorOps: Send + Sync + 'static {
        /// Whether it has an [`enable`](Self::enable) operation at all.
        /// False for a regulator nothing can switch (Linux's NULL
        /// `ops->enable`): unless it has an enable GPIO, it is always on
        /// when its supply is, or when it has none.
        fn has_enable(&self) -> bool {
            true
        }
        /// Turn it on.
        fn enable(&self) -> Result {
            Err(ENOTSUPP)
        }
        /// Turn it off.
        fn disable(&self) -> Result {
            Err(ENOTSUPP)
        }
        /// Whether it is on. `EINVAL` means "not known yet", as in Linux.
        fn is_enabled(&self) -> Result<bool> {
            Err(ENOTSUPP)
        }
        /// Set the voltage of `selector`.
        fn set_voltage_sel(&self, selector: u32) -> Result {
            let _ = selector;
            Err(ENOTSUPP)
        }
        /// The current voltage selector; `ENOTRECOVERABLE` if it cannot
        /// be known until one is set.
        fn get_voltage_sel(&self) -> Result<u32> {
            Err(ENOTSUPP)
        }
        /// The voltage of `selector`; by default from the description's
        /// linear ranges or fixed voltage.
        fn list_voltage(&self, desc: &RegulatorDesc, selector: u32) -> Result<i32> {
            if !desc.linear_ranges.is_empty() {
                return desc.list_voltage_linear_range(selector);
            }
            if desc.fixed_uv != 0 && selector == 0 {
                return i32::try_from(desc.fixed_uv).map_err(|_| EINVAL);
            }
            Err(ENOTSUPP)
        }
        /// The current voltage, for regulators without selectors.
        fn get_voltage(&self) -> Result<i32> {
            Err(ENOTSUPP)
        }
        /// Set a voltage in `min_uv..=max_uv`, for regulators without
        /// selectors.
        fn set_voltage(&self, min_uv: i32, max_uv: i32) -> Result {
            let _ = (min_uv, max_uv);
            Err(ENOTSUPP)
        }
        /// Set the operating mode (`REGULATOR_MODE_*`).
        fn set_mode(&self, mode: u32) -> Result {
            let _ = mode;
            Err(ENOTSUPP)
        }
        /// The operating mode.
        fn get_mode(&self) -> Result<u32> {
            Err(ENOTSUPP)
        }
        /// The mode that suits a load of `load_ua`.
        fn get_optimum_mode(&self, input_uv: i32, output_uv: i32, load_ua: i32) -> Result<u32> {
            let _ = (input_uv, output_uv, load_ua);
            Err(ENOTSUPP)
        }
        /// Tell the regulator its load.
        fn set_load(&self, load_ua: i32) -> Result {
            let _ = load_ua;
            Err(ENOTSUPP)
        }
        /// Pass the supply through, or stop.
        fn set_bypass(&self, enable: bool) -> Result {
            let _ = enable;
            Err(ENOTSUPP)
        }
        /// Whether the supply is passed through.
        fn get_bypass(&self) -> Result<bool> {
            Err(ENOTSUPP)
        }
    }

    /// A regulator's constraints, Linux's `struct regulation_constraints`.
    #[derive(Clone, Debug, Default)]
    pub struct Constraints {
        /// `regulator-name`.
        pub name: Option<CString>,
        pub min_uv: i32,
        pub max_uv: i32,
        pub uv_offset: i32,
        pub min_ua: i32,
        pub max_ua: i32,
        /// The `REGULATOR_MODE_*` it may be put in.
        pub valid_modes_mask: u32,
        /// The `REGULATOR_CHANGE_*` allowed.
        pub valid_ops_mask: u32,
        pub always_on: bool,
        pub boot_on: bool,
        /// Bring the voltage into `min_uv..=max_uv` at registration.
        pub apply_uv: bool,
        pub initial_mode: u32,
        pub system_load: i32,
        /// `regulator-enable-ramp-delay`, microseconds.
        pub enable_time: u32,
    }

    /// Read a regulator's constraints from its node, Linux's
    /// `of_get_regulator_init_data` (its `of_get_regulation_constraints`).
    pub fn of_get_regulator_init_data(node: &FwNode, desc: &RegulatorDesc) -> Constraints {
        let u32_of = |name: &crate::str::CStr| node.property_read::<u32>(name).optional();
        let mut c = Constraints {
            name: node.property_read::<CString>(c"regulator-name").optional(),
            ..Constraints::default()
        };
        if let Some(uv) = u32_of(c"regulator-min-microvolt") {
            c.min_uv = uv as i32;
        }
        if let Some(uv) = u32_of(c"regulator-max-microvolt") {
            c.max_uv = uv as i32;
        }
        // Voltage change possible?
        if c.min_uv != c.max_uv {
            c.valid_ops_mask |= REGULATOR_CHANGE_VOLTAGE;
        }
        // Do we have a voltage range, if so try to apply it?
        if c.min_uv != 0 && c.max_uv != 0 {
            c.apply_uv = true;
        }
        if let Some(uv) = u32_of(c"regulator-microvolt-offset") {
            c.uv_offset = uv as i32;
        }
        if let Some(ua) = u32_of(c"regulator-min-microamp") {
            c.min_ua = ua as i32;
        }
        if let Some(ua) = u32_of(c"regulator-max-microamp") {
            c.max_ua = ua as i32;
        }
        if c.min_ua != c.max_ua {
            c.valid_ops_mask |= REGULATOR_CHANGE_CURRENT;
        }
        c.boot_on = node.property_read_bool(c"regulator-boot-on");
        c.always_on = node.property_read_bool(c"regulator-always-on");
        // Status change should be possible.
        if !c.always_on {
            c.valid_ops_mask |= REGULATOR_CHANGE_STATUS;
        }
        if node.property_read_bool(c"regulator-allow-bypass") {
            c.valid_ops_mask |= REGULATOR_CHANGE_BYPASS;
        }
        if node.property_read_bool(c"regulator-allow-set-load") {
            c.valid_ops_mask |= REGULATOR_CHANGE_DRMS;
        }
        if let Some(us) = u32_of(c"regulator-enable-ramp-delay") {
            c.enable_time = us;
        }
        if let Some(mode) = u32_of(c"regulator-initial-mode") {
            match desc.of_map_mode {
                Some(map) => {
                    let mode = map(mode);
                    if mode == REGULATOR_MODE_INVALID {
                        crate::pr_err!("{}: invalid mode {}\n", node.display_name(), mode);
                    } else {
                        c.initial_mode = mode;
                    }
                }
                None => crate::pr_warn!(
                    "{}: mapping for mode {} not defined\n",
                    node.display_name(),
                    mode
                ),
            }
        }
        if let Ok(count) = node.property_count_elem::<u32>(c"regulator-allowed-modes") {
            match (
                desc.of_map_mode,
                node.property_read_array_vec::<u32>(c"regulator-allowed-modes", count)
                    .ok()
                    .and_then(|modes| modes.optional()),
            ) {
                (Some(map), Some(modes)) => {
                    for &value in modes.iter() {
                        let mode = map(value);
                        if mode == REGULATOR_MODE_INVALID {
                            crate::pr_err!(
                                "{}: invalid regulator-allowed-modes element {}\n",
                                node.display_name(),
                                value
                            );
                        } else {
                            c.valid_modes_mask |= mode;
                        }
                    }
                    if c.valid_modes_mask != 0 {
                        c.valid_ops_mask |= REGULATOR_CHANGE_MODE;
                    }
                }
                (None, _) => {
                    crate::pr_warn!("{}: mode mapping not defined\n", node.display_name())
                }
                _ => {}
            }
        }
        if let Some(ua) = u32_of(c"regulator-system-load") {
            c.system_load = ua as i32;
        }
        c
    }

    /// Where a regulator is: Linux's `struct regulator_config`.
    pub struct RegulatorConfig {
        /// The regulator's own node.
        pub node: Option<FwNode>,
        /// The node of the device that registers it, where its supply is
        /// looked for when its own node does not name it.
        pub dev_node: Option<FwNode>,
        /// Its constraints (Linux's `init_data`).
        pub constraints: Constraints,
        /// The GPIO that switches it, which the core then drives instead
        /// of the enable and disable operations (Linux's `ena_gpiod`).
        pub ena_gpiod: Option<crate::gpio::consumer::GpioDesc>,
    }

    /// A registered regulator; unregistered when dropped.
    pub struct Registration(pub(super) Arc<Rdev>);

    impl Registration {
        /// The regulator's name.
        pub fn name(&self) -> &crate::str::CStr {
            &self.0.name
        }
    }

    impl Drop for Registration {
        fn drop(&mut self) {
            super::unregister(&self.0);
        }
    }

    /// Register a regulator, Linux's `regulator_register`: its machine
    /// constraints are applied now, or as soon as its supply comes, if
    /// they need the supply.
    pub fn register(
        desc: RegulatorDesc,
        ops: Arc<dyn RegulatorOps>,
        config: RegulatorConfig,
    ) -> Result<Registration> {
        super::register(desc, ops, config).map(Registration)
    }
}

/// One consumer of a regulator: what it asked for.
struct ConsumerState {
    id: u64,
    min_uv: i32,
    max_uv: i32,
    load_ua: i32,
    enable_count: u32,
}

/// What changes in a regulator; only touched with [`REGULATORS`] held.
struct RdevState {
    use_count: u32,
    /// The supply, once found: a consumer handle on it.
    supply: Option<Arc<Handle>>,
    /// Whether the supply was looked for and found, or found missing.
    supply_resolved: bool,
    /// The constraints still need the supply to be applied.
    constraints_pending: bool,
    consumers: Vec<ConsumerState>,
    registered: bool,
    /// Whether the enable GPIO is driven active (Linux's `ena_gpio_state`).
    ena_gpio_state: bool,
    /// The constraints' always-on, or, for a regulator nothing can switch,
    /// its supply's.
    always_on: bool,
}

/// A regulator, Linux's `struct regulator_dev`.
pub(crate) struct Rdev {
    name: CString,
    desc: RegulatorDesc,
    ops: Arc<dyn RegulatorOps>,
    constraints: Constraints,
    node: Option<FwNode>,
    dev_node: Option<FwNode>,
    /// Whether it is switched by a GPIO (Linux's `ena_pin`).
    has_ena_pin: bool,
    /// That GPIO, until the regulator is unregistered. A mutex, not a spin
    /// lock: the line is set with it held, and a GPIO chip may sleep (one
    /// behind I2C does), as Linux's `gpiod_set_value_cansleep` allows.
    ena_pin: crate::sync::Mutex<Option<crate::gpio::consumer::GpioDesc>>,
    state: crate::sync::SpinLock<RdevState>,
}

/// The registered regulators. Looked up under it; never held while a
/// regulator's operations run.
static LIST: crate::sync::SpinLock<Vec<Arc<Rdev>>> = crate::sync::SpinLock::__new(Vec::new());

/// Serialises every change to regulators, as Linux's regulator locks do.
/// Operations run with it held, so they may sleep but must not call the
/// consumer API.
static REGULATORS: crate::sync::Mutex<()> = crate::sync::Mutex::__new(());

static NEXT_CONSUMER: AtomicU64 = AtomicU64::new(1);

/// A consumer's hold on a regulator, Linux's `struct regulator`.
struct Handle {
    rdev: Arc<Rdev>,
    id: u64,
}

impl Handle {
    fn new(rdev: Arc<Rdev>) -> Handle {
        let id = NEXT_CONSUMER.fetch_add(1, Ordering::Relaxed);
        rdev.state.lock().consumers.push(ConsumerState {
            id,
            min_uv: 0,
            max_uv: 0,
            load_ua: 0,
            enable_count: 0,
        });
        Handle { rdev, id }
    }

    fn with<R>(&self, f: impl FnOnce(&mut ConsumerState) -> R) -> R {
        let mut state = self.rdev.state.lock();
        let consumer = state
            .consumers
            .iter_mut()
            .find(|consumer| consumer.id == self.id)
            .expect("a regulator handle without its consumer entry");
        f(consumer)
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        self.rdev
            .state
            .lock()
            .consumers
            .retain(|consumer| consumer.id != self.id);
    }
}

/// `ENOTSUPP` from an operation: the regulator does not have it.
fn missing<T>(result: &Result<T>) -> bool {
    matches!(result, Err(error) if *error == ENOTSUPP)
}

impl Rdev {
    fn ops_valid(&self, op: u32) -> bool {
        self.constraints.valid_ops_mask & op != 0
    }

    fn always_on(&self) -> bool {
        self.state.lock().always_on
    }

    /// `regulator_ena_gpio_ctrl`, for a pin only this regulator uses.
    fn ena_gpio_ctrl(&self, enable: bool) -> Result {
        match &*self.ena_pin.lock() {
            Some(pin) => pin.set_value(enable),
            None => Err(EINVAL),
        }
    }

    fn enable_time(&self) -> u32 {
        if self.constraints.enable_time != 0 {
            self.constraints.enable_time
        } else {
            self.desc.enable_time
        }
    }

    fn list_voltage(&self, selector: u32) -> Result<i32> {
        if self.desc.n_voltages != 0 && selector >= self.desc.n_voltages {
            return Err(EINVAL);
        }
        self.ops.list_voltage(&self.desc, selector)
    }

    /// `regulator_map_voltage_iterate` or the linear-range mapping.
    fn map_voltage(&self, min_uv: i32, max_uv: i32) -> Result<u32> {
        if !self.desc.linear_ranges.is_empty() {
            return self.desc.map_voltage_linear_range(min_uv, max_uv);
        }
        let mut best: Option<(i32, u32)> = None;
        for selector in 0..self.desc.n_voltages {
            let Ok(uv) = self.list_voltage(selector) else {
                continue;
            };
            if (min_uv..=max_uv).contains(&uv) && best.is_none_or(|(best_uv, _)| uv < best_uv) {
                best = Some((uv, selector));
            }
        }
        best.map(|(_, selector)| selector).ok_or(EINVAL)
    }

    fn supply_rdev(&self) -> Option<Arc<Rdev>> {
        self.state
            .lock()
            .supply
            .as_ref()
            .map(|supply| supply.rdev.clone())
    }

    /// `regulator_get_voltage_rdev`.
    fn get_voltage(&self, depth: u32) -> Result<i32> {
        if depth > 16 {
            return Err(EINVAL);
        }
        if let Ok(true) = self.ops.get_bypass()
            && let Some(supply) = self.supply_rdev()
        {
            return supply.get_voltage(depth + 1);
        }
        let by_selector = self.ops.get_voltage_sel();
        let uv = if !missing(&by_selector) {
            self.list_voltage(by_selector?)?
        } else {
            let direct = self.ops.get_voltage();
            if !missing(&direct) {
                direct?
            } else if let Ok(uv) = self.list_voltage(0) {
                uv
            } else if let Some(supply) = self.supply_rdev() {
                supply.get_voltage(depth + 1)?
            } else if self.desc.supply_name.is_some() && !self.state.lock().supply_resolved {
                return Err(EPROBE_DEFER);
            } else {
                return Err(EINVAL);
            }
        };
        Ok(uv - self.constraints.uv_offset)
    }

    /// `_regulator_do_set_voltage`.
    fn do_set_voltage(&self, min_uv: i32, max_uv: i32) -> Result {
        let min_uv = min_uv + self.constraints.uv_offset;
        let max_uv = max_uv + self.constraints.uv_offset;
        if self.desc.n_voltages > 0 {
            let selector = self.map_voltage(min_uv, max_uv)?;
            let best = self.list_voltage(selector)?;
            if best < min_uv || best > max_uv {
                return Err(EINVAL);
            }
            let result = self.ops.set_voltage_sel(selector);
            if missing(&result) {
                return Err(EINVAL);
            }
            result
        } else {
            let result = self.ops.set_voltage(min_uv, max_uv);
            if missing(&result) {
                return Err(EINVAL);
            }
            result
        }
    }

    /// `_regulator_is_enabled`: a GPIO control always takes precedence; a
    /// regulator that cannot say is taken to be on.
    fn is_enabled(&self) -> Result<bool> {
        if self.has_ena_pin {
            return Ok(self.state.lock().ena_gpio_state);
        }
        let result = self.ops.is_enabled();
        if missing(&result) {
            return Ok(true);
        }
        result
    }

    /// `_regulator_do_enable`.
    fn do_enable(&self) -> Result {
        if self.has_ena_pin {
            if !self.state.lock().ena_gpio_state {
                self.ena_gpio_ctrl(true)?;
                self.state.lock().ena_gpio_state = true;
            }
        } else {
            let result = self.ops.enable();
            if missing(&result) {
                return Err(EINVAL);
            }
            result?;
        }
        let delay = self.enable_time();
        if delay > 0 {
            crate::time::delay::fsleep(crate::time::Delta::from_micros(i64::from(delay)));
        }
        Ok(())
    }

    /// `_regulator_do_disable`.
    fn do_disable(&self) -> Result {
        if self.has_ena_pin {
            if self.state.lock().ena_gpio_state {
                self.ena_gpio_ctrl(false)?;
                self.state.lock().ena_gpio_state = false;
            }
            return Ok(());
        }
        let result = self.ops.disable();
        if missing(&result) {
            return Ok(());
        }
        result
    }

    /// `regulator_mode_constrain`.
    fn mode_constrain(&self, mut mode: u32) -> Result<u32> {
        if ![
            REGULATOR_MODE_FAST,
            REGULATOR_MODE_NORMAL,
            REGULATOR_MODE_IDLE,
            REGULATOR_MODE_STANDBY,
        ]
        .contains(&mode)
        {
            return Err(EINVAL);
        }
        if !self.ops_valid(REGULATOR_CHANGE_MODE) {
            return Err(EPERM);
        }
        // The modes are bitmasks, the most power hungry modes having the
        // lowest values. If the requested mode isn't supported try higher
        // modes.
        while mode != 0 {
            if self.constraints.valid_modes_mask & mode != 0 {
                return Ok(mode);
            }
            mode /= 2;
        }
        Err(EINVAL)
    }

    /// `drms_uA_update`: tell the regulator its consumers' total load, or
    /// put it in the mode that suits it.
    fn drms_update(&self) -> Result {
        if !self.ops_valid(REGULATOR_CHANGE_DRMS) {
            return Ok(());
        }
        let total: i32 = self
            .state
            .lock()
            .consumers
            .iter()
            .filter(|consumer| consumer.enable_count > 0)
            .map(|consumer| consumer.load_ua)
            .sum();
        let result = self.ops.set_load(total);
        if !missing(&result) {
            return result;
        }
        let output_uv = self.get_voltage(0)?;
        let input_uv = match self.supply_rdev() {
            Some(supply) => supply.get_voltage(0).unwrap_or(0),
            None => 0,
        };
        let mode = self.ops.get_optimum_mode(input_uv, output_uv, total);
        if missing(&mode) {
            return Ok(());
        }
        let mode = self.mode_constrain(mode?)?;
        let result = self.ops.set_mode(mode);
        if missing(&result) {
            return Ok(());
        }
        result
    }

    /// `regulator_check_consumers`: the range every consumer accepts.
    fn check_consumers(&self, min_uv: &mut i32, max_uv: &mut i32) -> Result {
        for consumer in &self.state.lock().consumers {
            // Assume consumers that didn't say anything are OK with
            // anything in the constraint range.
            if consumer.min_uv == 0 && consumer.max_uv == 0 {
                continue;
            }
            *max_uv = (*max_uv).min(consumer.max_uv);
            *min_uv = (*min_uv).max(consumer.min_uv);
        }
        if *min_uv > *max_uv {
            return Err(EINVAL);
        }
        Ok(())
    }

    /// `regulator_check_voltage`: clamp a request to the constraints.
    fn check_voltage(&self, min_uv: &mut i32, max_uv: &mut i32) -> Result {
        if !self.ops_valid(REGULATOR_CHANGE_VOLTAGE) {
            return Err(EPERM);
        }
        *max_uv = (*max_uv).min(self.constraints.max_uv);
        *min_uv = (*min_uv).max(self.constraints.min_uv);
        if *min_uv > *max_uv {
            return Err(EINVAL);
        }
        Ok(())
    }
}

/// `_regulator_enable` for the consumer `handle`.
fn enable_locked(handle: &Handle) -> Result {
    let rdev = &handle.rdev;
    let use_count = rdev.state.lock().use_count;
    if use_count == 0 {
        with_supply(rdev, enable_locked)?;
    }
    let undo_supply = |rdev: &Arc<Rdev>| {
        if use_count == 0 {
            let _ = with_supply(rdev, disable_locked);
        }
    };
    // `_regulator_handle_consumer_enable`: a consumer's load counts
    // from its first enable.
    let load = handle.with(|consumer| {
        consumer.enable_count += 1;
        (consumer.load_ua != 0 && consumer.enable_count == 1).then_some(())
    });
    if load.is_some()
        && let Err(error) = rdev.drms_update()
    {
        handle.with(|consumer| consumer.enable_count -= 1);
        undo_supply(rdev);
        return Err(error);
    }
    if use_count == 0 {
        let on = match rdev.is_enabled() {
            Ok(on) => on,
            Err(error) if error == EINVAL => false,
            Err(error) => {
                handle.with(|consumer| consumer.enable_count -= 1);
                undo_supply(rdev);
                return Err(error);
            }
        };
        if !on {
            let result = if rdev.ops_valid(REGULATOR_CHANGE_STATUS) {
                rdev.do_enable()
            } else {
                Err(EPERM)
            };
            if let Err(error) = result {
                handle.with(|consumer| consumer.enable_count -= 1);
                undo_supply(rdev);
                return Err(error);
            }
        }
    }
    rdev.state.lock().use_count += 1;
    Ok(())
}

/// `_regulator_disable` for the consumer `handle`.
fn disable_locked(handle: &Handle) -> Result {
    let rdev = &handle.rdev;
    if handle.with(|consumer| consumer.enable_count) == 0 {
        return Err(EIO);
    }
    let use_count = rdev.state.lock().use_count;
    if use_count == 0 {
        return Err(EIO);
    }
    // We are the last user: only now turn the regulator off.
    if use_count == 1 && !rdev.always_on() {
        if rdev.ops_valid(REGULATOR_CHANGE_STATUS) {
            rdev.do_disable()?;
        }
        rdev.state.lock().use_count = 0;
    } else if use_count > 1 {
        rdev.state.lock().use_count -= 1;
    }
    // `_regulator_handle_consumer_disable`.
    let load = handle.with(|consumer| {
        consumer.enable_count -= 1;
        consumer.load_ua != 0 && consumer.enable_count == 0
    });
    if load {
        let _ = rdev.drms_update();
    }
    if rdev.state.lock().use_count == 0 {
        let _ = with_supply(rdev, disable_locked);
    }
    Ok(())
}

/// Run `f` on `rdev`'s supply handle, if it has one, without the state's
/// lock.
fn with_supply(rdev: &Arc<Rdev>, f: fn(&Handle) -> Result) -> Result {
    let supply = rdev.state.lock().supply.clone();
    match supply {
        Some(supply) => f(&supply),
        None => Ok(()),
    }
}

/// `regulator_set_voltage_unlocked` for the consumer `handle`.
fn set_voltage_locked(handle: &Handle, mut min_uv: i32, mut max_uv: i32) -> Result {
    let rdev = &handle.rdev;
    let (old_min, old_max) = handle.with(|consumer| (consumer.min_uv, consumer.max_uv));
    // If we're setting the same range as last time the change should be
    // a noop.
    if old_min == min_uv && old_max == max_uv {
        return Ok(());
    }
    // If we're trying to set a range that overlaps the current voltage,
    // return successfully even though the regulator does not support
    // changing the voltage.
    if !rdev.ops_valid(REGULATOR_CHANGE_VOLTAGE)
        && let Ok(current) = rdev.get_voltage(0)
        && (min_uv..=max_uv).contains(&current)
    {
        handle.with(|consumer| {
            consumer.min_uv = min_uv;
            consumer.max_uv = max_uv;
        });
        return Ok(());
    }
    rdev.check_voltage(&mut min_uv, &mut max_uv)?;
    handle.with(|consumer| {
        consumer.min_uv = min_uv;
        consumer.max_uv = max_uv;
    });
    let mut best_min = min_uv;
    let mut best_max = max_uv;
    let result = rdev
        .check_consumers(&mut best_min, &mut best_max)
        .and_then(|()| rdev.do_set_voltage(best_min, best_max));
    if result.is_err() {
        handle.with(|consumer| {
            consumer.min_uv = old_min;
            consumer.max_uv = old_max;
        });
    }
    result
}

/// `set_machine_constraints`.
fn set_machine_constraints(rdev: &Arc<Rdev>) -> Result {
    let c = &rdev.constraints;
    // If there is no mechanism for controlling the regulator then flag it
    // as always_on so we don't end up duplicating checks for this so
    // much. Note that we could control the state of a supply to control
    // the output on a regulator that has no direct control.
    if !rdev.has_ena_pin && !rdev.ops.has_enable() {
        if rdev.desc.supply_name.is_some() && !rdev.state.lock().supply_resolved {
            return Err(EPROBE_DEFER);
        }
        // A supply the device tree does not name is Linux's dummy
        // regulator, which is always on.
        let always_on = rdev.supply_rdev().is_none_or(|supply| supply.always_on());
        rdev.state.lock().always_on = always_on;
    }
    let always_on = rdev.always_on();
    // If we want to enable this regulator, make sure that we know the
    // supplying regulator.
    if (always_on || c.boot_on)
        && rdev.desc.supply_name.is_some()
        && !rdev.state.lock().supply_resolved
    {
        return Err(EPROBE_DEFER);
    }

    if c.apply_uv && c.min_uv != 0 && c.max_uv != 0 {
        let mut current = rdev.get_voltage(0);
        if current == Err(ENOTRECOVERABLE) {
            // This regulator can't be read and must be initialized.
            crate::pr_info!("{}: Setting {}-{}uV\n", rdev.name, c.min_uv, c.max_uv);
            rdev.do_set_voltage(c.min_uv, c.max_uv)?;
            current = rdev.get_voltage(0);
        }
        let current = current.inspect_err(|error| {
            if *error != EPROBE_DEFER {
                crate::pr_err!(
                    "{}: failed to get the current voltage: {:?}\n",
                    rdev.name,
                    error
                );
            }
        })?;
        let target = if current < c.min_uv {
            c.min_uv
        } else if current > c.max_uv {
            c.max_uv
        } else {
            current
        };
        if target != current {
            crate::pr_info!(
                "{}: Bringing {}uV into {}-{}uV\n",
                rdev.name,
                current,
                target,
                target
            );
            rdev.do_set_voltage(target, target)?;
        }
    }

    if c.initial_mode != 0 {
        let result = rdev.ops.set_mode(c.initial_mode);
        if missing(&result) {
            crate::pr_err!("{}: no set_mode operation\n", rdev.name);
            return Err(EINVAL);
        }
        result.inspect_err(|error| {
            crate::pr_err!("{}: failed to set initial mode: {:?}\n", rdev.name, error)
        })?;
    } else if c.system_load != 0 {
        // We'll only apply the initial system load if an initial mode
        // wasn't specified.
        let _ = rdev.drms_update();
    }

    // If the constraints say the regulator should be on at this point
    // and we have control then make sure it is enabled.
    if always_on || c.boot_on {
        // We have ensured a potential supply has been resolved above.
        let has_supply = rdev.state.lock().supply.is_some();
        if has_supply {
            with_supply(rdev, enable_locked)
                .inspect_err(|_| crate::pr_err!("{}: failed to enable its supply\n", rdev.name))?;
        }
        match rdev.do_enable() {
            Ok(()) => {}
            Err(error) if error == EINVAL => {}
            Err(error) => {
                crate::pr_err!("{}: failed to enable: {:?}\n", rdev.name, error);
                return Err(error);
            }
        }
        if always_on {
            rdev.state.lock().use_count += 1;
        }
    }
    Ok(())
}

/// Find the regulator registered for the node `<supply>-supply` names in
/// `node`: `Ok(None)` if the node names none, `EPROBE_DEFER` if it has not
/// registered yet (`of_regulator_dev_lookup`).
fn of_regulator_dev_lookup(node: &FwNode, supply: &CStr) -> Result<Option<Arc<Rdev>>> {
    let mut name = rust_alloc::vec::Vec::new();
    name.extend_from_slice(supply.to_bytes());
    name.extend_from_slice(b"-supply\0");
    let prop = CStr::from_bytes_with_nul(&name).map_err(|_| EINVAL)?;
    let target = match node.property_get_reference_args(prop, NArgs::N(0), 0) {
        Ok(reference) => reference,
        Err(error) if error == ENOENT => return Ok(None),
        Err(error) => return Err(error),
    };
    let path = target.fwnode().path();
    LIST.lock()
        .iter()
        .find(|rdev| rdev.node.as_ref().is_some_and(|node| node.path() == path))
        .cloned()
        .map(Some)
        .ok_or(EPROBE_DEFER)
}

/// `regulator_resolve_supply`, and the constraints that waited for it.
fn resolve_supply(rdev: &Arc<Rdev>) -> Result {
    let Some(supply_name) = rdev.desc.supply_name.clone() else {
        return Ok(());
    };
    if !rdev.state.lock().supply_resolved {
        let mut found = None;
        if let Some(node) = &rdev.node {
            found = of_regulator_dev_lookup(node, &supply_name)?;
        }
        if found.is_none()
            && let Some(node) = &rdev.dev_node
        {
            found = of_regulator_dev_lookup(node, &supply_name)?;
        }
        if let Some(supply) = &found
            && Arc::ptr_eq(supply, rdev)
        {
            crate::pr_err!(
                "Supply for {} ({}) resolved to itself\n",
                rdev.name,
                supply_name
            );
            return Err(EINVAL);
        }
        // No supply named: Linux gives the dummy regulator.
        let handle = found.map(|supply| Arc::new(Handle::new(supply)));
        let enabled = rdev.state.lock().use_count > 0;
        {
            let mut state = rdev.state.lock();
            state.supply = handle;
            state.supply_resolved = true;
        }
        // The regulator may have been turned on before its supply was
        // known: propagate that now.
        if enabled {
            with_supply(rdev, enable_locked)?;
        }
    }
    if rdev.state.lock().constraints_pending {
        set_machine_constraints(rdev)?;
        rdev.state.lock().constraints_pending = false;
    }
    Ok(())
}

fn register(
    desc: RegulatorDesc,
    ops: Arc<dyn RegulatorOps>,
    config: driver::RegulatorConfig,
) -> Result<Arc<Rdev>> {
    let name = config
        .constraints
        .name
        .clone()
        .unwrap_or_else(|| desc.name.clone());
    let always_on = config.constraints.always_on;
    let rdev = Arc::new(Rdev {
        name,
        desc,
        ops,
        constraints: config.constraints,
        node: config.node,
        dev_node: config.dev_node,
        has_ena_pin: config.ena_gpiod.is_some(),
        ena_pin: crate::sync::Mutex::__new(config.ena_gpiod),
        state: crate::sync::SpinLock::__new(RdevState {
            use_count: 0,
            supply: None,
            supply_resolved: false,
            constraints_pending: false,
            consumers: Vec::new(),
            registered: false,
            ena_gpio_state: false,
            always_on,
        }),
    });
    let _guard = REGULATORS.lock();
    match set_machine_constraints(&rdev) {
        Ok(()) => {}
        Err(error) if error == EPROBE_DEFER => {
            // The supply is needed for the constraints: find it, or wait
            // for it.
            let result = resolve_supply(&rdev).and_then(|()| set_machine_constraints(&rdev));
            match result {
                Ok(()) => {}
                Err(error) if error == EPROBE_DEFER => {
                    rdev.state.lock().constraints_pending = true;
                }
                Err(error) => return Err(error),
            }
        }
        Err(error) => return Err(error),
    }
    rdev.state.lock().registered = true;
    LIST.lock().push(rdev.clone());
    // Try to resolve regulators' supplies since a new one was registered.
    let all: Vec<Arc<Rdev>> = LIST.lock().clone();
    for other in &all {
        match resolve_supply(other) {
            Ok(()) => {}
            Err(error) if error == EPROBE_DEFER => {}
            Err(error) => {
                crate::pr_err!("{}: cannot resolve its supply: {:?}\n", other.name, error)
            }
        }
    }
    Ok(rdev)
}

fn unregister(rdev: &Arc<Rdev>) {
    let _guard = REGULATORS.lock();
    LIST.lock().retain(|other| !Arc::ptr_eq(other, rdev));
    let supply = {
        let mut state = rdev.state.lock();
        state.registered = false;
        state.supply.take()
    };
    // `regulator_ena_gpio_free`: the line stays as it is.
    drop(rdev.ena_pin.lock().take());
    if let Some(supply) = supply {
        while supply.with(|consumer| consumer.enable_count) > 0 {
            if disable_locked(&supply).is_err() {
                break;
            }
        }
    }
}

/// Turn off the regulators that are on but that no consumer uses, Linux's
/// `regulator_init_complete_work_function` (`regulator_ignore_unused`
/// is `ignore`). Linux runs it 30 s after late init, for drivers loaded
/// from user space; when is up to the caller. Device tree machines have
/// full constraints, so Linux does it whenever the constraints allow the
/// status to change; a regulator always on, or that cannot say whether it
/// is on, is left alone. Returns the names of those turned off.
pub fn late_cleanup(ignore: bool) -> Vec<CString> {
    if ignore {
        crate::pr_warn!("regulator: Not disabling unused regulators\n");
        return Vec::new();
    }
    let list = LIST.lock().clone();
    late_cleanup_of(&list)
}

/// `regulator_late_cleanup` for each of `list`.
fn late_cleanup_of(list: &[Arc<Rdev>]) -> Vec<CString> {
    let mut disabled = Vec::new();
    for rdev in list {
        if rdev.always_on() || !rdev.ops_valid(REGULATOR_CHANGE_STATUS) {
            continue;
        }
        let _guard = REGULATORS.lock();
        let in_use = {
            let state = rdev.state.lock();
            !state.registered || state.use_count > 0
        };
        if in_use {
            continue;
        }
        // If reading the status failed, assume that it's off.
        if rdev.is_enabled() != Ok(true) {
            continue;
        }
        // Logged, since this may kill the system if it goes wrong.
        crate::pr_info!("{}: disabling\n", rdev.name);
        match rdev.do_disable() {
            Ok(()) => disabled.push(rdev.name.clone()),
            Err(error) => crate::pr_err!("{}: couldn't disable: {:?}\n", rdev.name, error),
        }
    }
    disabled
}

/// The regulator a device gets when its node names no supply, as Linux's
/// dummy regulator: always on, any voltage.
fn dummy() -> Arc<Rdev> {
    struct Dummy;
    impl RegulatorOps for Dummy {}
    static DUMMY: crate::sync::SpinLock<Option<Arc<Rdev>>> = crate::sync::SpinLock::__new(None);
    let mut dummy = DUMMY.lock();
    dummy
        .get_or_insert_with(|| {
            Arc::new(Rdev {
                name: CString::try_from_str("regulator-dummy").expect("allocating a name"),
                desc: RegulatorDesc::new(
                    CString::try_from_str("regulator-dummy").expect("allocating a name"),
                ),
                ops: Arc::new(Dummy),
                constraints: Constraints {
                    always_on: true,
                    ..Constraints::default()
                },
                node: None,
                dev_node: None,
                has_ena_pin: false,
                ena_pin: crate::sync::Mutex::__new(None),
                state: crate::sync::SpinLock::__new(RdevState {
                    use_count: 1,
                    supply: None,
                    supply_resolved: true,
                    constraints_pending: false,
                    consumers: Vec::new(),
                    registered: true,
                    ena_gpio_state: false,
                    always_on: true,
                }),
            })
        })
        .clone()
}

/// `_regulator_get`: the regulator `dev`'s node names in `<name>-supply`.
fn get_handle(dev: &Device, name: &CStr, optional: bool) -> Result<Handle> {
    let found = match dev.fwnode() {
        Some(node) => of_regulator_dev_lookup(node, name)?,
        None => None,
    };
    match found {
        Some(rdev) => Ok(Handle::new(rdev)),
        None if optional => Err(ENODEV),
        None => {
            crate::dev_warn!(dev, "supply {} not found, using dummy regulator\n", name);
            Ok(Handle::new(dummy()))
        }
    }
}

mod private {
    pub trait Sealed {}

    impl Sealed for super::Enabled {}
    impl Sealed for super::Disabled {}
}

/// A trait representing the different states a [`Regulator`] can be in.
pub trait RegulatorState: private::Sealed + 'static {
    /// Whether the regulator should be disabled when dropped.
    const DISABLE_ON_DROP: bool;
}

/// A state where the [`Regulator`] is known to be enabled.
///
/// The `enable` reference count held by this state is decremented when it
/// is dropped.
pub struct Enabled;

/// A state where this [`Regulator`] handle has not specifically asked for
/// the underlying regulator to be enabled. This means that this reference
/// does not own an `enable` reference count, but the regulator may still be
/// on.
pub struct Disabled;

impl RegulatorState for Enabled {
    const DISABLE_ON_DROP: bool = true;
}

impl RegulatorState for Disabled {
    const DISABLE_ON_DROP: bool = false;
}

/// A trait that abstracts the ability to check if a [`Regulator`] is
/// enabled.
pub trait IsEnabled: RegulatorState {}
impl IsEnabled for Disabled {}

/// An error that can occur when trying to convert a [`Regulator`] between
/// states.
pub struct Error<State: RegulatorState> {
    /// The error that occurred.
    pub error: KError,
    /// The regulator that caused the error, so that the operation may be
    /// retried.
    pub regulator: Regulator<State>,
}

/// Obtains and enables a regulator for a device until its driver is
/// unbound, Linux's `devm_regulator_get_enable()`.
pub fn devm_enable(dev: &Device<Bound>, name: &CStr) -> Result {
    let regulator = Regulator::<Enabled>::get(dev, name)?;
    crate::devres::register::<_, core::convert::Infallible>(
        dev,
        regulator,
        crate::alloc::flags::GFP_KERNEL,
    )
}

/// Same as [`devm_enable`], but without the dummy regulator: nothing
/// happens if the device names no such supply
/// (`devm_regulator_get_enable_optional`).
pub fn devm_enable_optional(dev: &Device<Bound>, name: &CStr) -> Result {
    let handle = match get_handle(dev, name, true) {
        Ok(handle) => handle,
        Err(error) if error == ENODEV => return Ok(()),
        Err(error) => return Err(error),
    };
    let regulator = Regulator::<Disabled> {
        inner: Some(handle),
        _phantom: PhantomData,
    }
    .try_into_enabled()
    .map_err(|error| error.error)?;
    crate::devres::register::<_, core::convert::Infallible>(
        dev,
        regulator,
        crate::alloc::flags::GFP_KERNEL,
    )
}

/// A `struct regulator` abstraction: a consumer's handle on a regulator.
pub struct Regulator<State = Disabled>
where
    State: RegulatorState,
{
    // `None` only while a state change moves the handle out.
    inner: Option<Handle>,
    _phantom: PhantomData<State>,
}

impl<T: RegulatorState> Regulator<T> {
    fn handle(&self) -> &Handle {
        self.inner.as_ref().expect("a regulator without its handle")
    }

    /// Sets the voltage for the regulator.
    ///
    /// This can be used to ensure that the device powers up cleanly.
    pub fn set_voltage(&self, min_voltage: Voltage, max_voltage: Voltage) -> Result {
        let _guard = REGULATORS.lock();
        set_voltage_locked(
            self.handle(),
            min_voltage.as_microvolts(),
            max_voltage.as_microvolts(),
        )
    }

    /// Gets the current voltage of the regulator.
    pub fn get_voltage(&self) -> Result<Voltage> {
        let _guard = REGULATORS.lock();
        self.handle()
            .rdev
            .get_voltage(0)
            .map(Voltage::from_microvolts)
    }

    /// Tells the regulator the load this consumer draws, in microamps
    /// (Linux's C `regulator_set_load`; Linux's Rust crate has none yet).
    pub fn set_load(&self, load_ua: i32) -> Result {
        let _guard = REGULATORS.lock();
        let handle = self.handle();
        let (old, enabled) = handle.with(|consumer| {
            let old = consumer.load_ua;
            consumer.load_ua = load_ua;
            (old, consumer.enable_count > 0)
        });
        if !enabled {
            return Ok(());
        }
        handle.rdev.drms_update().inspect_err(|_| {
            handle.with(|consumer| consumer.load_ua = old);
        })
    }

    fn enable_internal(&self) -> Result {
        let _guard = REGULATORS.lock();
        enable_locked(self.handle())
    }

    fn disable_internal(&self) -> Result {
        let _guard = REGULATORS.lock();
        disable_locked(self.handle())
    }
}

impl Regulator<Disabled> {
    /// Obtains a [`Regulator`] instance from the system.
    pub fn get(dev: &Device, name: &CStr) -> Result<Self> {
        Ok(Regulator {
            inner: Some(get_handle(dev, name, false)?),
            _phantom: PhantomData,
        })
    }

    /// Attempts to convert the regulator to an enabled state.
    pub fn try_into_enabled(mut self) -> Result<Regulator<Enabled>, Error<Disabled>> {
        // We will be transferring the ownership of our handle to the
        // `Regulator<Enabled>`.
        match self.enable_internal() {
            Ok(()) => Ok(Regulator {
                inner: self.inner.take(),
                _phantom: PhantomData,
            }),
            Err(error) => Err(Error {
                error,
                regulator: self,
            }),
        }
    }
}

impl Regulator<Enabled> {
    /// Obtains a [`Regulator`] instance from the system and enables it.
    ///
    /// This is equivalent to calling `regulator_get()` followed by
    /// `regulator_enable()`.
    pub fn get(dev: &Device, name: &CStr) -> Result<Self> {
        Regulator::<Disabled>::get(dev, name)?
            .try_into_enabled()
            .map_err(|error| error.error)
    }

    /// Attempts to convert the regulator to a disabled state.
    pub fn try_into_disabled(mut self) -> Result<Regulator<Disabled>, Error<Enabled>> {
        match self.disable_internal() {
            Ok(()) => Ok(Regulator {
                inner: self.inner.take(),
                _phantom: PhantomData,
            }),
            Err(error) => Err(Error {
                error,
                regulator: self,
            }),
        }
    }
}

impl<T: IsEnabled> Regulator<T> {
    /// Checks if the regulator is enabled.
    pub fn is_enabled(&self) -> bool {
        let _guard = REGULATORS.lock();
        // As Linux's `regulator_is_enabled() != 0`: an error counts as on.
        !matches!(self.handle().rdev.is_enabled(), Ok(false))
    }
}

impl<T: RegulatorState> Drop for Regulator<T> {
    fn drop(&mut self) {
        if self.inner.is_none() {
            return;
        }
        if T::DISABLE_ON_DROP {
            // This is the only way to get a `Regulator<Enabled>`, so we
            // know it holds an enable count.
            let _ = self.disable_internal();
        }
    }
}

/// A voltage.
///
/// This type represents a voltage value in microvolts.
#[repr(transparent)]
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct Voltage(i32);

impl Voltage {
    /// Creates a new `Voltage` from a value in microvolts.
    pub fn from_microvolts(uv: i32) -> Self {
        Self(uv)
    }

    /// Returns the value of the voltage in microvolts as an [`i32`].
    pub fn as_microvolts(self) -> i32 {
        self.0
    }
}

#[cfg(test)]
mod tests;
