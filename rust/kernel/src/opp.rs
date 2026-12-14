// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Operating performance points (OPPs), with the API of Linux's
//! `kernel::opp`: the frequencies a device can run at, with the voltage,
//! performance level and bandwidth each needs, from the device tree's
//! `operating-points-v2` tables or added by a driver; and switching a
//! device to one of them (`dev_pm_opp_set_rate`), which sets its clock
//! and, if it has regulators, their voltage, and votes for the
//! performance state its `required-opps` name in the power domain the bus
//! attached it to.
//!
//! The implementation is Kestrel's own, shaped like Linux's OPP core
//! (`drivers/opp`): devices whose table node has `opp-shared` share one
//! table, a table's static OPPs stay while any device that added them
//! keeps its [`Table`], and dynamic ones while their [`Token`] lives.
//!
//! A required OPP's performance state is its `opp-level`, as Linux's
//! genpd takes it by default; the vote goes to the device's own power
//! domain ([`crate::pm_domain::set_performance_state`]), so only the
//! first `required-opps` entry counts, and a device without a domain
//! votes nowhere.
//!
//! Left out, with what they need: interconnect bandwidth votes (the
//! `opp-peak-kBps` values are kept for [`Table::opp_from_bw`]), required
//! OPPs of devices with several power domains (`required_devs`), the
//! energy model, and `ConfigOps::config_regulators`, whose Linux
//! signature passes C pointers.

use rust_alloc::string::String;
use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use kestrel_core::sync::SpinLock;

use crate::clk::{Clk, Hertz};
use crate::cpumask::{Cpumask, CpumaskVar};
use crate::device::Device;
use crate::device::property::{FwNode, NArgs, PropertyInt};
use crate::error::{EBUSY, EEXIST, EINVAL, ENODEV, ENOENT, ERANGE, Result};
use crate::regulator::{Disabled, Regulator, Voltage};
use crate::str::{CStr, CString};
use crate::sync::Mutex;
use crate::sync::aref::{ARef, AlwaysRefCounted};
use core::ffi::c_ulong;

/// A voltage in microvolts.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct MicroVolt(pub c_ulong);

impl From<MicroVolt> for c_ulong {
    fn from(volt: MicroVolt) -> Self {
        volt.0
    }
}

/// A power in microwatts.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct MicroWatt(pub c_ulong);

impl From<MicroWatt> for c_ulong {
    fn from(power: MicroWatt) -> Self {
        power.0
    }
}

/// One OPP of a table.
#[derive(Clone, Debug)]
struct Entry {
    rate: u64,
    /// For each supply: target, minimum and maximum, in microvolts.
    supplies: Vec<[u64; 3]>,
    level: u32,
    power: u64,
    turbo: bool,
    suspend: bool,
    available: bool,
    /// Added by a driver ([`Data::add_opp`]) rather than from the tree.
    dynamic: bool,
    /// Peak bandwidth of each interconnect path, in kB/s.
    bandwidth: Vec<u32>,
    /// The performance state of each `required-opps` entry.
    required: Vec<u32>,
}

/// What [`Config::set`] gave a table.
struct Configured {
    clk_name: Option<CString>,
    prop_name: Option<CString>,
    supported_hw: Option<Vec<u32>>,
    regulators: Vec<Regulator<Disabled>>,
    config_clks: Option<ConfigClks>,
}

type ConfigClks = fn(&Device, &Table, &OPP, bool) -> Result;

struct State {
    opps: Vec<Entry>,
    /// Whether the devices share the table: `None` until the tree or a
    /// driver says (`OPP_TABLE_ACCESS_UNKNOWN`).
    shared: Option<bool>,
    /// The table's node, when its static OPPs come from the tree.
    node: Option<String>,
    /// How many devices added the static OPPs and keep them.
    of_users: usize,
    /// The largest `clock-latency-ns` of the OPPs.
    clock_latency_ns: u64,
    /// The OPP last set, by rate, and the rate its clock was set to;
    /// `None` while the table is disabled.
    current: Option<u64>,
    current_clk: Option<u64>,
}

/// A table, shared by its devices (`struct opp_table`).
struct TableInner {
    devices: SpinLock<Vec<ARef<Device>>>,
    state: SpinLock<State>,
    config: Mutex<Option<Configured>>,
    /// The device's clock, once looked up; `None` inside if it has none.
    clk: Mutex<Option<Option<Arc<Clk>>>>,
    /// Serialises switches.
    switching: Mutex<()>,
}

impl TableInner {
    fn has(&self, dev: &Device) -> bool {
        self.devices
            .lock()
            .iter()
            .any(|other| Arc::ptr_eq(other.inner_arc(), dev.inner_arc()))
    }

    fn first_device(&self) -> Option<ARef<Device>> {
        self.devices.lock().first().cloned()
    }
}

/// Every table.
static TABLES: SpinLock<Vec<Arc<TableInner>>> = SpinLock::new(Vec::new());

fn find_table(dev: &Device) -> Option<Arc<TableInner>> {
    TABLES.lock().iter().find(|table| table.has(dev)).cloned()
}

/// `_add_opp_table`: the device's table, made if it has none.
fn table_of(dev: &Device) -> Arc<TableInner> {
    let mut tables = TABLES.lock();
    if let Some(table) = tables.iter().find(|table| table.has(dev)) {
        return table.clone();
    }
    let table = Arc::new(TableInner {
        devices: SpinLock::new(rust_alloc::vec![ARef::from(dev)]),
        state: SpinLock::new(State {
            opps: Vec::new(),
            shared: None,
            node: None,
            of_users: 0,
            clock_latency_ns: 0,
            current: None,
            current_clk: None,
        }),
        config: Mutex::__new(None),
        clk: Mutex::__new(None),
        switching: Mutex::__new(()),
    });
    tables.push(table.clone());
    table
}

/// Array property `name` of `node`, if it has one.
fn read_array<T: PropertyInt>(node: &FwNode, name: &CStr) -> Option<Vec<T>> {
    let count = node.property_count_elem::<T>(name).ok()?;
    let values = node
        .property_read_array_vec::<T>(name, count)
        .ok()?
        .optional()?;
    Some(values.iter().copied().collect())
}

/// The node of the device's `operating-points-v2` table `index`.
fn opp_node(dev: &Device, index: u32) -> Result<ARef<FwNode>> {
    let node = dev.fwnode().ok_or(ENODEV)?;
    let args = node
        .property_get_reference_args(c"operating-points-v2", NArgs::N(0), index)
        .map_err(|_| ENOENT)?;
    Ok(ARef::from_owned(args.fwnode().clone()))
}

/// `_opp_is_supported`: whether `opp-supported-hw` allows the hardware.
fn supported(node: &FwNode, hw: Option<&[u32]>) -> bool {
    let Some(hw) = hw else {
        return true;
    };
    let Some(cells) = read_array::<u32>(node, c"opp-supported-hw") else {
        return true;
    };
    // One or more sets of as many cells as there are versions; any set
    // whose every cell overlaps the hardware's allows it.
    cells.chunks(hw.len().max(1)).any(|set| {
        set.len() == hw.len()
            && set
                .iter()
                .zip(hw)
                .all(|(allowed, have)| allowed & have != 0)
    })
}

/// `_opp_add_static_v2`: the OPP an OPP node describes.
fn parse_opp(node: &FwNode, prop_name: Option<&CStr>, supplies: usize) -> Option<(Entry, u64)> {
    let rate = read_array::<u64>(node, c"opp-hz").and_then(|rates| rates.first().copied());
    let level = node.property_read::<u32>(c"opp-level").optional();
    if rate.is_none() && level.is_none() {
        return None;
    }
    let microvolt = prop_name
        .and_then(|name| {
            let name = CString::try_from_fmt(format_args!("opp-microvolt-{}", name.to_str().ok()?))
                .ok()?;
            read_array::<u32>(node, &name)
        })
        .or_else(|| read_array::<u32>(node, c"opp-microvolt"))
        .unwrap_or_default();
    let supplies = supplies.max(1);
    let supplies = if microvolt.is_empty() {
        Vec::new()
    } else if microvolt.len() == 3 * supplies {
        microvolt
            .chunks(3)
            .map(|cells| [cells[0].into(), cells[1].into(), cells[2].into()])
            .collect()
    } else {
        microvolt
            .iter()
            .map(|&volt| [volt.into(), volt.into(), volt.into()])
            .collect()
    };
    let latency = node
        .property_read::<u32>(c"clock-latency-ns")
        .optional()
        .unwrap_or(0);
    let entry = Entry {
        rate: rate.unwrap_or(0),
        supplies,
        level: level.unwrap_or(0),
        power: node
            .property_read::<u32>(c"opp-microwatt")
            .optional()
            .unwrap_or(0)
            .into(),
        turbo: node.property_present(c"turbo-mode"),
        suspend: node.property_present(c"opp-suspend"),
        available: true,
        dynamic: false,
        bandwidth: read_array::<u32>(node, c"opp-peak-kBps").unwrap_or_default(),
        required: required_states(node),
    };
    Some((entry, latency.into()))
}

/// The performance states of the OPPs `node`'s `required-opps` names:
/// each one's `opp-level` (0 without one).
fn required_states(node: &FwNode) -> Vec<u32> {
    (0..)
        .map_while(|index| {
            node.property_get_reference_args(c"required-opps", NArgs::N(0), index)
                .ok()
        })
        .map(|args| {
            args.fwnode()
                .property_read::<u32>(c"opp-level")
                .optional()
                .unwrap_or(0)
        })
        .collect()
}

/// Insert `entry` in rate order; `EEXIST` if the rate is there.
fn insert(opps: &mut Vec<Entry>, entry: Entry) -> Result {
    match opps.binary_search_by_key(&(entry.rate, entry.level), |opp| (opp.rate, opp.level)) {
        Ok(_) => Err(EEXIST),
        Err(at) => {
            opps.insert(at, entry);
            Ok(())
        }
    }
}

/// `dev_pm_opp_of_add_table_indexed`: add the static OPPs of the device's
/// table `index`, or join the table of another device that shares it.
fn add_of(dev: &Device, index: u32) -> Result {
    let node = opp_node(dev, index).map_err(|_| ENODEV)?;
    let shared = node.property_present(c"opp-shared");
    // Another device that shares the node already parsed it.
    let joined = if shared {
        let tables = TABLES.lock();
        tables
            .iter()
            .find(|table| table.state.lock().node.as_deref() == Some(node.path()))
            .cloned()
    } else {
        None
    };
    let table = match joined {
        Some(table) => {
            if !table.has(dev) {
                table.devices.lock().push(ARef::from(dev));
            }
            table
        }
        None => table_of(dev),
    };
    {
        let mut state = table.state.lock();
        if state.of_users > 0 {
            state.of_users += 1;
            return Ok(());
        }
    }
    let (prop_name, hw, supplies) = {
        let config = table.config.lock();
        match config.as_ref() {
            Some(config) => (
                config.prop_name.clone(),
                config.supported_hw.clone(),
                config.regulators.len(),
            ),
            None => (None, None, 0),
        }
    };
    let mut opps = Vec::new();
    let mut latency = 0;
    for child in node.children() {
        if !child.is_available() || !supported(&child, hw.as_deref()) {
            continue;
        }
        if let Some((entry, clock_latency)) = parse_opp(&child, prop_name.as_deref(), supplies) {
            latency = latency.max(clock_latency);
            // Duplicates are skipped, as Linux does.
            let _ = insert(&mut opps, entry);
        }
    }
    if opps.is_empty() {
        return Err(ENODEV);
    }
    let mut state = table.state.lock();
    for entry in opps {
        let _ = insert(&mut state.opps, entry);
    }
    state.node = Some(String::from(node.path()));
    state.shared = Some(shared);
    state.of_users = 1;
    state.clock_latency_ns = latency;
    Ok(())
}

/// `dev_pm_opp_of_remove_table`: the device no longer keeps the static
/// OPPs; the last one to go removes them.
fn remove_of(dev: &Device) {
    let Some(table) = find_table(dev) else {
        return;
    };
    let mut state = table.state.lock();
    state.of_users = state.of_users.saturating_sub(1);
    if state.of_users == 0 {
        state.opps.retain(|opp| opp.dynamic);
        state.node = None;
        state.clock_latency_ns = 0;
    }
}

/// A dynamically added OPP, which is removed when this is dropped.
pub struct Token {
    dev: ARef<Device>,
    freq: Hertz,
}

impl Drop for Token {
    /// `dev_pm_opp_remove`.
    fn drop(&mut self) {
        if let Some(table) = find_table(&self.dev) {
            let rate = self.freq.as_hz();
            table
                .state
                .lock()
                .opps
                .retain(|opp| !(opp.dynamic && opp.rate == rate));
        }
    }
}

/// An OPP to add (`struct dev_pm_opp_data`).
pub struct Data {
    freq: Hertz,
    volt: MicroVolt,
    level: u32,
    turbo: bool,
}

impl Data {
    /// An OPP at `freq`, needing `volt`, at performance level `level`.
    pub fn new(freq: Hertz, volt: MicroVolt, level: u32, turbo: bool) -> Self {
        Data {
            freq,
            volt,
            level,
            turbo,
        }
    }

    /// Add the OPP to the device's table (`dev_pm_opp_add_dynamic`).
    pub fn add_opp(self, dev: &ARef<Device>) -> Result<Token> {
        let table = table_of(dev);
        let volt = self.volt.0;
        let entry = Entry {
            rate: self.freq.as_hz(),
            supplies: if volt == 0 {
                Vec::new()
            } else {
                rust_alloc::vec![[volt, volt, volt]]
            },
            level: self.level,
            power: 0,
            turbo: self.turbo,
            suspend: false,
            available: true,
            dynamic: true,
            bandwidth: Vec::new(),
            required: Vec::new(),
        };
        insert(&mut table.state.lock().opps, entry)?;
        Ok(Token {
            dev: dev.clone(),
            freq: self.freq,
        })
    }
}

/// How to search a table for an OPP.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SearchType {
    /// Match the exact frequency.
    Exact,
    /// Find the highest frequency less than or equal to the given value.
    Floor,
    /// Find the lowest frequency greater than or equal to the given value.
    Ceil,
}

/// A driver's callbacks for switching OPPs.
#[macros::vtable]
pub trait ConfigOps {
    /// Set the clocks for `opp`, instead of the OPP core setting the
    /// device's clock.
    fn config_clks(_dev: &Device, _table: &Table, _opp: &OPP, _scaling_down: bool) -> Result {
        Err(EINVAL)
    }
}

/// A configuration given to a device's table; dropping it removes it.
pub struct ConfigToken(Arc<TableInner>);

impl Drop for ConfigToken {
    /// `dev_pm_opp_clear_config`.
    fn drop(&mut self) {
        *self.0.config.lock() = None;
        *self.0.clk.lock() = None;
    }
}

/// How a device's OPPs are to be read and set (`struct dev_pm_opp_config`):
/// given before the table is read from the tree.
pub struct Config<T: ConfigOps + Default> {
    clk_names: Option<Vec<CString>>,
    prop_name: Option<CString>,
    regulator_names: Option<Vec<CString>>,
    supported_hw: Option<Vec<u32>>,
    required_dev: Option<(ARef<Device>, u32)>,
    _ops: core::marker::PhantomData<T>,
}

impl<T: ConfigOps + Default> Default for Config<T> {
    fn default() -> Self {
        Config {
            clk_names: None,
            prop_name: None,
            regulator_names: None,
            supported_hw: None,
            required_dev: None,
            _ops: core::marker::PhantomData,
        }
    }
}

impl<T: ConfigOps + Default> Config<T> {
    /// An empty configuration.
    pub fn new() -> Self {
        Self::default()
    }

    /// The clocks to set; Kestrel sets the first.
    pub fn set_clk_names(mut self, names: crate::alloc::KVec<CString>) -> Result<Self> {
        if self.clk_names.is_some() {
            return Err(EBUSY);
        }
        if names.is_empty() {
            return Err(EINVAL);
        }
        self.clk_names = Some(names.into_iter().collect());
        Ok(self)
    }

    /// Read `opp-microvolt-<name>` before `opp-microvolt`.
    pub fn set_prop_name(mut self, name: CString) -> Result<Self> {
        if self.prop_name.is_some() {
            return Err(EBUSY);
        }
        self.prop_name = Some(name);
        Ok(self)
    }

    /// The supplies whose voltages the OPPs give.
    pub fn set_regulator_names(mut self, names: crate::alloc::KVec<CString>) -> Result<Self> {
        if self.regulator_names.is_some() {
            return Err(EBUSY);
        }
        if names.is_empty() {
            return Err(EINVAL);
        }
        self.regulator_names = Some(names.into_iter().collect());
        Ok(self)
    }

    /// The device whose OPP table `required-opps` entry `index` names.
    /// Kept, not used: Kestrel votes in the device's own power domain.
    pub fn set_required_dev(mut self, dev: ARef<Device>, index: u32) -> Result<Self> {
        if self.required_dev.is_some() {
            return Err(EBUSY);
        }
        self.required_dev = Some((dev, index));
        Ok(self)
    }

    /// The hardware versions, which `opp-supported-hw` is checked against.
    pub fn set_supported_hw(mut self, hw: crate::alloc::KVec<u32>) -> Result<Self> {
        if self.supported_hw.is_some() {
            return Err(EBUSY);
        }
        self.supported_hw = Some(hw.into_iter().collect());
        Ok(self)
    }

    /// Give the configuration to the device's table
    /// (`dev_pm_opp_set_config`). `EBUSY` if it has one.
    pub fn set(self, dev: &Device) -> Result<ConfigToken> {
        let table = table_of(dev);
        let mut regulators = Vec::new();
        for name in self.regulator_names.iter().flatten() {
            regulators.push(Regulator::<Disabled>::get(dev, name)?);
        }
        let mut config = table.config.lock();
        if config.is_some() {
            return Err(EBUSY);
        }
        *config = Some(Configured {
            clk_name: self.clk_names.and_then(|names| names.into_iter().next()),
            prop_name: self.prop_name,
            supported_hw: self.supported_hw,
            regulators,
            config_clks: T::HAS_CONFIG_CLKS.then_some(T::config_clks as ConfigClks),
        });
        drop(config);
        *table.clk.lock() = None;
        Ok(ConfigToken(table.clone()))
    }
}

/// A device's OPP table (`struct opp_table`), held while this lives.
pub struct Table {
    inner: Arc<TableInner>,
    dev: ARef<Device>,
    of: bool,
    cpus: Option<CpumaskVar>,
}

impl Table {
    /// The device's table, made empty if it has none
    /// (`dev_pm_opp_get_opp_table`).
    pub fn from_dev(dev: &Device) -> Result<Self> {
        Ok(Table {
            inner: table_of(dev),
            dev: ARef::from(dev),
            of: false,
            cpus: None,
        })
    }

    /// The device's table `index` from the device tree
    /// (`dev_pm_opp_of_add_table_indexed`), whose OPPs stay while this
    /// lives.
    pub fn from_of(dev: &ARef<Device>, index: i32) -> Result<Self> {
        add_of(dev, u32::try_from(index).map_err(|_| EINVAL)?)?;
        let mut table = Self::from_dev(dev)?;
        table.of = true;
        Ok(table)
    }

    /// The tables of the CPUs in `cpumask` from the device tree
    /// (`dev_pm_opp_of_cpumask_add_table`), and the one of `dev`.
    pub fn from_of_cpumask(dev: &Device, cpumask: &mut Cpumask) -> Result<Self> {
        let mut added = Vec::new();
        for cpu in cpumask.iter() {
            let result = crate::cpu::from_cpu(cpu).and_then(|cpu_dev| add_of(cpu_dev, 0));
            match result {
                Ok(()) => added.push(cpu),
                Err(error) => {
                    for cpu in added {
                        if let Ok(cpu_dev) = crate::cpu::from_cpu(cpu) {
                            remove_of(cpu_dev);
                        }
                    }
                    return Err(error);
                }
            }
        }
        let mut table = Self::from_dev(dev)?;
        table.cpus = Some(CpumaskVar::try_clone(cpumask)?);
        Ok(table)
    }

    fn available(&self) -> Vec<Entry> {
        self.inner
            .state
            .lock()
            .opps
            .iter()
            .filter(|opp| opp.available)
            .cloned()
            .collect()
    }

    /// The number of available OPPs.
    pub fn opp_count(&self) -> Result<u32> {
        Ok(self.available().len() as u32)
    }

    /// The largest clock latency of the OPPs, in nanoseconds.
    pub fn max_clock_latency_ns(&self) -> usize {
        self.inner.state.lock().clock_latency_ns as usize
    }

    /// The largest time the supplies take to change, in nanoseconds:
    /// Kestrel's regulators report none.
    pub fn max_volt_latency_ns(&self) -> usize {
        0
    }

    /// The largest time a switch takes, in nanoseconds.
    pub fn max_transition_latency_ns(&self) -> usize {
        self.max_clock_latency_ns() + self.max_volt_latency_ns()
    }

    /// The frequency of the OPP marked `opp-suspend`, or 0.
    pub fn suspend_freq(&self) -> Hertz {
        let state = self.inner.state.lock();
        Hertz(
            state
                .opps
                .iter()
                .find(|opp| opp.suspend)
                .map_or(0, |opp| opp.rate),
        )
    }

    /// Bring the supplies to the current OPP's voltage. Nothing to do:
    /// Kestrel sets them at each switch.
    pub fn sync_regulators(&self) -> Result {
        Ok(())
    }

    /// The CPUs that share the table of CPU device `dev`
    /// (`dev_pm_opp_get_sharing_cpus`): `EINVAL` while nobody said.
    pub fn sharing_cpus(dev: &Device, cpumask: &mut Cpumask) -> Result {
        let table = find_table(dev).ok_or(ENODEV)?;
        let shared = table.state.lock().shared.ok_or(EINVAL)?;
        *cpumask = Cpumask::default();
        if shared {
            for device in table.devices.lock().iter() {
                if let Some(cpu) = crate::cpu::cpu_of(device) {
                    cpumask.set(cpu);
                }
            }
        } else if let Some(cpu) = crate::cpu::cpu_of(dev) {
            cpumask.set(cpu);
        }
        Ok(())
    }

    /// Make the CPUs in `cpumask` share this table
    /// (`dev_pm_opp_set_sharing_cpus`).
    pub fn set_sharing_cpus(&mut self, cpumask: &mut Cpumask) -> Result {
        for cpu in cpumask.iter() {
            let cpu_dev = crate::cpu::from_cpu(cpu)?;
            if !self.inner.has(cpu_dev) {
                self.inner.devices.lock().push(ARef::from(cpu_dev));
            }
        }
        self.inner.state.lock().shared = Some(true);
        if let Some(mask) = self.cpus.as_mut() {
            cpumask.copy(mask);
        }
        Ok(())
    }

    /// Add to `cpumask` the CPUs whose tree names the same `opp-shared`
    /// table as CPU device `dev` (`dev_pm_opp_of_get_sharing_cpus`).
    /// `ENOENT` if `dev` has no `operating-points-v2`.
    pub fn of_sharing_cpus(dev: &Device, cpumask: &mut Cpumask) -> Result {
        let node = opp_node(dev, 0)?;
        let own = crate::cpu::cpu_of(dev).ok_or(ENODEV)?;
        cpumask.set(own);
        if !node.property_present(c"opp-shared") {
            return Ok(());
        }
        for index in 0..crate::cpu::nr_cpu_ids() {
            let Some(cpu) = crate::cpu::CpuId::from_u32(index) else {
                continue;
            };
            let Ok(cpu_dev) = crate::cpu::from_cpu(cpu) else {
                continue;
            };
            if opp_node(cpu_dev, 0).is_ok_and(|other| other.path() == node.path()) {
                cpumask.set(cpu);
            }
        }
        Ok(())
    }

    /// Change the voltages of the OPP at `freq`.
    pub fn adjust_voltage(
        &self,
        freq: Hertz,
        volt: MicroVolt,
        volt_min: MicroVolt,
        volt_max: MicroVolt,
    ) -> Result {
        let mut state = self.inner.state.lock();
        let opp = state
            .opps
            .iter_mut()
            .find(|opp| opp.rate == freq.as_hz())
            .ok_or(ENODEV)?;
        let supply = [volt.0, volt_min.0, volt_max.0];
        match opp.supplies.first_mut() {
            Some(first) => *first = supply,
            None => opp.supplies.push(supply),
        }
        Ok(())
    }

    /// A frequency table of the available OPPs, lowest first, turbo ones
    /// flagged as boost frequencies (`dev_pm_opp_init_cpufreq_table`).
    pub fn cpufreq_table(&mut self) -> Result<FreqTable> {
        let mut builder = crate::cpufreq::TableBuilder::new();
        let opps = self.available();
        if opps.is_empty() {
            return Err(ENODEV);
        }
        for (index, opp) in opps.iter().enumerate() {
            let flags = if opp.turbo {
                crate::cpufreq::BOOST_FREQ
            } else {
                0
            };
            builder.add(Hertz(opp.rate), flags, index as u32)?;
        }
        Ok(FreqTable(builder.to_table()?))
    }

    /// Run the device's clock at `freq`, as its clock rounds it, under
    /// the lowest OPP at or above that rate (`dev_pm_opp_set_rate`): the
    /// OPP's supplies and required performance state, with the clock at
    /// the rounded rate, which may lie below the OPP's own. With no OPPs,
    /// the clock alone is set. A rate of 0 disables the table: its
    /// performance votes are dropped and the clock is left as it is, for
    /// its driver to turn off.
    pub fn set_rate(&self, freq: Hertz) -> Result {
        if freq.as_hz() == 0 {
            return self.disable();
        }
        if self.available().is_empty() {
            return match self.clk()? {
                Some(clk) => clk.set_rate(freq),
                None => Ok(()),
            };
        }
        let rounded = match self.clk()? {
            Some(clk) => match clk.round_rate(freq).as_hz() {
                0 => freq.as_hz(),
                rounded => rounded,
            },
            None => freq.as_hz(),
        };
        let opp = self.opp_from_freq(Hertz(rounded as _), None, None, SearchType::Ceil)?;
        self.switch(&opp, rounded)
    }

    /// `_disable_opp_table`: no OPP from now on, and no votes.
    fn disable(&self) -> Result {
        let _switching = self.inner.switching.lock();
        let voted = {
            let mut state = self.inner.state.lock();
            state.current_clk = None;
            state.current.take().is_some()
                && state.opps.iter().any(|entry| !entry.required.is_empty())
        };
        if voted {
            self.set_required(&[0])?;
        }
        Ok(())
    }

    /// Vote for the performance states `required` in the device's power
    /// domain; a device in none has nobody to vote with.
    fn set_required(&self, required: &[u32]) -> Result {
        let Some(&state) = required.first() else {
            return Ok(());
        };
        match crate::pm_domain::set_performance_state(&self.dev, state) {
            Err(error) if error == ENODEV => Ok(()),
            result => result,
        }
    }

    /// The device's clock (`_update_opp_table_clk`), looked up once.
    fn clk(&self) -> Result<Option<Arc<Clk>>> {
        let mut clk = self.inner.clk.lock();
        if let Some(clk) = &*clk {
            return Ok(clk.clone());
        }
        let name = self
            .inner
            .config
            .lock()
            .as_ref()
            .and_then(|config| config.clk_name.clone());
        let dev = self
            .inner
            .first_device()
            .unwrap_or_else(|| self.dev.clone());
        let found = match Clk::get(&dev, name.as_deref()) {
            Ok(found) => Some(Arc::new(found)),
            Err(error) if error == crate::error::EPROBE_DEFER => return Err(error),
            Err(_) => None,
        };
        *clk = Some(found.clone());
        Ok(found)
    }

    /// Switch the device to `opp` (`dev_pm_opp_set_opp`), its clock at
    /// the OPP's rate.
    pub fn set_opp(&self, opp: &OPP) -> Result {
        self.switch(opp, opp.rate)
    }

    /// Switch the device to `opp` with its clock at `clk_rate` (`_set_opp`):
    /// up, the supplies and the performance vote first and then the
    /// clock; down, the other way round. Nothing is done if the OPP and
    /// the clock's rate are both what they are.
    fn switch(&self, opp: &OPP, clk_rate: u64) -> Result {
        let _switching = self.inner.switching.lock();
        let (entry, current) = {
            let state = self.inner.state.lock();
            let entry = state
                .opps
                .iter()
                .find(|entry| entry.rate == opp.rate && entry.level == opp.level)
                .cloned()
                .ok_or(EINVAL)?;
            if state.current == Some(entry.rate) && state.current_clk == Some(clk_rate) {
                return Ok(());
            }
            (entry, state.current)
        };
        let scaling_down = current.is_some_and(|current| entry.rate < current);
        if !scaling_down {
            self.set_supplies(&entry)?;
            self.set_required(&entry.required)?;
        }
        let config_clks = self
            .inner
            .config
            .lock()
            .as_ref()
            .and_then(|config| config.config_clks);
        match config_clks {
            Some(config_clks) => config_clks(&self.dev, self, opp, scaling_down)?,
            None => {
                if let Some(clk) = self.clk()? {
                    clk.set_rate(Hertz(clk_rate as _))?;
                }
            }
        }
        if scaling_down {
            self.set_required(&entry.required)?;
            self.set_supplies(&entry)?;
        }
        let mut state = self.inner.state.lock();
        state.current = Some(entry.rate);
        state.current_clk = Some(clk_rate);
        Ok(())
    }

    fn set_supplies(&self, entry: &Entry) -> Result {
        let config = self.inner.config.lock();
        let Some(config) = config.as_ref() else {
            return Ok(());
        };
        for (regulator, supply) in config.regulators.iter().zip(&entry.supplies) {
            let volt = |microvolts: u64| Voltage::from_microvolts(microvolts as i32);
            regulator.set_voltage(volt(supply[1]), volt(supply[2]))?;
        }
        Ok(())
    }

    fn found(entry: Option<&Entry>) -> Result<ARef<OPP>> {
        entry.map(OPP::of).map(ARef::from_owned).ok_or(ERANGE)
    }

    /// An OPP by frequency: the exact one, available or not as asked, or
    /// the closest available one at or below (`Floor`) or above (`Ceil`).
    pub fn opp_from_freq(
        &self,
        freq: Hertz,
        available: Option<bool>,
        index: Option<u32>,
        stype: SearchType,
    ) -> Result<ARef<OPP>> {
        if index.unwrap_or(0) != 0 {
            return Err(EINVAL);
        }
        let rate = freq.as_hz();
        let state = self.inner.state.lock();
        let opps = &state.opps;
        match stype {
            SearchType::Exact => {
                let available = available.ok_or(EINVAL)?;
                Self::found(
                    opps.iter()
                        .find(|opp| opp.rate == rate && opp.available == available),
                )
            }
            SearchType::Ceil => {
                Self::found(opps.iter().find(|opp| opp.available && opp.rate >= rate))
            }
            SearchType::Floor => Self::found(
                opps.iter()
                    .rev()
                    .find(|opp| opp.available && opp.rate <= rate),
            ),
        }
    }

    /// An available OPP by performance level.
    pub fn opp_from_level(&self, level: u32, stype: SearchType) -> Result<ARef<OPP>> {
        let state = self.inner.state.lock();
        let mut opps: Vec<&Entry> = state.opps.iter().filter(|opp| opp.available).collect();
        opps.sort_by_key(|opp| opp.level);
        Self::found(match stype {
            SearchType::Exact => opps.into_iter().find(|opp| opp.level == level),
            SearchType::Ceil => opps.into_iter().find(|opp| opp.level >= level),
            SearchType::Floor => opps.into_iter().rev().find(|opp| opp.level <= level),
        })
    }

    /// An available OPP by the peak bandwidth of interconnect path
    /// `index`, in kB/s.
    pub fn opp_from_bw(&self, bw: u32, index: i32, stype: SearchType) -> Result<ARef<OPP>> {
        let index = usize::try_from(index).map_err(|_| EINVAL)?;
        let state = self.inner.state.lock();
        let mut opps: Vec<(&Entry, u32)> = state
            .opps
            .iter()
            .filter(|opp| opp.available)
            .filter_map(|opp| Some((opp, *opp.bandwidth.get(index)?)))
            .collect();
        opps.sort_by_key(|(_, bandwidth)| *bandwidth);
        let pick = match stype {
            SearchType::Exact => opps.into_iter().find(|(_, have)| *have == bw),
            SearchType::Ceil => opps.into_iter().find(|(_, have)| *have >= bw),
            SearchType::Floor => opps.into_iter().rev().find(|(_, have)| *have <= bw),
        };
        Self::found(pick.map(|(opp, _)| opp))
    }

    fn set_available(&self, freq: Hertz, available: bool) -> Result {
        let mut state = self.inner.state.lock();
        let opp = state
            .opps
            .iter_mut()
            .find(|opp| opp.rate == freq.as_hz())
            .ok_or(ENODEV)?;
        opp.available = available;
        Ok(())
    }

    /// Make the OPP at `freq` available.
    pub fn enable_opp(&self, freq: Hertz) -> Result {
        self.set_available(freq, true)
    }

    /// Make the OPP at `freq` unavailable.
    pub fn disable_opp(&self, freq: Hertz) -> Result {
        self.set_available(freq, false)
    }

    /// Register the CPUs' energy model: Kestrel has none.
    pub fn of_register_em(&mut self, _cpumask: &mut Cpumask) -> Result {
        Ok(())
    }
}

impl Drop for Table {
    fn drop(&mut self) {
        if self.of {
            remove_of(&self.dev);
        } else if let Some(cpus) = &self.cpus {
            for cpu in cpus.iter() {
                if let Ok(cpu_dev) = crate::cpu::from_cpu(cpu) {
                    remove_of(cpu_dev);
                }
            }
        }
    }
}

/// A frequency table made from an OPP table.
pub struct FreqTable(crate::cpufreq::TableBox);

impl core::ops::Deref for FreqTable {
    type Target = crate::cpufreq::Table;

    fn deref(&self) -> &crate::cpufreq::Table {
        &self.0
    }
}

/// An OPP, as a table had it when it was found (`struct dev_pm_opp`).
#[derive(Clone, Debug)]
pub struct OPP {
    rate: u64,
    volt: u64,
    level: u32,
    power: u64,
    turbo: bool,
    required: Vec<u32>,
}

impl AlwaysRefCounted for OPP {}

impl OPP {
    fn of(entry: &Entry) -> OPP {
        OPP {
            rate: entry.rate,
            volt: entry.supplies.first().map_or(0, |supply| supply[0]),
            level: entry.level,
            power: entry.power,
            turbo: entry.turbo,
            required: entry.required.clone(),
        }
    }

    /// The frequency (of clock `index`; Kestrel's OPPs have one).
    pub fn freq(&self, _index: Option<u32>) -> Hertz {
        Hertz(self.rate)
    }

    /// The first supply's voltage.
    pub fn voltage(&self) -> MicroVolt {
        MicroVolt(self.volt)
    }

    /// The performance level.
    pub fn level(&self) -> u32 {
        self.level
    }

    /// The power it draws.
    pub fn power(&self) -> MicroWatt {
        MicroWatt(self.power)
    }

    /// The performance state of required OPP `index` (its `opp-level`), 0
    /// if there is no such entry.
    pub fn required_pstate(&self, index: u32) -> u32 {
        self.required.get(index as usize).copied().unwrap_or(0)
    }

    /// Whether it is a turbo (boost) OPP.
    pub fn is_turbo(&self) -> bool {
        self.turbo
    }
}

#[cfg(test)]
mod tests;
