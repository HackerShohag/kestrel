// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! What every bus does with its devices and drivers: matching them,
//! binding, deferred probing, and removing a device's children.
//!
//! A bus type ([`BusType`]) says what it keeps of each device; the
//! platform bus keeps register ranges and interrupts, the SPMI bus a
//! slave ID. Everything else is here, as in Linux's driver core: a probe
//! that fails with `EPROBE_DEFER` is retried whenever another device gets
//! bound, and a driver runs with no bus lock held.
//!
//! Devices made of a device's child nodes (Linux's
//! `devm_of_platform_populate`, an SPMI controller's slaves, an I2C
//! adapter's clients) may sit on another bus than their parent. So every
//! bus that has devices is listed, and unbinding a device removes its
//! children from all of them.

use core::sync::atomic::{AtomicBool, Ordering};

use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use super::Binding;
use crate::device::DeviceInner;
use crate::device::property::FwNode;
use crate::error::{ENODEV, ENXIO, EPROBE_DEFER, Result};
use crate::print::Level;
use crate::str::{CStr, CString};
use crate::sync::aref::ARef;

/// A kind of bus.
pub trait BusType: 'static {
    /// The bus's name, as messages about its devices start with.
    const NAME: &'static str;
    /// What the bus keeps of each device, and gives its drivers to bind.
    type Base: Clone + Send + Sync + 'static;
    /// The device below `base`.
    fn device(base: &Self::Base) -> &Arc<DeviceInner>;
    /// The name a device without a node is matched to drivers by: its
    /// own name on most buses; an I2C client's type, as Linux matches
    /// them.
    fn match_name(base: &Self::Base) -> &CStr {
        Self::device(base).name()
    }
}

/// A driver as its bus sees it.
pub trait AnyDriver<B: BusType>: Sync {
    /// The driver's name.
    fn name(&self) -> &'static str;
    /// Which entry of the driver's table `node` matches.
    fn match_node(&self, node: &FwNode) -> Option<usize>;
    /// Whether it drives the device called `name` that has no node (a
    /// device registered by name, as Linux matches them: by the driver's
    /// name).
    fn match_name(&self, name: &CStr) -> bool {
        name.to_bytes() == self.name().as_bytes()
    }
    /// Which entry of the driver's table a device without a node matches
    /// by what its bus knows of it (a PCI function's vendor, device and
    /// class), before its name is tried.
    fn match_base(&self, base: &B::Base) -> Option<usize> {
        let _ = base;
        None
    }
    #[doc(hidden)]
    fn bind(&self, base: B::Base, id: Option<usize>) -> Result<Binding>;
}

/// One device on a bus.
struct Entry<B: BusType> {
    base: B::Base,
    node: Option<FwNode>,
    /// The device whose driver made this one, if any.
    parent: Option<Arc<DeviceInner>>,
    /// The driver bound to it and the binding, if any.
    bound: Option<(&'static str, Binding)>,
    /// A probe is running for it.
    probing: bool,
    /// The only driver that may bind it, matched by name alone
    /// (Linux's `driver_override`).
    driver_override: Option<&'static str>,
}

/// A device as [`Bus::devices`] lists it: its name, its node if it has
/// one, and the driver bound to it.
pub type DeviceInfo = (CString, Option<ARef<FwNode>>, Option<&'static str>);

struct BusState<B: BusType> {
    devices: Vec<Entry<B>>,
    drivers: Vec<&'static dyn AnyDriver<B>>,
}

/// A bus: its devices and its drivers.
pub struct Bus<B: BusType> {
    state: crate::sync::Mutex<BusState<B>>,
    /// Whether it is in [`BUSES`] yet.
    listed: AtomicBool,
}

impl<B: BusType> Default for Bus<B> {
    fn default() -> Bus<B> {
        Bus::new()
    }
}

/// What a caller adding devices sees of the bus: the names taken, and a
/// place to put the new devices.
pub(crate) struct Adder<'a, B: BusType> {
    devices: &'a mut Vec<Entry<B>>,
}

impl<B: BusType> Adder<'_, B> {
    /// Whether a device is called `name` already.
    pub(crate) fn taken(&self, name: &CStr) -> bool {
        self.devices
            .iter()
            .any(|entry| B::device(&entry.base).name() == name)
    }

    /// Add a device, made of `node` if it has one, by `parent`'s driver
    /// if it has one.
    pub(crate) fn push(
        &mut self,
        base: B::Base,
        node: Option<FwNode>,
        parent: Option<Arc<DeviceInner>>,
    ) {
        self.devices.push(Entry {
            base,
            node,
            parent,
            bound: None,
            probing: false,
            driver_override: None,
        });
    }
}

impl<B: BusType> Bus<B> {
    /// An empty bus.
    pub const fn new() -> Bus<B> {
        Bus {
            state: crate::sync::Mutex::__new(BusState {
                devices: Vec::new(),
                drivers: Vec::new(),
            }),
            listed: AtomicBool::new(false),
        }
    }

    /// Add devices with `add`, which runs with the bus locked; they are
    /// offered to the drivers by the next [`probe_all`](Bus::probe_all).
    pub(crate) fn add<R>(&'static self, add: impl FnOnce(&mut Adder<'_, B>) -> R) -> R {
        if !self.listed.swap(true, Ordering::AcqRel) {
            BUSES.lock().push(self);
        }
        let mut state = self.state.lock();
        add(&mut Adder {
            devices: &mut state.devices,
        })
    }

    /// The shutdown hooks of the bound devices, the newest first; called
    /// with no lock held, as they may take the driver's.
    fn shutdown_hooks(&self) -> Vec<crate::driver::ShutdownHook> {
        let state = self.state.lock();
        state
            .devices
            .iter()
            .rev()
            .filter_map(|entry| entry.bound.as_ref()?.1.shutdown_hook())
            .collect()
    }

    /// Run the shutdown hooks of this bus's bound devices, as
    /// [`device_shutdown`] does for every bus.
    pub fn shutdown(&self) {
        for hook in self.shutdown_hooks() {
            hook();
        }
    }

    /// Add `driver` and offer it the unbound devices.
    pub fn register(&'static self, driver: &'static dyn AnyDriver<B>) {
        self.state.lock().drivers.push(driver);
        self.probe_all();
    }

    /// Unbind every device of the driver called `name` and remove it.
    pub fn unregister(&'static self, name: &str) {
        let bindings: Vec<(Arc<DeviceInner>, Binding)> = {
            let mut state = self.state.lock();
            state.drivers.retain(|driver| driver.name() != name);
            state
                .devices
                .iter_mut()
                .filter(|entry| {
                    entry
                        .bound
                        .as_ref()
                        .is_some_and(|(driver, _)| *driver == name)
                })
                .filter_map(|entry| Some((B::device(&entry.base).clone(), entry.bound.take()?.1)))
                .collect()
        };
        for (dev, binding) in bindings {
            remove_children_everywhere(&dev);
            binding.finish();
        }
    }

    /// Unbind the device called `name` from its driver. False if no
    /// driver was bound to it.
    pub fn unbind(&'static self, name: &CStr) -> bool {
        let binding = {
            let mut state = self.state.lock();
            state
                .devices
                .iter_mut()
                .find(|entry| B::device(&entry.base).name() == name)
                .and_then(|entry| Some((B::device(&entry.base).clone(), entry.bound.take()?)))
        };
        match binding {
            Some((dev, (_, binding))) => {
                // Children first: their drivers may still use the parent.
                remove_children_everywhere(&dev);
                binding.finish();
                true
            }
            None => false,
        }
    }

    /// Let only the driver called `driver` bind the device called `name`
    /// from now on, whatever its node says, or any matching driver again
    /// with `None`: Linux's `driver_override` attribute. A bound driver
    /// stays bound; the next [`reprobe`](Bus::reprobe) after
    /// [`unbind`](Bus::unbind) honours it. False if there is no such
    /// device.
    pub fn set_driver_override(&'static self, name: &CStr, driver: Option<&'static str>) -> bool {
        let mut state = self.state.lock();
        match state
            .devices
            .iter_mut()
            .find(|entry| B::device(&entry.base).name() == name)
        {
            Some(entry) => {
                entry.driver_override = driver;
                true
            }
            None => false,
        }
    }

    /// Offer the unbound devices to the drivers again.
    pub fn reprobe(&'static self) {
        self.probe_all();
    }

    /// The devices: their names, nodes and the drivers bound to them.
    pub fn devices(&self) -> Vec<DeviceInfo> {
        use crate::str::CStrExt;
        self.state
            .lock()
            .devices
            .iter()
            .filter_map(|entry| {
                Some((
                    B::device(&entry.base).name().to_cstring().ok()?,
                    entry.node.clone().map(ARef::from_owned),
                    entry.bound.as_ref().map(|(driver, _)| *driver),
                ))
            })
            .collect()
    }

    /// The device called `name`.
    pub(crate) fn base(&self, name: &CStr) -> Option<B::Base> {
        self.state
            .lock()
            .devices
            .iter()
            .find(|entry| B::device(&entry.base).name() == name)
            .map(|entry| entry.base.clone())
    }

    /// Unbind and remove `dev` (and the devices its driver made, on
    /// every bus), as Linux's `device_unregister`.
    pub(crate) fn remove(&'static self, dev: &Arc<DeviceInner>) {
        remove_children_everywhere(dev);
        let binding = {
            let mut state = self.state.lock();
            let index = state
                .devices
                .iter()
                .position(|entry| Arc::ptr_eq(B::device(&entry.base), dev));
            index.and_then(|index| state.devices.remove(index).bound)
        };
        if let Some((_, binding)) = binding {
            binding.finish();
        }
    }

    /// Unbind and remove the devices on this bus made by `parent`'s
    /// driver, and theirs on every bus.
    fn remove_children(&'static self, parent: &Arc<DeviceInner>) {
        loop {
            let child = {
                let state = self.state.lock();
                state
                    .devices
                    .iter()
                    .find(|entry| {
                        entry
                            .parent
                            .as_ref()
                            .is_some_and(|p| Arc::ptr_eq(p, parent))
                    })
                    .map(|entry| B::device(&entry.base).clone())
            };
            let Some(child) = child else {
                return;
            };
            self.remove(&child);
        }
    }

    /// The device made of `node`, if it is on this bus: its name and
    /// whether a driver is bound to it.
    fn device_of(&self, node: &FwNode) -> Option<(CString, bool)> {
        use crate::str::CStrExt;
        let state = self.state.lock();
        let mut made = state
            .devices
            .iter()
            .filter(|entry| entry.node.as_ref() == Some(node));
        let entry = made
            .clone()
            .find(|entry| entry.bound.is_some())
            .or_else(|| made.next())?;
        Some((
            B::device(&entry.base).name().to_cstring().ok()?,
            entry.bound.is_some(),
        ))
    }

    /// Bind drivers to devices until nothing more binds; then the
    /// suppliers whose consumers are now all bound get their
    /// `sync_state`.
    pub(crate) fn probe_all(&'static self) {
        let mut bound_any = false;
        loop {
            let mut progress = false;
            type Candidate<B> = (
                usize,
                <B as BusType>::Base,
                Option<FwNode>,
                Option<&'static str>,
            );
            let candidates: Vec<Candidate<B>> = {
                let mut state = self.state.lock();
                state
                    .devices
                    .iter_mut()
                    .enumerate()
                    .filter(|(_, entry)| entry.bound.is_none() && !entry.probing)
                    .map(|(index, entry)| {
                        entry.probing = true;
                        (
                            index,
                            entry.base.clone(),
                            entry.node.clone(),
                            entry.driver_override,
                        )
                    })
                    .collect()
            };
            let drivers = self.state.lock().drivers.clone();
            for (index, base, node, driver_override) in candidates {
                let name = B::device(&base).name();
                let match_name = B::match_name(&base);
                let mut bound = None;
                for driver in &drivers {
                    let id = match (driver_override, &node) {
                        (Some(only), _) if only == driver.name() => None,
                        (Some(_), _) => continue,
                        (None, Some(node)) => match driver.match_node(node) {
                            Some(id) => Some(id),
                            None => continue,
                        },
                        (None, None) => match driver.match_base(&base) {
                            Some(id) => Some(id),
                            None if driver.match_name(match_name) => None,
                            None => continue,
                        },
                    };
                    // The driver runs with no lock held.
                    match driver.bind(base.clone(), id) {
                        Ok(binding) => {
                            bound = Some((driver.name(), binding));
                            break;
                        }
                        Err(error) if error == EPROBE_DEFER => break,
                        Err(error) if error == ENODEV || error == ENXIO => {}
                        Err(error) => {
                            crate::print::print(
                                Level::Warning,
                                B::NAME,
                                format_args!(
                                    "{}: probe of {} failed: {:?}\n",
                                    driver.name(),
                                    crate::fmt::Adapter(name),
                                    error
                                ),
                            );
                        }
                    }
                }
                let mut state = self.state.lock();
                // Devices are only removed by unbinding their parent, which
                // cannot happen while the parent's driver is still binding
                // it; but a parent unbound from another CPU could have
                // shifted the list, so find the entry again.
                let at = match state.devices.get(index) {
                    Some(entry) if Arc::ptr_eq(B::device(&entry.base), B::device(&base)) => {
                        Some(index)
                    }
                    _ => state
                        .devices
                        .iter()
                        .position(|entry| Arc::ptr_eq(B::device(&entry.base), B::device(&base))),
                };
                let Some(at) = at else {
                    // Removed while it probed: drop the binding unlocked.
                    drop(state);
                    if let Some((_, binding)) = bound {
                        binding.finish();
                    }
                    continue;
                };
                let entry = &mut state.devices[at];
                entry.probing = false;
                if let Some((driver, binding)) = bound {
                    crate::print::print(
                        Level::Info,
                        B::NAME,
                        format_args!("{}: bound to {}\n", crate::fmt::Adapter(name), driver),
                    );
                    entry.bound = Some((driver, binding));
                    progress = true;
                }
            }
            if !progress {
                if bound_any {
                    super::sync_state::check();
                }
                return;
            }
            bound_any = true;
        }
    }
}

/// A bus as the list of buses sees it.
trait AnyBus: Sync {
    fn remove_children(&'static self, parent: &Arc<DeviceInner>);
    fn device_of(&self, node: &FwNode) -> Option<(CString, bool)>;
    fn shutdown_hooks(&self) -> Vec<crate::driver::ShutdownHook>;
}

impl<B: BusType> AnyBus for Bus<B> {
    fn shutdown_hooks(&self) -> Vec<crate::driver::ShutdownHook> {
        Bus::shutdown_hooks(self)
    }

    fn remove_children(&'static self, parent: &Arc<DeviceInner>) {
        Bus::remove_children(self, parent)
    }

    fn device_of(&self, node: &FwNode) -> Option<(CString, bool)> {
        Bus::device_of(self, node)
    }
}

/// Bring every bound device into a safe state before the machine
/// restarts or goes off (Linux's `device_shutdown`): the bus's hook of
/// each, the newest device first, so children before their parents. The
/// devices stay bound; nothing runs after this but the machine's end.
pub fn device_shutdown() {
    let buses: Vec<&'static dyn AnyBus> = BUSES.lock().clone();
    for bus in buses.iter().rev() {
        for hook in bus.shutdown_hooks() {
            hook();
        }
    }
}

/// Every bus that has had devices.
static BUSES: crate::sync::SpinLock<Vec<&'static dyn AnyBus>> =
    crate::sync::SpinLock::__new(Vec::new());

/// The device made of `node`, on whichever bus it is: its name and
/// whether a driver is bound to it. A test may have made a bus of its own
/// from the same tree, so a bound device made of the node wins over the
/// others.
pub(crate) fn device_of_node(node: &FwNode) -> Option<(CString, bool)> {
    let buses = BUSES.lock().clone();
    let mut found = None;
    for (name, bound) in buses.iter().filter_map(|bus| bus.device_of(node)) {
        if bound {
            return Some((name, true));
        }
        found.get_or_insert((name, false));
    }
    found
}

/// Unbind and remove the devices `parent`'s driver made, on every bus.
pub(crate) fn remove_children_everywhere(parent: &Arc<DeviceInner>) {
    let buses = BUSES.lock().clone();
    for bus in buses {
        bus.remove_children(parent);
    }
}

#[cfg(test)]
mod tests;
