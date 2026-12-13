// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Thermal zones and cooling devices, shaped like Linux's thermal core
//! (`drivers/thermal`: `thermal_core.c`, `thermal_of.c`, `thermal_trip.c`,
//! `thermal_helpers.c` and the `step_wise` governor).
//!
//! Linux's Rust crate has no thermal API, so this one is Kestrel's own,
//! with the C API's shape. A sensor driver registers a zone for each of
//! its sensors that the device tree's `thermal-zones` names
//! ([`ThermalZone::of_register`], Linux's
//! `devm_thermal_of_zone_register`), with [`ZoneOps`]
//! (`thermal_zone_device_ops`): the temperature, and the window outside
//! which its hardware should interrupt (`set_trips`). It calls
//! [`ThermalZone::update`] when that interrupt comes. A driver that can
//! cool registers a [`CoolingDevice`] with [`CoolingOps`]
//! (`thermal_cooling_device_ops`); the zones' `cooling-maps` bind it to
//! their trips.
//!
//! As in Linux, a trip is crossed upward when the temperature reaches it
//! and downward when it falls below the trip less its hysteresis; while a
//! passive trip is crossed the zone is polled every
//! `polling-delay-passive` milliseconds; the `step_wise` governor moves
//! each bound cooling device one state up while the temperature rises
//! past a trip and one down as it falls, and a device bound to several
//! trips takes the deepest state any asks for. A critical trip calls
//! [`ZoneOps::critical`], which by default restarts the machine into its
//! boot loader where Linux's `thermal_zone_device_critical` switches it
//! off (see there for why).
//!
//! Each zone is `/sys/class/thermal/thermal_zoneN` (`type`, `temp`,
//! `mode`, `policy`, `trip_point_K_temp`, `_type`, `_hyst`) and each
//! cooling device `/sys/class/thermal/cooling_deviceN` (`type`,
//! `max_state`, `cur_state`, which root may write).

use core::sync::atomic::{AtomicBool, Ordering};

use rust_alloc::string::String;
use rust_alloc::sync::{Arc, Weak};
use rust_alloc::vec::Vec;

use crate::device::property::{FwNode, NArgs};
use crate::error::{EINVAL, ENODEV, EOPNOTSUPP, Error, Result};
use crate::str::{CStr, CString};
use crate::sync::Mutex;
use crate::sysfs::{self, Attribute};
use crate::time::Delta;
use core::time::Duration;
use kestrel_core::sync::SpinLock;

/// A cooling map's "no limit" (`THERMAL_NO_LIMIT`, `~0` in the cell).
const NO_LIMIT: u64 = 0xffff_ffff;

/// What a trip is for (`enum thermal_trip_type`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TripType {
    Active,
    Passive,
    Hot,
    Critical,
}

impl TripType {
    fn name(self) -> &'static str {
        match self {
            TripType::Active => "active",
            TripType::Passive => "passive",
            TripType::Hot => "hot",
            TripType::Critical => "critical",
        }
    }

    fn parse(name: &str) -> Option<TripType> {
        [
            TripType::Active,
            TripType::Passive,
            TripType::Hot,
            TripType::Critical,
        ]
        .into_iter()
        .find(|kind| kind.name().eq_ignore_ascii_case(name))
    }
}

/// A trip point (`struct thermal_trip`), in millidegrees Celsius.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trip {
    pub temperature: i32,
    pub hysteresis: i32,
    pub kind: TripType,
}

/// What a sensor driver provides for a zone (`thermal_zone_device_ops`).
pub trait ZoneOps: Send + Sync {
    /// The temperature now, in millidegrees Celsius.
    fn get_temp(&self) -> Result<i32>;

    /// Interrupt when the temperature leaves `low..=high` (`i32::MIN + 1`
    /// and `i32::MAX` mean no bound). `EOPNOTSUPP` (the default) for a
    /// sensor that cannot: the zone is then only polled.
    fn set_trips(&self, _low: i32, _high: i32) -> Result {
        Err(EOPNOTSUPP)
    }

    /// A critical trip was reached in the zone `name`. Linux's default
    /// (`thermal_zone_device_critical`) switches the machine off. Kestrel
    /// cannot cut the power yet (its power-off only stops the CPUs, and
    /// leaves the clocks and regulators as they were), so it restarts the
    /// machine into its boot loader instead, which brings the chip back
    /// to the firmware's safe settings; on the phone the reboot reason is
    /// the one PMIC register Kestrel may write.
    fn critical(&self, name: &str) {
        crate::pr_emerg!(
            "thermal: {name}: critical temperature reached, restarting into the boot loader\n"
        );
        #[cfg(target_os = "none")]
        crate::reboot::kernel_restart(Some("bootloader"));
    }
}

/// What a cooling device's driver provides (`thermal_cooling_device_ops`).
/// States go from 0 (no cooling) to the maximum (the most).
pub trait CoolingOps: Send + Sync {
    fn get_max_state(&self) -> Result<u64>;
    fn get_cur_state(&self) -> Result<u64>;
    fn set_cur_state(&self, state: u64) -> Result;
}

/// A cooling device bound to a trip (`struct thermal_instance`).
struct Instance {
    cdev: Arc<CdevInner>,
    lower: u64,
    upper: u64,
    /// The state the governor asks for; `None` is `THERMAL_NO_TARGET`.
    target: Option<u64>,
    initialized: bool,
}

/// A trip and where the zone stands with it (`struct thermal_trip_desc`).
struct TripDesc {
    trip: Trip,
    /// Its node, which the cooling maps name.
    node: Option<String>,
    /// The temperature at which it is crossed next: the trip's while it
    /// is not reached, less the hysteresis once it is.
    threshold: i32,
    reached: bool,
    instances: Vec<Instance>,
}

struct ZoneState {
    temperature: Option<i32>,
    last_temperature: Option<i32>,
    trips: Vec<TripDesc>,
    /// Passive trips crossed.
    passive: u32,
    prev_window: Option<(i32, i32)>,
    enabled: bool,
    /// When the zone is to be read next, on the kernel's clock.
    next_poll: Option<Duration>,
    read_errors: u32,
}

struct ZoneInner {
    id: u32,
    name: String,
    node: Option<String>,
    ops: Arc<dyn ZoneOps>,
    passive_delay: u32,
    polling_delay: u32,
    state: Mutex<ZoneState>,
}

struct CdevState {
    /// What each bound trip asks for: (zone id, trip index) and target.
    targets: Vec<((u32, usize), Option<u64>)>,
    updated: bool,
    state: u64,
}

struct CdevInner {
    id: u32,
    name: String,
    node: Option<String>,
    ops: Arc<dyn CoolingOps>,
    max_state: u64,
    state: Mutex<CdevState>,
}

static ZONES: SpinLock<Vec<Arc<ZoneInner>>> = SpinLock::new(Vec::new());
static CDEVS: SpinLock<Vec<Arc<CdevInner>>> = SpinLock::new(Vec::new());

/// The lowest number not in `taken`.
fn lowest_free(taken: impl Iterator<Item = u32>) -> u32 {
    let mut taken: Vec<u32> = taken.collect();
    taken.sort_unstable();
    let mut id = 0;
    for used in taken {
        if used == id {
            id += 1;
        } else if used > id {
            break;
        }
    }
    id
}

fn read_u32(node: &FwNode, name: &CStr) -> Option<u32> {
    node.property_read::<u32>(name).optional()
}

/// The `trips` of a zone's node (`thermal_of_trips_init`).
fn trips_of(zone: &FwNode) -> Result<Vec<TripDesc>> {
    let mut trips = Vec::new();
    let Some(list) = zone.get_child_by_name(c"trips") else {
        return Ok(trips);
    };
    for node in list.children() {
        let temperature = read_u32(&node, c"temperature").ok_or(EINVAL)? as i32;
        let hysteresis = read_u32(&node, c"hysteresis").ok_or(EINVAL)? as i32;
        let kind = node
            .property_read::<CString>(c"type")
            .optional()
            .and_then(|kind| kind.to_str().ok().and_then(TripType::parse))
            .ok_or(ENODEV)?;
        let trip = Trip {
            temperature,
            hysteresis,
            kind,
        };
        trips.push(TripDesc {
            trip,
            node: Some(String::from(node.path())),
            threshold: temperature,
            reached: false,
            instances: Vec::new(),
        });
    }
    Ok(trips)
}

/// The zone of `thermal-zones` whose `thermal-sensors` names `sensor`'s
/// sensor `id` (`of_thermal_zone_find`).
fn zone_of(sensor: &FwNode, id: u32) -> Result<FwNode> {
    let root = FwNode::root(sensor.tree()).ok_or(ENODEV)?;
    let zones = root.get_child_by_name(c"thermal-zones").ok_or(ENODEV)?;
    for zone in zones.children() {
        if !zone.is_available() {
            continue;
        }
        let mut index = 0;
        while let Ok(args) = zone.property_get_reference_args(
            c"thermal-sensors",
            NArgs::Prop(c"#thermal-sensor-cells"),
            index,
        ) {
            index += 1;
            let sensor_id = args.as_slice().first().copied().unwrap_or(0);
            if args.fwnode().path() == sensor.path() && sensor_id == u64::from(id) {
                return Ok((*zone).clone());
            }
        }
    }
    Err(ENODEV)
}

/// Where the cooling maps of the zone node at `zone_path` bind `cdev`:
/// trip index, lower and upper state (`thermal_of_should_bind`).
fn bindings(zone_path: &str, trips: &[TripDesc], cdev: &CdevInner) -> Vec<(usize, u64, u64)> {
    let mut found = Vec::new();
    let Some(cdev_node) = cdev.node.as_deref() else {
        return found;
    };
    let Some(zone) = ZONE_NODES
        .lock()
        .iter()
        .find(|(path, _)| path.as_str() == zone_path)
        .map(|(_, node)| node.clone())
    else {
        return found;
    };
    let Some(maps) = zone.get_child_by_name(c"cooling-maps") else {
        return found;
    };
    for map in maps.children() {
        let Ok(trip) = map.property_get_reference_args(c"trip", NArgs::N(0), 0) else {
            continue;
        };
        let Some(index) = trips
            .iter()
            .position(|desc| desc.node.as_deref() == Some(trip.fwnode().path()))
        else {
            continue;
        };
        let mut entry = 0;
        while let Ok(args) = map.property_get_reference_args(
            c"cooling-device",
            NArgs::Prop(c"#cooling-cells"),
            entry,
        ) {
            entry += 1;
            if args.fwnode().path() != cdev_node {
                continue;
            }
            let (lower, upper) = match args.as_slice() {
                [lower, upper] => (*lower, *upper),
                [_id, lower, upper] => (*lower, *upper),
                _ => continue,
            };
            // `thermal_bind_cdev_to_trip`.
            let upper = if upper == NO_LIMIT {
                cdev.max_state
            } else {
                upper
            };
            let lower = if lower == NO_LIMIT { 0 } else { lower };
            if lower > upper || upper > cdev.max_state {
                continue;
            }
            found.push((index, lower, upper));
        }
    }
    found
}

/// Zone nodes by path, for binding cooling devices registered later.
static ZONE_NODES: SpinLock<Vec<(String, FwNode)>> = SpinLock::new(Vec::new());

/// Bind `cdev` to the trips of `zone` its cooling maps name.
fn bind(zone: &Arc<ZoneInner>, cdev: &Arc<CdevInner>) {
    let Some(path) = zone.node.as_deref() else {
        return;
    };
    let mut state = zone.state.lock();
    for (index, lower, upper) in bindings(path, &state.trips, cdev) {
        state.trips[index].instances.push(Instance {
            cdev: cdev.clone(),
            lower,
            upper,
            target: None,
            initialized: false,
        });
        cdev.state.lock().targets.push(((zone.id, index), None));
    }
}

/// Take `zone`'s bindings away from `cdev` (or from every cooling device)
/// and let the devices settle on what the remaining trips ask.
fn unbind(zone: &Arc<ZoneInner>, only: Option<&Arc<CdevInner>>) {
    let mut touched: Vec<Arc<CdevInner>> = Vec::new();
    {
        let mut state = zone.state.lock();
        for desc in &mut state.trips {
            desc.instances.retain(|instance| {
                let matches = only.is_none_or(|cdev| Arc::ptr_eq(cdev, &instance.cdev));
                if matches && !touched.iter().any(|seen| Arc::ptr_eq(seen, &instance.cdev)) {
                    touched.push(instance.cdev.clone());
                }
                !matches
            });
        }
    }
    for cdev in touched {
        {
            let mut cdev_state = cdev.state.lock();
            cdev_state
                .targets
                .retain(|((zone_id, _), _)| *zone_id != zone.id);
            cdev_state.updated = false;
        }
        cdev_update(&cdev);
    }
}

/// `__thermal_cdev_update`: the deepest state any bound trip asks for.
fn cdev_update(cdev: &CdevInner) {
    let mut state = cdev.state.lock();
    if state.updated {
        return;
    }
    let target = state
        .targets
        .iter()
        .filter_map(|(_, target)| *target)
        .max()
        .unwrap_or(0);
    match cdev.ops.set_cur_state(target) {
        Ok(()) => state.state = target,
        Err(error) => crate::pr_err!(
            "thermal: cooling_device{} ({}): setting state {target}: {error:?}\n",
            cdev.id,
            cdev.name
        ),
    }
    state.updated = true;
}

/// The trend of the zone (`get_tz_trend`, without a driver's own).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Trend {
    Raising,
    Dropping,
    Stable,
}

/// `step_wise`'s `get_target_state`.
fn target_state(instance: &Instance, current: u64, trend: Trend, throttle: bool) -> Option<u64> {
    let clamp = |value: u64, low: u64, high: u64| value.max(low).min(high);
    if !instance.initialized {
        return throttle.then(|| clamp(current + 1, instance.lower, instance.upper));
    }
    if throttle {
        match trend {
            Trend::Raising => return Some(clamp(current + 1, instance.lower, instance.upper)),
            Trend::Dropping => {
                return Some(clamp(
                    current.saturating_sub(1),
                    (instance.lower + 1).min(instance.upper),
                    instance.upper,
                ));
            }
            Trend::Stable => {}
        }
    } else if trend == Trend::Dropping {
        return None;
    }
    instance.target
}

/// The `step_wise` governor (`step_wise_manage`), with the zone locked.
fn step_wise(zone: &ZoneInner, state: &mut ZoneState) {
    let (Some(temperature), last) = (state.temperature, state.last_temperature) else {
        return;
    };
    let trend = match last {
        Some(last) if temperature > last => Trend::Raising,
        Some(last) if temperature < last => Trend::Dropping,
        _ => Trend::Stable,
    };
    let mut touched: Vec<Arc<CdevInner>> = Vec::new();
    for (index, desc) in state.trips.iter_mut().enumerate() {
        if matches!(desc.trip.kind, TripType::Critical | TripType::Hot) {
            continue;
        }
        let throttle = temperature >= desc.threshold;
        for instance in &mut desc.instances {
            let current = instance.cdev.ops.get_cur_state().unwrap_or(0);
            let old = instance.target;
            instance.target = target_state(instance, current, trend, throttle);
            if instance.initialized && old == instance.target {
                continue;
            }
            instance.initialized = true;
            let mut cdev_state = instance.cdev.state.lock();
            if let Some(entry) = cdev_state
                .targets
                .iter_mut()
                .find(|((zone_id, trip), _)| *zone_id == zone.id && *trip == index)
            {
                entry.1 = instance.target;
            }
            cdev_state.updated = false;
            drop(cdev_state);
            if !touched.iter().any(|seen| Arc::ptr_eq(seen, &instance.cdev)) {
                touched.push(instance.cdev.clone());
            }
        }
    }
    for cdev in touched {
        cdev_update(&cdev);
    }
}

/// `__thermal_zone_device_update`.
fn zone_update(zone: &ZoneInner) {
    let mut critical = false;
    {
        let mut state = zone.state.lock();
        if !state.enabled {
            return;
        }
        let temperature = match zone.ops.get_temp() {
            Ok(temperature) => temperature,
            Err(error) => {
                if state.read_errors < 3 {
                    crate::pr_err!(
                        "thermal: thermal_zone{} ({}): reading the temperature: {error:?}\n",
                        zone.id,
                        zone.name
                    );
                }
                state.read_errors += 1;
                schedule_poll(zone, &mut state);
                return;
            }
        };
        state.last_temperature = state.temperature;
        state.temperature = Some(temperature);
        // `thermal_zone_handle_trips`: trips that were reached and are
        // now left below, then trips now reached.
        let mut low = i32::MIN + 1;
        let mut high = i32::MAX;
        let mut passive = state.passive;
        for desc in &mut state.trips {
            if desc.reached && desc.threshold > temperature {
                desc.reached = false;
                desc.threshold = desc.trip.temperature;
                if desc.trip.kind == TripType::Passive {
                    passive = passive.saturating_sub(1);
                }
            } else if !desc.reached && desc.threshold <= temperature {
                desc.reached = true;
                desc.threshold = desc.trip.temperature - desc.trip.hysteresis;
                match desc.trip.kind {
                    TripType::Passive => passive += 1,
                    TripType::Critical | TripType::Hot => critical = true,
                    TripType::Active => {}
                }
            }
        }
        state.passive = passive;
        for desc in &state.trips {
            if desc.reached {
                // Just under the threshold, so that a temperature that
                // stays there does not interrupt in vain.
                low = low.max(desc.threshold - 1);
            } else {
                high = high.min(desc.threshold);
            }
        }
        if state.prev_window != Some((low, high)) {
            state.prev_window = Some((low, high));
            match zone.ops.set_trips(low, high) {
                Ok(()) => {}
                Err(error) if error == EOPNOTSUPP => {}
                Err(error) => crate::pr_err!(
                    "thermal: thermal_zone{} ({}): setting trips: {error:?}\n",
                    zone.id,
                    zone.name
                ),
            }
        }
        step_wise(zone, &mut state);
        schedule_poll(zone, &mut state);
    }
    if critical {
        // Called without the zone's lock: it may not return.
        zone.ops.critical(&zone.name);
    }
}

/// `monitor_thermal_zone`: when the zone is to be read next.
fn schedule_poll(zone: &ZoneInner, state: &mut ZoneState) {
    let delay = if state.passive > 0 && zone.passive_delay > 0 {
        zone.passive_delay
    } else {
        zone.polling_delay
    };
    state.next_poll =
        (delay > 0).then(|| crate::time::now() + Duration::from_millis(u64::from(delay)));
    if state.next_poll.is_some() {
        poller::kick();
    }
}

/// Read every zone whose polling time has come, and return how long until
/// the next one is due. What the polling task runs; host tests call it.
pub fn run_due_polls() -> Option<Delta> {
    let zones: Vec<Arc<ZoneInner>> = ZONES.lock().clone();
    let now = crate::time::now();
    let mut next: Option<Duration> = None;
    for zone in zones {
        let due = zone.state.lock().next_poll;
        let Some(due) = due else {
            continue;
        };
        if due <= now {
            zone_update(&zone);
        }
        if let Some(due) = zone.state.lock().next_poll {
            let wait = due.saturating_sub(now);
            next = Some(next.map_or(wait, |next| next.min(wait)));
        }
    }
    next.map(|wait| Delta::from_nanos(wait.as_nanos() as i64))
}

/// A thermal zone a sensor driver registered; dropping it unregisters the
/// zone.
pub struct ThermalZone(Arc<ZoneInner>);

impl ThermalZone {
    /// Register the zone of `thermal-zones` that names sensor `id` of the
    /// device at `sensor` (`devm_thermal_of_zone_register`), enabled, and
    /// read it once. `ENODEV` if no zone names it.
    pub fn of_register(sensor: &FwNode, id: u32, ops: Arc<dyn ZoneOps>) -> Result<ThermalZone> {
        let node = zone_of(sensor, id)?;
        let trips = trips_of(&node)?;
        let name = String::from(node.path().rsplit('/').next().unwrap_or("zone"));
        let passive_delay = read_u32(&node, c"polling-delay-passive").unwrap_or(0);
        let polling_delay = read_u32(&node, c"polling-delay").unwrap_or(0);
        let path = String::from(node.path());
        ZONE_NODES.lock().push((path.clone(), node));
        Self::register(name, Some(path), trips, passive_delay, polling_delay, ops)
    }

    fn register(
        name: String,
        node: Option<String>,
        trips: Vec<TripDesc>,
        passive_delay: u32,
        polling_delay: u32,
        ops: Arc<dyn ZoneOps>,
    ) -> Result<ThermalZone> {
        let zone = {
            let mut zones = ZONES.lock();
            let id = lowest_free(zones.iter().map(|zone| zone.id));
            let zone = Arc::new(ZoneInner {
                id,
                name,
                node,
                ops,
                passive_delay,
                polling_delay,
                state: Mutex::__new(ZoneState {
                    temperature: None,
                    last_temperature: None,
                    trips,
                    passive: 0,
                    prev_window: None,
                    enabled: true,
                    next_poll: None,
                    read_errors: 0,
                }),
            });
            zones.push(zone.clone());
            zone
        };
        let cdevs: Vec<Arc<CdevInner>> = CDEVS.lock().clone();
        for cdev in &cdevs {
            bind(&zone, cdev);
        }
        add_zone_files(&zone);
        zone_update(&zone);
        Ok(ThermalZone(zone))
    }

    /// Read the zone again and act on it (`thermal_zone_device_update`):
    /// what a sensor's interrupt handler calls.
    pub fn update(&self) {
        zone_update(&self.0);
    }

    /// The zone's number (`thermal_zoneN`).
    pub fn id(&self) -> u32 {
        self.0.id
    }

    /// The zone's type: its node's name (`cpu0-thermal`).
    pub fn name(&self) -> &str {
        &self.0.name
    }

    /// The temperature last read, in millidegrees Celsius.
    pub fn temperature(&self) -> Option<i32> {
        self.0.state.lock().temperature
    }

    /// The zone's trips.
    pub fn trips(&self) -> Vec<Trip> {
        self.0
            .state
            .lock()
            .trips
            .iter()
            .map(|desc| desc.trip)
            .collect()
    }
}

impl Drop for ThermalZone {
    fn drop(&mut self) {
        let zone = &self.0;
        zone.state.lock().enabled = false;
        ZONES.lock().retain(|other| !Arc::ptr_eq(other, zone));
        if let Some(path) = zone.node.as_deref() {
            ZONE_NODES.lock().retain(|(other, _)| other != path);
        }
        unbind(zone, None);
        let _ = sysfs::remove(&rust_alloc::format!(
            "class/thermal/thermal_zone{}",
            zone.id
        ));
    }
}

/// A cooling device; dropping it unregisters it.
pub struct CoolingDevice(Arc<CdevInner>);

impl CoolingDevice {
    /// Register a cooling device of type `name` (`cpufreq-cpu0`) for the
    /// device tree node `node` that cooling maps name
    /// (`thermal_of_cooling_device_register`), and bind it to their trips.
    pub fn of_register(
        node: Option<&FwNode>,
        name: &str,
        ops: Arc<dyn CoolingOps>,
    ) -> Result<CoolingDevice> {
        let max_state = ops.get_max_state()?;
        let state = ops.get_cur_state().unwrap_or(0);
        let cdev = {
            let mut cdevs = CDEVS.lock();
            let id = lowest_free(cdevs.iter().map(|cdev| cdev.id));
            let cdev = Arc::new(CdevInner {
                id,
                name: String::from(name),
                node: node.map(|node| String::from(node.path())),
                ops,
                max_state,
                state: Mutex::__new(CdevState {
                    targets: Vec::new(),
                    updated: true,
                    state,
                }),
            });
            cdevs.push(cdev.clone());
            cdev
        };
        let zones: Vec<Arc<ZoneInner>> = ZONES.lock().clone();
        for zone in &zones {
            bind(zone, &cdev);
            zone_update(zone);
        }
        add_cdev_files(&cdev);
        Ok(CoolingDevice(cdev))
    }

    /// The device's number (`cooling_deviceN`).
    pub fn id(&self) -> u32 {
        self.0.id
    }

    /// The state the thermal core last set.
    pub fn state(&self) -> u64 {
        self.0.state.lock().state
    }
}

impl Drop for CoolingDevice {
    fn drop(&mut self) {
        let cdev = &self.0;
        CDEVS.lock().retain(|other| !Arc::ptr_eq(other, cdev));
        let zones: Vec<Arc<ZoneInner>> = ZONES.lock().clone();
        for zone in &zones {
            unbind(zone, Some(cdev));
        }
        let _ = sysfs::remove(&rust_alloc::format!(
            "class/thermal/cooling_device{}",
            cdev.id
        ));
    }
}

/// A zone's or cooling device's attribute: a function of the object.
struct Attr<T: Send + Sync> {
    object: Weak<T>,
    show: fn(&T) -> String,
    store: Option<fn(&T, &str) -> Result>,
}

impl<T: Send + Sync> Attribute for Attr<T> {
    fn show(&self) -> String {
        self.object
            .upgrade()
            .map_or_else(String::new, |object| (self.show)(&object))
    }

    fn store(&self, text: &str) -> core::result::Result<(), kestrel_vfs::Errno> {
        let (Some(object), Some(store)) = (self.object.upgrade(), self.store) else {
            return Err(kestrel_vfs::Errno::EACCES);
        };
        store(&object, text).map_err(|error: Error| kestrel_vfs::Errno((-error.to_errno()) as u16))
    }
}

fn attr<T: Send + Sync + 'static>(
    path: &str,
    object: &Arc<T>,
    show: fn(&T) -> String,
    store: Option<fn(&T, &str) -> Result>,
) {
    let mode = if store.is_some() { 0o644 } else { 0o444 };
    let attribute = Arc::new(Attr {
        object: Arc::downgrade(object),
        show,
        store,
    });
    if let Err(error) = sysfs::create_file(path, mode, attribute) {
        crate::pr_warn!("thermal: {path}: {error:?}\n");
    }
}

fn add_zone_files(zone: &Arc<ZoneInner>) {
    let dir = rust_alloc::format!("class/thermal/thermal_zone{}", zone.id);
    attr(
        &rust_alloc::format!("{dir}/type"),
        zone,
        |zone| rust_alloc::format!("{}\n", zone.name),
        None,
    );
    attr(
        &rust_alloc::format!("{dir}/temp"),
        zone,
        |zone| match zone.ops.get_temp() {
            Ok(temperature) => rust_alloc::format!("{temperature}\n"),
            Err(_) => String::new(),
        },
        None,
    );
    attr(
        &rust_alloc::format!("{dir}/mode"),
        zone,
        |zone| {
            String::from(if zone.state.lock().enabled {
                "enabled\n"
            } else {
                "disabled\n"
            })
        },
        None,
    );
    attr(
        &rust_alloc::format!("{dir}/policy"),
        zone,
        |_| String::from("step_wise\n"),
        None,
    );
    attr(
        &rust_alloc::format!("{dir}/available_policies"),
        zone,
        |_| String::from("step_wise\n"),
        None,
    );
    let count = zone.state.lock().trips.len();
    for index in 0..count {
        for (suffix, show) in [
            (
                "temp",
                (|trip: &Trip| rust_alloc::format!("{}\n", trip.temperature))
                    as fn(&Trip) -> String,
            ),
            ("type", |trip: &Trip| {
                rust_alloc::format!("{}\n", trip.kind.name())
            }),
            ("hyst", |trip: &Trip| {
                rust_alloc::format!("{}\n", trip.hysteresis)
            }),
        ] {
            let attribute = Arc::new(TripAttr {
                zone: Arc::downgrade(zone),
                index,
                show,
            });
            let path = rust_alloc::format!("{dir}/trip_point_{index}_{suffix}");
            if let Err(error) = sysfs::create_file(&path, 0o444, attribute) {
                crate::pr_warn!("thermal: {path}: {error:?}\n");
            }
        }
    }
}

struct TripAttr {
    zone: Weak<ZoneInner>,
    index: usize,
    show: fn(&Trip) -> String,
}

impl Attribute for TripAttr {
    fn show(&self) -> String {
        let Some(zone) = self.zone.upgrade() else {
            return String::new();
        };
        let trip = zone
            .state
            .lock()
            .trips
            .get(self.index)
            .map(|desc| desc.trip);
        trip.map_or_else(String::new, |trip| (self.show)(&trip))
    }
}

fn add_cdev_files(cdev: &Arc<CdevInner>) {
    let dir = rust_alloc::format!("class/thermal/cooling_device{}", cdev.id);
    attr(
        &rust_alloc::format!("{dir}/type"),
        cdev,
        |cdev| rust_alloc::format!("{}\n", cdev.name),
        None,
    );
    attr(
        &rust_alloc::format!("{dir}/max_state"),
        cdev,
        |cdev| rust_alloc::format!("{}\n", cdev.max_state),
        None,
    );
    attr(
        &rust_alloc::format!("{dir}/cur_state"),
        cdev,
        |cdev| match cdev.ops.get_cur_state() {
            Ok(state) => rust_alloc::format!("{state}\n"),
            Err(_) => String::new(),
        },
        // `cur_state_store`: root sets a state; the governor may change
        // it again at the zone's next update.
        Some(|cdev, text| {
            let state: u64 = text.trim().parse().map_err(|_| EINVAL)?;
            if state > cdev.max_state {
                return Err(EINVAL);
            }
            cdev.ops.set_cur_state(state)?;
            cdev.state.lock().state = state;
            Ok(())
        }),
    );
}

/// The task that polls the zones that are due (on the machine; host tests
/// call [`run_due_polls`]).
mod poller {
    use super::*;

    static STARTED: AtomicBool = AtomicBool::new(false);
    static KICKED: AtomicBool = AtomicBool::new(false);

    #[cfg(target_os = "none")]
    static WAKE: crate::sync::WaitQueue = crate::sync::WaitQueue::new();

    /// A zone wants polling: make sure the task runs and looks again.
    pub(super) fn kick() {
        KICKED.store(true, Ordering::Release);
        #[cfg(target_os = "none")]
        {
            if !STARTED.swap(true, Ordering::AcqRel) {
                let spawned = kestrel_sched::spawn("thermal", run);
                if spawned.is_none() {
                    STARTED.store(false, Ordering::Release);
                }
            }
            WAKE.wake_all();
        }
        #[cfg(not(target_os = "none"))]
        let _ = &STARTED;
    }

    #[cfg(target_os = "none")]
    fn run() {
        loop {
            KICKED.store(false, Ordering::Release);
            let wait = run_due_polls().unwrap_or(Delta::from_millis(1000));
            let _ = WAKE.wait_until_timeout(wait, || KICKED.load(Ordering::Acquire).then_some(()));
        }
    }
}

#[cfg(test)]
mod tests;
