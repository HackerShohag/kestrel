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
//!
//! The lists are the kernel's. A driver may run in a domain of its own
//! ([`AnyDriver::isolated`], [`BusType::life`]): its binding is made and
//! ended inside, and so are the devices its driver makes, whose drivers run
//! in the same domain. When the domain fails, both are forgotten before its
//! heap goes ([`crate::isolation`]); whoever holds the bus's lock may look
//! at every device on the list, and one that leaves the lock takes a hold
//! on the life along ([`Found`]).

use core::sync::atomic::{AtomicBool, Ordering};

use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use super::Binding;
use crate::device::DeviceInner;
use crate::device::property::FwNode;
use crate::error::{EIO, ENODEV, ENXIO, EPROBE_DEFER, Result};
use crate::isolation::{Held, Hold, Life, outside};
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
    /// The life of the domain that a driver of the device runs in if it is
    /// one that does; `None` when drivers do not run in domains.
    fn life(base: &Self::Base) -> Option<Life> {
        let _ = base;
        None
    }
    /// The device's driver, which ran in a domain, was unbound or did not
    /// bind: nothing of the domain is needed any more.
    fn vacated(base: &Self::Base) {
        let _ = base;
    }
    /// The domain of the device's driver failed: forget what the bus has of
    /// it, without running destructors.
    fn failed(base: &Self::Base) {
        let _ = base;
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
    /// Whether it runs in a domain of its own, on a bus whose devices may
    /// have one.
    fn isolated(&self) -> bool {
        false
    }
    #[doc(hidden)]
    fn bind(&self, base: B::Base, id: Option<usize>) -> Result<Binding>;
}

/// One device on a bus.
struct Entry<B: BusType> {
    /// Made in the domain of the parent's driver, if that is in one.
    base: Held<B::Base>,
    node: Option<FwNode>,
    /// The device whose driver made this one, if any.
    parent: Option<Arc<DeviceInner>>,
    /// The driver bound to it and the binding, if any.
    bound: Option<(&'static str, Held<Binding>)>,
    /// A probe is running for it.
    probing: bool,
    /// The only driver that may bind it, matched by name alone
    /// (Linux's `driver_override`).
    driver_override: Option<&'static str>,
}

impl<B: BusType> Entry<B> {
    fn device(&self) -> &Arc<DeviceInner> {
        B::device(self.base.get())
    }

    /// The device for use without the bus's lock; `None` if the domain it
    /// was made in has failed, and it is about to go.
    fn find(&self) -> Option<Found<B>> {
        let hold = match self.base.life() {
            None => None,
            Some(life) => Some(life.hold()?),
        };
        Some(Found {
            base: self.base.get().clone(),
            _hold: hold,
        })
    }
}

/// A device that is used without the bus's lock. Dropped without it, too:
/// the last hold on a life that is over ends it, which takes the lock.
struct Found<B: BusType> {
    // Dropped in this order.
    base: B::Base,
    _hold: Option<Hold>,
}

impl<B: BusType> Found<B> {
    fn device(&self) -> &Arc<DeviceInner> {
        B::device(&self.base)
    }
}

/// End `binding`, inside the driver's domain if it has one.
fn finish(binding: Held<Binding>) {
    binding.enter(Binding::finish);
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
    /// Of the driver that adds them.
    life: Option<Life>,
}

impl<B: BusType> Adder<'_, B> {
    /// Whether a device is called `name` already.
    pub(crate) fn taken(&self, name: &CStr) -> bool {
        self.devices
            .iter()
            .any(|entry| entry.device().name() == name)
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
            base: Held::new(base, self.life.clone()),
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
        let life = Life::current();
        outside(|| {
            if !self.listed.swap(true, Ordering::AcqRel) {
                BUSES.lock().push(self);
            }
            let mut state = self.state.lock();
            add(&mut Adder {
                devices: &mut state.devices,
                life,
            })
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
            .filter_map(|entry| {
                let binding = &entry.bound.as_ref()?.1;
                binding.get().shutdown_hook(binding.life().cloned())
            })
            .collect()
    }

    /// Run the shutdown hooks of this bus's bound devices, as
    /// [`device_shutdown`] does for every bus.
    pub fn shutdown(&self) {
        for hook in self.shutdown_hooks() {
            hook.visit(|hook| hook());
        }
    }

    /// Add `driver` and offer it the unbound devices.
    pub fn register(&'static self, driver: &'static dyn AnyDriver<B>) {
        self.state.lock().drivers.push(driver);
        self.probe_all();
    }

    /// Unbind every device of the driver called `name` and remove it.
    pub fn unregister(&'static self, name: &str) {
        let bindings: Vec<(Found<B>, Held<Binding>)> = {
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
                .filter_map(|entry| Some((entry.find()?, entry.bound.take()?.1)))
                .collect()
        };
        for (found, binding) in bindings {
            self.end(found, binding);
        }
    }

    /// Unbind the device called `name` from its driver. False if no
    /// driver was bound to it.
    pub fn unbind(&'static self, name: &CStr) -> bool {
        let bound = {
            let mut state = self.state.lock();
            state
                .devices
                .iter_mut()
                .find(|entry| entry.device().name() == name)
                .and_then(|entry| Some((entry.find()?, entry.bound.take()?.1)))
        };
        match bound {
            Some((found, binding)) => {
                self.end(found, binding);
                true
            }
            None => false,
        }
    }

    /// End the binding of a device whose entry has let go of it.
    fn end(&'static self, found: Found<B>, binding: Held<Binding>) {
        let own_domain = binding.life().is_some() && found._hold.is_none();
        // Children first: their drivers may still use the parent.
        remove_children_everywhere(found.device());
        finish(binding);
        if own_domain {
            B::vacated(&found.base);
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
            .find(|entry| entry.device().name() == name)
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
                    entry.device().name().to_cstring().ok()?,
                    entry.node.clone().map(ARef::from_owned),
                    entry.bound.as_ref().map(|(driver, _)| *driver),
                ))
            })
            .collect()
    }

    /// The device called `name`, unless it was made in a domain, where it
    /// stays.
    pub(crate) fn base(&self, name: &CStr) -> Option<B::Base> {
        self.state
            .lock()
            .devices
            .iter()
            .find(|entry| entry.base.life().is_none() && entry.device().name() == name)
            .map(|entry| entry.base.get().clone())
    }

    /// Whether a driver is bound to `dev`; `None` while one probes it.
    #[cfg(target_os = "none")]
    pub(crate) fn is_bound(&self, dev: &Arc<DeviceInner>) -> Option<bool> {
        let state = self.state.lock();
        let entry = state
            .devices
            .iter()
            .find(|entry| Arc::ptr_eq(entry.device(), dev));
        entry.map_or(Some(false), |entry| {
            (!entry.probing).then_some(entry.bound.is_some())
        })
    }

    /// Unbind and remove `dev` (and the devices its driver made, on
    /// every bus), as Linux's `device_unregister`.
    pub(crate) fn remove(&'static self, dev: &Arc<DeviceInner>) {
        outside(|| {
            remove_children_everywhere(dev);
            let entry = {
                let mut state = self.state.lock();
                let index = state
                    .devices
                    .iter()
                    .position(|entry| Arc::ptr_eq(entry.device(), dev));
                index.map(|index| state.devices.remove(index))
            };
            // The binding before the device, and both without the lock.
            if let Some(mut entry) = entry
                && let Some((_, binding)) = entry.bound.take()
            {
                finish(binding);
            }
        })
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
                    .filter(|entry| {
                        entry
                            .parent
                            .as_ref()
                            .is_some_and(|p| Arc::ptr_eq(p, parent))
                    })
                    // Not those of a domain that failed: they go with it.
                    .find_map(Entry::find)
            };
            let Some(child) = child else {
                return;
            };
            self.remove(child.device());
        }
    }

    /// `life` has come to its end: forget the devices made in it and the
    /// bindings of its drivers.
    fn forget(&self, life: &Life) {
        let (mut devices, mut bindings) = (Vec::new(), Vec::new());
        {
            let mut state = self.state.lock();
            let entries = core::mem::take(&mut state.devices);
            for mut entry in entries {
                if entry
                    .bound
                    .as_ref()
                    .is_some_and(|(_, binding)| binding.life() == Some(life))
                {
                    bindings.extend(entry.bound.take());
                }
                if entry.base.life() == Some(life) {
                    devices.push(entry.base);
                } else {
                    state.devices.push(entry);
                }
            }
        }
        bindings
            .into_iter()
            .for_each(|(_, binding)| binding.forget());
        devices.into_iter().for_each(Held::forget);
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
            entry.device().name().to_cstring().ok()?,
            entry.bound.is_some(),
        ))
    }

    /// Bind drivers to devices until nothing more binds; then the
    /// suppliers whose consumers are now all bound get their
    /// `sync_state`.
    pub(crate) fn probe_all(&'static self) {
        outside(|| {
            let mut bound_any = false;
            while self.probe_round() {
                bound_any = true;
            }
            if bound_any {
                super::sync_state::check();
            }
        })
    }

    /// Offer each unbound device to the drivers once: whether one bound.
    fn probe_round(&'static self) -> bool {
        let mut progress = false;
        let candidates: Vec<Candidate<B>> = {
            let mut state = self.state.lock();
            state
                .devices
                .iter_mut()
                .enumerate()
                .filter(|(_, entry)| entry.bound.is_none() && !entry.probing)
                .filter_map(|(index, entry)| {
                    let found = entry.find()?;
                    entry.probing = true;
                    Some(Candidate {
                        index,
                        found,
                        life: entry.base.life().cloned(),
                        node: entry.node.clone(),
                        driver_override: entry.driver_override,
                    })
                })
                .collect()
        };
        let drivers = self.state.lock().drivers.clone();
        for candidate in candidates {
            let bound = candidate.probe(&drivers);
            let device = candidate.found.device();
            let mut state = self.state.lock();
            // Devices are only removed by unbinding their parent, which
            // cannot happen while the parent's driver is still binding
            // it; but a parent unbound from another CPU could have
            // shifted the list, so find the entry again.
            let index = candidate.index;
            let at = match state.devices.get(index) {
                Some(entry) if Arc::ptr_eq(entry.device(), device) => Some(index),
                _ => state
                    .devices
                    .iter()
                    .position(|entry| Arc::ptr_eq(entry.device(), device)),
            };
            let Some(at) = at else {
                // Removed while it probed: end the binding unlocked.
                drop(state);
                if let Some((_, binding)) = bound {
                    finish(binding);
                }
                continue;
            };
            let entry = &mut state.devices[at];
            entry.probing = false;
            // A driver whose domain failed right after it bound may have been
            // forgotten already. One that fails from here on will be: its
            // life is over before `forget` asks for the lock held here.
            let mut late = None;
            if let Some((driver, binding)) = bound {
                if binding.life().is_some_and(Life::is_over) {
                    late = Some(binding);
                } else {
                    crate::print::print(
                        Level::Info,
                        B::NAME,
                        format_args!(
                            "{}: bound to {}\n",
                            crate::fmt::Adapter(device.name()),
                            driver
                        ),
                    );
                    entry.bound = Some((driver, binding));
                    progress = true;
                }
            }
            drop(state);
            if let Some(binding) = late {
                binding.forget();
            }
        }
        progress
    }
}

/// An unbound device that is being offered to the drivers.
struct Candidate<B: BusType> {
    index: usize,
    found: Found<B>,
    /// The domain it was made in, where its driver runs as well.
    life: Option<Life>,
    node: Option<FwNode>,
    driver_override: Option<&'static str>,
}

impl<B: BusType> Candidate<B> {
    /// Offer it to `drivers` in turn; the one that binds it. No lock is
    /// held.
    fn probe(
        &self,
        drivers: &[&'static dyn AnyDriver<B>],
    ) -> Option<(&'static str, Held<Binding>)> {
        let base = &self.found.base;
        for &driver in drivers {
            let id = match (self.driver_override, &self.node) {
                (Some(only), _) if only == driver.name() => None,
                (Some(_), _) => continue,
                (None, Some(node)) => match driver.match_node(node) {
                    Some(id) => Some(id),
                    None => continue,
                },
                (None, None) => match driver.match_base(base) {
                    Some(id) => Some(id),
                    None if driver.match_name(B::match_name(base)) => None,
                    None => continue,
                },
            };
            match self.bind(driver, id) {
                Ok(binding) => return Some((driver.name(), binding)),
                Err(error) if error == EPROBE_DEFER => return None,
                Err(error) if error == ENODEV || error == ENXIO => {}
                Err(error) => {
                    crate::print::print(
                        Level::Warning,
                        B::NAME,
                        format_args!(
                            "{}: probe of {} failed: {:?}\n",
                            driver.name(),
                            crate::fmt::Adapter(B::device(base).name()),
                            error
                        ),
                    );
                }
            }
        }
        None
    }

    fn bind(&self, driver: &'static dyn AnyDriver<B>, id: Option<usize>) -> Result<Held<Binding>> {
        let base = self.found.base.clone();
        if let Some(life) = &self.life {
            // A device made by a driver in a domain.
            let binding = life
                .call(move || driver.bind(base, id))
                .map_err(|_| EIO)??;
            return Ok(Held::new(binding, Some(life.clone())));
        }
        let Some(life) = driver.isolated().then(|| B::life(&base)).flatten() else {
            return Ok(Held::new(driver.bind(base, id)?, None));
        };
        if life.is_over() {
            // It failed, and is not to be used until it is restarted.
            return Err(EPROBE_DEFER);
        }
        let (over, root) = (life.clone(), base.clone());
        life.on_end(move || {
            let buses = BUSES.lock().clone();
            for bus in buses {
                bus.forget(&over);
            }
            B::device(&root).forget_driver();
            B::failed(&root);
        });
        let theirs = base.clone();
        let result = life
            .call(move || driver.bind(theirs, id))
            .map_err(|_| EIO)
            .flatten();
        match result {
            Ok(binding) => Ok(Held::new(binding, Some(life))),
            Err(error) => {
                if !life.is_over() {
                    B::vacated(&base);
                }
                Err(error)
            }
        }
    }
}

/// A bus as the list of buses sees it.
trait AnyBus: Sync {
    fn remove_children(&'static self, parent: &Arc<DeviceInner>);
    fn device_of(&self, node: &FwNode) -> Option<(CString, bool)>;
    fn shutdown_hooks(&self) -> Vec<crate::driver::ShutdownHook>;
    fn forget(&self, life: &Life);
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

    fn forget(&self, life: &Life) {
        Bus::forget(self, life)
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
            hook.visit(|hook| hook());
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
    outside(|| {
        let buses = BUSES.lock().clone();
        for bus in buses {
            bus.remove_children(parent);
        }
    })
}

#[cfg(test)]
mod tests;
