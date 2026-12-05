// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Platform devices: the devices a device tree lists, and their drivers.
//!
//! [`Bus::populate`] makes a device for each node with a `compatible`
//! string at the top of the tree, in bus nodes (`simple-bus` and the
//! like), under `/firmware` and under `/reserved-memory`, as Linux does.
//! Each gets its register ranges (from `reg`, translated through the
//! buses' `ranges`) and interrupts (from `interrupts`).
//!
//! Drivers implement [`Driver`] and are declared with
//! [`module_platform_driver!`](crate::module_platform_driver). The bus
//! offers every unbound device to every driver whose table matches; a
//! probe that fails with `EPROBE_DEFER` is retried whenever another
//! device gets bound, as in Linux.

use core::fmt;
use core::marker::PhantomData;
use core::pin::pin;

use kestrel_core::fdt::{Fdt, Node};
use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use crate::device::property::FwNode;
use crate::device::{self, Bound, Core, DeviceContext, DeviceInner, Family, Normal};
use crate::driver::{Binding, report};
use crate::error::{ENODEV, ENXIO, EPROBE_DEFER, Error, Result};
use crate::init::PinInit;
use crate::io::Resource;
use crate::io::mem::IoRequest;
use crate::irq::{self, IrqRequest, Source};
use crate::str::{CStr, CString};
use crate::sync::aref::{ARef, AlwaysRefCounted};
use crate::{acpi, of};

/// An interrupt of a device as the firmware gives it.
enum IrqSpec {
    /// Routed directly (the GIC, a PC's legacy interrupts).
    Source(Source),
    /// An interrupt of another controller, mapped through its interrupt
    /// domain when the driver asks for it.
    Of {
        controller: FwNode,
        specifier: Vec<u32>,
    },
}

/// What a platform device is made of.
struct PlatformInner {
    resources: Vec<Resource>,
    irqs: Vec<IrqSpec>,
    irq_names: Vec<CString>,
    /// The bus the device is on, for the devices it makes of its children.
    bus: &'static Bus,
}

/// The base of every context's platform device.
#[doc(hidden)]
#[derive(Clone)]
pub struct PlatformBase {
    dev: Arc<DeviceInner>,
    platform: Arc<PlatformInner>,
}

/// The family of platform devices.
#[doc(hidden)]
pub struct PlatformFamily;

impl Family for PlatformFamily {
    type Base = PlatformBase;
    type At<C: DeviceContext> = Device<C>;
    fn base_of<C: DeviceContext>(at: &Device<C>) -> &PlatformBase {
        C::base::<PlatformFamily>(&at.lower)
    }
    fn make<C: DeviceContext>(base: PlatformBase) -> Device<C> {
        Device {
            dev: device::Device::from_inner(base.dev.clone()),
            lower: C::make::<PlatformFamily>(base),
        }
    }
}

/// A platform device.
pub struct Device<Ctx: DeviceContext = Normal> {
    lower: Ctx::Repr<PlatformFamily>,
    dev: device::Device<Ctx>,
}

crate::__impl_context_deref!(Device, lower);

impl<Ctx: DeviceContext> Device<Ctx> {
    fn base(&self) -> &PlatformBase {
        PlatformFamily::base_of::<Ctx>(self)
    }

    fn platform(&self) -> &PlatformInner {
        &self.base().platform
    }

    /// Register range `index`.
    pub fn resource_by_index(&self, index: u32) -> Option<&Resource> {
        self.platform().resources.get(index as usize)
    }

    /// The register range called `name` in `reg-names`.
    pub fn resource_by_name(&self, name: &CStr) -> Option<&Resource> {
        self.platform()
            .resources
            .iter()
            .find(|resource| resource.name() == Some(name))
    }

    /// How many interrupts the device has.
    pub fn irq_count(&self) -> usize {
        self.platform().irqs.len()
    }
}

impl Device<Bound> {
    /// A request to map register range `index`.
    pub fn io_request_by_index(&self, index: u32) -> Option<IoRequest<'_>> {
        let resource = self.resource_by_index(index)?;
        Some(IoRequest::new(self.as_ref(), resource))
    }

    /// A request to map the register range called `name`.
    pub fn io_request_by_name(&self, name: &CStr) -> Option<IoRequest<'_>> {
        let resource = self.resource_by_name(name)?;
        Some(IoRequest::new(self.as_ref(), resource))
    }

    /// Make devices of the device's child nodes (those with a
    /// `compatible` string), and offer them to the drivers, as Linux's
    /// `devm_of_platform_populate`: they go away when this device's
    /// driver is unbound. Returns how many were made.
    pub fn populate_children(&self) -> Result<usize> {
        let node = self.as_ref().fwnode().ok_or(ENODEV)?.clone();
        let mut outer = Vec::new();
        let mut ancestors = Vec::new();
        let mut at = node.parent();
        while let Some(ancestor) = at {
            at = ancestor.parent();
            ancestors.push(ancestor);
        }
        // The ranges of the buses above, outermost first, then the node's.
        for ancestor in ancestors.iter().rev().skip(1) {
            match ranges(&ancestor.node()) {
                Some(ranges) => outer.push(ranges),
                None => break,
            }
        }
        if let Some(ranges) = ranges(&node.node()) {
            outer.push(ranges);
        }
        let mut found = Vec::new();
        for child in node.children() {
            if child.node().property("compatible").is_some() && child.node().is_enabled() {
                let resources = resources(&child, &outer);
                found.push(((*child).clone(), resources));
            }
        }
        let count = found.len();
        let bus = self.platform().bus;
        bus.add_found(found, Some(self.base().dev.clone()));
        bus.probe_all();
        Ok(count)
    }

    /// Claim I/O port range `index` (counted among the port ranges), as
    /// Linux drivers do with `platform_get_resource(IORESOURCE_IO)` and
    /// `request_region`.
    pub fn ioport_by_index(&self, index: u32) -> Result<crate::io::port::PortIo<'_>> {
        let resource = self
            .platform()
            .resources
            .iter()
            .filter(|resource| {
                resource
                    .flags()
                    .contains(crate::io::resource::Flags::IORESOURCE_IO)
            })
            .nth(index as usize)
            .ok_or(ENXIO)?;
        crate::io::port::PortIo::claim(self.as_ref(), resource)
    }

    /// Interrupt `index`. `EPROBE_DEFER` while its controller has no
    /// interrupt domain.
    pub fn irq_by_index(&self, index: u32) -> Result<IrqRequest<'_>> {
        let source = match self.platform().irqs.get(index as usize).ok_or(ENXIO)? {
            IrqSpec::Source(source) => *source,
            IrqSpec::Of {
                controller,
                specifier,
            } => irq::domain::of_map(controller, specifier)?,
        };
        Ok(IrqRequest::new(self.as_ref(), source))
    }

    /// Interrupt `index`, if the device has it; the device not having it
    /// is reported the same as for [`irq_by_index`](Device::irq_by_index)
    /// here, but not printed.
    pub fn optional_irq_by_index(&self, index: u32) -> Result<IrqRequest<'_>> {
        self.irq_by_index(index)
    }

    /// The interrupt called `name` in `interrupt-names`.
    pub fn irq_by_name(&self, name: &CStr) -> Result<IrqRequest<'_>> {
        let index = self
            .platform()
            .irq_names
            .iter()
            .position(|entry| **entry == *name)
            .ok_or(ENXIO)?;
        self.irq_by_index(index as u32)
    }

    /// The interrupt called `name`, if the device has it.
    pub fn optional_irq_by_name(&self, name: &CStr) -> Result<IrqRequest<'_>> {
        self.irq_by_name(name)
    }

    /// Run `handler` on interrupt `index`.
    pub fn request_irq_by_index<'a, T: irq::Handler + Send + 'static>(
        &'a self,
        flags: irq::Flags,
        index: u32,
        name: &'static CStr,
        handler: impl PinInit<T, Error> + 'a,
    ) -> impl PinInit<irq::Registration<'a, T>, Error> + 'a {
        crate::init::pin_init_scope(move || {
            let request = self.irq_by_index(index)?;
            Ok(irq::Registration::new(request, flags, name, handler))
        })
    }

    /// Run `handler` on the interrupt called `irq_name`.
    pub fn request_irq_by_name<'a, T: irq::Handler + Send + 'static>(
        &'a self,
        flags: irq::Flags,
        irq_name: &'a CStr,
        name: &'static CStr,
        handler: impl PinInit<T, Error> + 'a,
    ) -> impl PinInit<irq::Registration<'a, T>, Error> + 'a {
        crate::init::pin_init_scope(move || {
            let request = self.irq_by_name(irq_name)?;
            Ok(irq::Registration::new(request, flags, name, handler))
        })
    }

    /// Run threaded `handler` on interrupt `index`.
    pub fn request_threaded_irq_by_index<'a, T: irq::ThreadedHandler + Send + 'static>(
        &'a self,
        flags: irq::Flags,
        index: u32,
        name: &'static CStr,
        handler: impl PinInit<T, Error> + 'a,
    ) -> impl PinInit<irq::ThreadedRegistration<'a, T>, Error> + 'a {
        crate::init::pin_init_scope(move || {
            let request = self.irq_by_index(index)?;
            Ok(irq::ThreadedRegistration::new(
                request, flags, name, handler,
            ))
        })
    }

    /// Run threaded `handler` on the interrupt called `irq_name`.
    pub fn request_threaded_irq_by_name<'a, T: irq::ThreadedHandler + Send + 'static>(
        &'a self,
        flags: irq::Flags,
        irq_name: &'a CStr,
        name: &'static CStr,
        handler: impl PinInit<T, Error> + 'a,
    ) -> impl PinInit<irq::ThreadedRegistration<'a, T>, Error> + 'a {
        crate::init::pin_init_scope(move || {
            let request = self.irq_by_name(irq_name)?;
            Ok(irq::ThreadedRegistration::new(
                request, flags, name, handler,
            ))
        })
    }
}

impl<Ctx: DeviceContext> AsRef<device::Device<Ctx>> for Device<Ctx> {
    fn as_ref(&self) -> &device::Device<Ctx> {
        &self.dev
    }
}

impl Clone for Device {
    fn clone(&self) -> Device {
        PlatformFamily::make::<Normal>(self.base().clone())
    }
}

impl AlwaysRefCounted for Device {}

impl<Ctx: DeviceContext> From<&Device<Ctx>> for ARef<Device> {
    fn from(device: &Device<Ctx>) -> ARef<Device> {
        ARef::from_owned(PlatformFamily::make::<Normal>(device.base().clone()))
    }
}

impl fmt::Debug for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "platform::Device({:?})", self.dev.name())
    }
}

/// A platform driver.
pub trait Driver {
    /// What the driver knows about each device it supports.
    type IdInfo: 'static;

    /// The driver's data for a bound device, which may borrow from the
    /// device for as long as it is bound.
    type Data<'bound>: Send + 'bound;

    /// The device tree identifiers the driver supports.
    const OF_ID_TABLE: Option<of::IdTable<Self::IdInfo>> = None;

    /// The ACPI identifiers the driver supports (nothing matches them on
    /// Kestrel yet).
    const ACPI_ID_TABLE: Option<acpi::IdTable<Self::IdInfo>> = None;

    /// Take over `dev`, which matched the entry with `id_info`.
    fn probe<'bound>(
        dev: &'bound Device<Core<'_>>,
        id_info: Option<&'bound Self::IdInfo>,
    ) -> impl PinInit<Self::Data<'bound>, Error> + 'bound;

    /// Called before the driver's data is dropped when the device is
    /// unbound, while the device can still be used.
    fn unbind<'bound>(dev: &'bound Device<Core<'_>>, this: core::pin::Pin<&Self::Data<'bound>>) {
        let _ = (dev, this);
    }
}

/// A platform driver as the bus sees it.
pub trait AnyDriver: Sync {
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
    #[doc(hidden)]
    fn bind(&self, base: PlatformBase, id: Option<usize>) -> Result<Binding>;
}

/// Turns a [`Driver`] into an [`AnyDriver`].
pub struct Adapter<T: Driver> {
    name: &'static str,
    _driver: PhantomData<fn() -> T>,
}

impl<T: Driver> Adapter<T> {
    /// The adapter for driver `T` called `name`.
    pub const fn new(name: &'static str) -> Adapter<T> {
        Adapter {
            name,
            _driver: PhantomData,
        }
    }
}

impl<T: Driver + 'static> AnyDriver for Adapter<T> {
    fn name(&self) -> &'static str {
        self.name
    }

    fn match_node(&self, node: &FwNode) -> Option<usize> {
        of::match_node(T::OF_ID_TABLE?, node)
    }

    fn bind(&self, base: PlatformBase, id: Option<usize>) -> Result<Binding> {
        let name = self.name;
        Binding::start(move |unbound, outcome| async move {
            base.dev.bind(name);
            let pdev: Device<Core<'static>> = PlatformFamily::make(base.clone());
            // Its pins first, as Linux's driver core does, then its power
            // domain, as Linux's bus does: both for as long as the driver
            // is bound; a missing provider defers the probe.
            let pins = match crate::pinctrl::bind_pins(pdev.as_ref()) {
                Ok(pins) => pins,
                Err(error) => {
                    report::<()>(&outcome, Err(error));
                    base.dev.unbind();
                    return;
                }
            };
            let power_domain = match crate::pm_domain::attach(pdev.as_ref()) {
                Ok(power_domain) => power_domain,
                Err(error) => {
                    report::<()>(&outcome, Err(error));
                    drop(pins);
                    base.dev.unbind();
                    return;
                }
            };
            let data = {
                let info = id.and_then(|index| Some(T::OF_ID_TABLE?.ids().get(index)?.1));
                report(&outcome, T::probe(&pdev, info).__pinned_init())
            };
            let Some(data) = data else {
                drop(power_domain);
                drop(pins);
                base.dev.unbind();
                return;
            };
            if let Some(pins) = &pins
                && let Err(error) = crate::pinctrl::init_done(pins)
            {
                crate::pr_err!(
                    "{}: failed to select the default pin state: {:?}\n",
                    pdev.as_ref().name(),
                    error
                );
            }
            {
                // The data lives in this block: dropped at its end, after
                // `unbind`, before the device is marked unbound.
                let data = pin!(data);
                unbound.await;
                T::unbind(&pdev, data.as_ref());
            }
            drop(power_domain);
            drop(pins);
            base.dev.unbind();
        })
    }
}

/// One device on the bus.
struct Entry {
    base: PlatformBase,
    node: Option<FwNode>,
    /// The device whose driver made this one of a child node, if any.
    parent: Option<Arc<DeviceInner>>,
    /// The driver bound to it and the binding, if any.
    bound: Option<(&'static str, Binding)>,
    /// A probe is running for it.
    probing: bool,
}

/// A device as [`Bus::devices`] lists it: its name, its node if it has
/// one, and the driver bound to it.
pub type DeviceInfo = (CString, Option<ARef<FwNode>>, Option<&'static str>);

/// A platform bus: its devices and its drivers.
pub struct Bus {
    state: crate::sync::Mutex<BusState>,
}

struct BusState {
    devices: Vec<Entry>,
    drivers: Vec<&'static dyn AnyDriver>,
}

/// The kernel's platform bus.
pub static BUS: Bus = Bus::new();

impl Default for Bus {
    fn default() -> Bus {
        Bus::new()
    }
}

impl Bus {
    /// An empty bus.
    pub const fn new() -> Bus {
        Bus {
            state: crate::sync::Mutex::__new(BusState {
                devices: Vec::new(),
                drivers: Vec::new(),
            }),
        }
    }

    /// Make the devices `tree` describes and offer them to the drivers.
    /// Returns how many devices were made.
    pub fn populate(&'static self, tree: Fdt<'static>) -> usize {
        let Some(root) = FwNode::root(tree) else {
            return 0;
        };
        let mut found = Vec::new();
        scan(&root, &mut Vec::new(), &mut found, true);
        let count = found.len();
        self.add_found(found, None);
        self.probe_all();
        count
    }

    fn add_found(
        &'static self,
        found: Vec<(FwNode, Vec<Resource>)>,
        parent: Option<Arc<DeviceInner>>,
    ) {
        let mut state = self.state.lock();
        for (node, resources) in found {
            let name = device_name(&node, &resources, &state.devices);
            let (irqs, irq_names) = interrupts(&node);
            let base = PlatformBase {
                dev: DeviceInner::new(name, Some(node.clone())),
                platform: Arc::new(PlatformInner {
                    resources,
                    irqs,
                    irq_names,
                    bus: self,
                }),
            };
            state.devices.push(Entry {
                base,
                node: Some(node),
                parent: parent.clone(),
                bound: None,
                probing: false,
            });
        }
    }

    /// Unbind and remove the devices made of `parent`'s child nodes, and
    /// theirs, as Linux does when the driver that populated them goes.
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
                    .map(|entry| entry.base.dev.clone())
            };
            let Some(child) = child else {
                return;
            };
            self.remove_children(&child);
            let binding = {
                let mut state = self.state.lock();
                let index = state
                    .devices
                    .iter()
                    .position(|entry| Arc::ptr_eq(&entry.base.dev, &child));
                index.and_then(|index| state.devices.remove(index).bound)
            };
            if let Some((_, binding)) = binding {
                binding.finish();
            }
        }
    }

    /// Add a device that the device tree does not describe, with its
    /// resources and interrupts, as Linux's
    /// `platform_device_register_simple`: drivers called `name` bind it.
    pub fn add_device(&'static self, name: &CStr, resources: Vec<Resource>, irqs: Vec<Source>) {
        {
            let mut state = self.state.lock();
            let name = crate::str::CStrExt::to_cstring(name).expect("names are short");
            let base = PlatformBase {
                dev: DeviceInner::new(name, None),
                platform: Arc::new(PlatformInner {
                    resources,
                    irqs: irqs.into_iter().map(IrqSpec::Source).collect(),
                    irq_names: Vec::new(),
                    bus: self,
                }),
            };
            state.devices.push(Entry {
                base,
                node: None,
                parent: None,
                bound: None,
                probing: false,
            });
        }
        self.probe_all();
    }

    /// Add `driver` and offer it the unbound devices.
    pub fn register(&'static self, driver: &'static dyn AnyDriver) {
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
                .filter_map(|entry| Some((entry.base.dev.clone(), entry.bound.take()?.1)))
                .collect()
        };
        for (dev, binding) in bindings {
            self.remove_children(&dev);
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
                .find(|entry| entry.base.dev_name() == name)
                .and_then(|entry| Some((entry.base.dev.clone(), entry.bound.take()?)))
        };
        match binding {
            Some((dev, (_, binding))) => {
                // Children first: their drivers may still use the parent.
                self.remove_children(&dev);
                binding.finish();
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
                    entry.base.dev_name().to_cstring().ok()?,
                    entry.node.clone().map(ARef::from_owned),
                    entry.bound.as_ref().map(|(driver, _)| *driver),
                ))
            })
            .collect()
    }

    /// A device by name.
    pub fn device(&self, name: &CStr) -> Option<ARef<Device>> {
        self.state
            .lock()
            .devices
            .iter()
            .find(|entry| entry.base.dev_name() == name)
            .map(|entry| ARef::from_owned(PlatformFamily::make::<Normal>(entry.base.clone())))
    }

    /// Bind drivers to devices until nothing more binds.
    fn probe_all(&'static self) {
        loop {
            let mut progress = false;
            let candidates: Vec<(usize, PlatformBase, Option<FwNode>)> = {
                let mut state = self.state.lock();
                state
                    .devices
                    .iter_mut()
                    .enumerate()
                    .filter(|(_, entry)| entry.bound.is_none() && !entry.probing)
                    .map(|(index, entry)| {
                        entry.probing = true;
                        (index, entry.base.clone(), entry.node.clone())
                    })
                    .collect()
            };
            let drivers = self.state.lock().drivers.clone();
            for (index, base, node) in candidates {
                let mut bound = None;
                for driver in &drivers {
                    let id = match &node {
                        Some(node) => match driver.match_node(node) {
                            Some(id) => Some(id),
                            None => continue,
                        },
                        None if driver.match_name(base.dev_name()) => None,
                        None => continue,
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
                            crate::pr_warn!(
                                "{}: probe of {} failed: {:?}\n",
                                driver.name(),
                                base.dev_name(),
                                error
                            );
                        }
                    }
                }
                let mut state = self.state.lock();
                let entry = &mut state.devices[index];
                entry.probing = false;
                if let Some((driver, binding)) = bound {
                    crate::pr_info!("{}: bound to {}\n", base.dev_name(), driver);
                    entry.bound = Some((driver, binding));
                    progress = true;
                }
            }
            if !progress {
                return;
            }
        }
    }
}

impl PlatformBase {
    fn dev_name(&self) -> &CStr {
        self.dev.name()
    }
}

/// How addresses of a bus's children become addresses of its parent:
/// `ranges` entries (child address, parent address, size). `None` maps
/// one to one (an empty `ranges`).
type Ranges = Option<Vec<(u64, u64, u64)>>;

/// Whether `node` is a bus whose children are devices too.
fn is_bus(node: &Node<'_>) -> bool {
    [
        "simple-bus",
        "simple-mfd",
        "isa",
        "arm,amba-bus",
        "simple-pm-bus",
    ]
    .iter()
    .any(|bus| node.is_compatible(bus))
}

/// Collect the devices below `parent`: nodes with a `compatible` string
/// that are enabled, with their translated register ranges. `outer` holds
/// the ranges of the buses above, innermost last.
fn scan(
    parent: &FwNode,
    outer: &mut Vec<Ranges>,
    found: &mut Vec<(FwNode, Vec<Resource>)>,
    top: bool,
) {
    for child in parent.children() {
        let node = child.node();
        let name = node.name();
        let special = top && (name == "firmware" || name == "reserved-memory");
        if special {
            // Their children are devices, addressed like the root's.
            scan(&child, outer, found, false);
            continue;
        }
        if node.property("compatible").is_none() || !node.is_enabled() {
            continue;
        }
        let resources = resources(&child, outer);
        found.push(((*child).clone(), resources));
        if is_bus(&node) {
            let Some(ranges) = ranges(&node) else {
                continue;
            };
            outer.push(ranges);
            scan(&child, outer, found, false);
            outer.pop();
        }
    }
}

/// The `ranges` of bus `node`, or `None` if it has none (its children
/// cannot be reached).
fn ranges(node: &Node<'_>) -> Option<Ranges> {
    let value = node.property("ranges")?;
    if value.is_empty() {
        return Some(None);
    }
    let child_cells = node.u32("#address-cells").unwrap_or(2) as usize;
    let parent_cells = node.parent_address_cells() as usize;
    let size_cells = node.u32("#size-cells").unwrap_or(1) as usize;
    let cells: Vec<u32> = node.cells("ranges").collect();
    let entry = child_cells + parent_cells + size_cells;
    if entry == 0 || child_cells > 2 && parent_cells > 2 {
        return Some(Some(Vec::new()));
    }
    let number = |cells: &[u32]| {
        // Addresses wider than 64 bits (PCI's three cells) keep their low
        // 64 bits.
        cells
            .iter()
            .fold(0u64, |sum, &cell| sum << 32 | u64::from(cell))
    };
    Some(Some(
        cells
            .chunks_exact(entry)
            .map(|chunk| {
                (
                    number(&chunk[..child_cells]),
                    number(&chunk[child_cells..child_cells + parent_cells]),
                    number(&chunk[child_cells + parent_cells..]),
                )
            })
            .collect(),
    ))
}

/// Translate `address` up through `outer`, innermost first. `None` if a
/// bus does not map it.
fn translate(address: u64, size: u64, outer: &[Ranges]) -> Option<u64> {
    outer
        .iter()
        .rev()
        .try_fold(address, |address, ranges| match ranges {
            None => Some(address),
            Some(ranges) => ranges.iter().find_map(|&(child, parent, length)| {
                let offset = address.checked_sub(child)?;
                (offset.checked_add(size)? <= length).then_some(parent + offset)
            }),
        })
}

/// A node's register ranges, translated to physical addresses.
fn resources(node: &FwNode, outer: &[Ranges]) -> Vec<Resource> {
    let names: Vec<&[u8]> = node
        .node()
        .property("reg-names")
        .map(|names| {
            names
                .split(|&byte| byte == 0)
                .filter(|name| !name.is_empty())
                .collect()
        })
        .unwrap_or_default();
    node.node()
        .reg()
        .enumerate()
        .filter_map(|(index, (address, size))| {
            let start = translate(address, size, outer)?;
            let name = names
                .get(index)
                .and_then(|name| core::str::from_utf8(name).ok())
                .and_then(|name| CString::try_from_str(name).ok());
            Some(Resource::memory(start, size, name))
        })
        .collect()
}

/// Linux's name for a device: its first register address and its node's
/// name (`9010000.pl031`), or the node's name; a number is added if the
/// name is taken.
fn device_name(node: &FwNode, resources: &[Resource], devices: &[Entry]) -> CString {
    let short = node.node().name().split('@').next().unwrap_or("device");
    let base = match resources.first() {
        Some(resource) => CString::try_from_fmt(format_args!("{:x}.{short}", resource.start())),
        None => CString::try_from_str(short),
    }
    .unwrap_or_else(|_| CString::try_from_str("device").expect("no NUL"));
    let taken = |name: &CString| devices.iter().any(|entry| entry.base.dev_name() == &**name);
    if !taken(&base) {
        return base;
    }
    (1..)
        .map(|number| {
            CString::try_from_fmt(format_args!("{}.{number}", crate::fmt::Adapter(&*base)))
                .expect("no NUL")
        })
        .find(|name| !taken(name))
        .expect("some number is free")
}

/// The interrupt controller `node`'s interrupts go to.
fn interrupt_parent(node: &FwNode) -> Option<FwNode> {
    let mut current = Some(node.clone());
    while let Some(at) = current {
        if let Some(phandle) = at.node().u32("interrupt-parent") {
            return device::property::find_phandle(node.tree(), phandle);
        }
        current = at.parent();
    }
    None
}

fn is_gic(node: &Node<'_>) -> bool {
    [
        "arm,gic-v3",
        "arm,cortex-a15-gic",
        "arm,gic-400",
        "arm,cortex-a9-gic",
    ]
    .iter()
    .any(|gic| node.is_compatible(gic))
}

/// Decode one GIC interrupt specifier: type (0 for SPI), number, flags.
fn gic_source(cells: &[u32]) -> Source {
    match cells {
        [0, number, flags, ..] => Source::Spi {
            number: *number,
            // Linux's IRQ_TYPE_LEVEL_HIGH and IRQ_TYPE_LEVEL_LOW.
            level: flags & 0xc != 0,
        },
        _ => Source::Unsupported,
    }
}

/// One interrupt of controller `parent`.
fn irq_spec(parent: &FwNode, specifier: &[u32]) -> IrqSpec {
    if is_gic(&parent.node()) {
        IrqSpec::Source(gic_source(specifier))
    } else if parent.node().property("interrupt-controller").is_some() {
        IrqSpec::Of {
            controller: parent.clone(),
            specifier: specifier.to_vec(),
        }
    } else {
        IrqSpec::Source(Source::Unsupported)
    }
}

/// A node's interrupts and their names.
fn interrupts(node: &FwNode) -> (Vec<IrqSpec>, Vec<CString>) {
    let mut sources = Vec::new();
    if node.node().property("interrupts-extended").is_some() {
        let cells: Vec<u32> = node.node().cells("interrupts-extended").collect();
        let mut at = 0;
        while at < cells.len() {
            let Some(parent) = device::property::find_phandle(node.tree(), cells[at]) else {
                break;
            };
            let count = parent.node().u32("#interrupt-cells").unwrap_or(0) as usize;
            let Some(specifier) = cells.get(at + 1..at + 1 + count) else {
                break;
            };
            sources.push(irq_spec(&parent, specifier));
            at += 1 + count;
        }
    } else if node.node().property("interrupts").is_some() {
        let parent = interrupt_parent(node);
        let count = parent
            .as_ref()
            .and_then(|parent| parent.node().u32("#interrupt-cells"))
            .unwrap_or(0) as usize;
        let cells: Vec<u32> = node.node().cells("interrupts").collect();
        if count > 0 {
            for specifier in cells.chunks_exact(count) {
                sources.push(match &parent {
                    Some(parent) => irq_spec(parent, specifier),
                    None => IrqSpec::Source(Source::Unsupported),
                });
            }
        }
    }
    let names = node
        .node()
        .property("interrupt-names")
        .map(|names| {
            names
                .split(|&byte| byte == 0)
                .filter(|name| !name.is_empty())
                .filter_map(|name| CString::try_from_str(core::str::from_utf8(name).ok()?).ok())
                .collect()
        })
        .unwrap_or_default();
    (sources, names)
}

/// Declare a module with one platform driver, as Linux's
/// `module_platform_driver!`. It defines `THIS_MODULE`, which registers
/// the driver when the module is started.
#[macro_export]
macro_rules! module_platform_driver {
    (type: $type:ty, name: $name:literal, $($rest:tt)*) => {
        static __PLATFORM_DRIVER: $crate::platform::Adapter<$type> =
            $crate::platform::Adapter::new($name);

        /// This module, for the kernel to start.
        pub static THIS_MODULE: $crate::ThisModule = $crate::ThisModule::new(
            $name,
            $crate::module::ModuleDriver::Platform(&__PLATFORM_DRIVER),
        );
    };
}

#[cfg(test)]
mod tests;
