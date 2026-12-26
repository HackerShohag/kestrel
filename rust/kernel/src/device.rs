// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Devices, and the contexts a device reference can be in.
//!
//! As in Linux, `Device<Ctx>` says by its type what is known about the
//! device: [`Normal`] (nothing), [`Bound`] (a driver is bound to it for
//! as long as the reference lives) or [`Core`] (inside a bus callback
//! such as `probe`). A `&Device<Core>` dereferences to a
//! `&Device<Bound>`, which dereferences to a `&Device` (`Normal`).
//!
//! Linux gets those dereferences by casting one type to another. Here
//! each context's device contains the next one down (a `Device<Bound>`
//! holds a `Device<Normal>`), so the dereference is an ordinary field
//! borrow. All of them share one [`DeviceInner`]; holding one costs a
//! reference count.

use core::fmt;
use core::marker::PhantomData;
use core::sync::atomic::{AtomicU64, Ordering};

use rust_alloc::sync::Arc;

use crate::str::{CStr, CString};
use crate::sync::aref::{ARef, AlwaysRefCounted};

pub mod property;

use property::FwNode;

mod private {
    pub trait Sealed {}
}

/// A family of device types that share the context machinery: the
/// generic [`Device`], `platform::Device` and the other bus devices.
pub trait Family {
    /// What every context's device holds at the bottom.
    type Base: Clone;
    /// The family's device in context `C`.
    type At<C: DeviceContext>;
    /// The base below a device of the family.
    fn base_of<C: DeviceContext>(at: &Self::At<C>) -> &Self::Base;
    /// The family's device in context `C`, made from the base.
    fn make<C: DeviceContext>(base: Self::Base) -> Self::At<C>;
}

/// What is known about a device while a reference to it lives.
pub trait DeviceContext: private::Sealed {
    /// What a device of family `F` holds in this context: the device one
    /// context down, or the base for [`Normal`].
    type Repr<F: Family>;
    #[doc(hidden)]
    fn base<F: Family>(repr: &Self::Repr<F>) -> &F::Base;
    #[doc(hidden)]
    fn make<F: Family>(base: F::Base) -> Self::Repr<F>;
}

/// Nothing is known about the device beyond that it exists.
pub struct Normal;

/// A driver is bound to the device for as long as the reference lives.
pub struct Bound;

/// Inside a bus callback such as `probe`. The lifetime only marks the
/// callback's scope.
pub struct Core<'a>(PhantomData<fn(&'a ()) -> &'a ()>);

/// [`Core`], reserved for the bus code itself.
pub struct CoreInternal<'a>(PhantomData<fn(&'a ()) -> &'a ()>);

/// [`Bound`], reserved for the bus code itself.
pub struct BoundInternal;

impl private::Sealed for Normal {}
impl private::Sealed for Bound {}
impl private::Sealed for Core<'_> {}
impl private::Sealed for CoreInternal<'_> {}
impl private::Sealed for BoundInternal {}

impl DeviceContext for Normal {
    type Repr<F: Family> = F::Base;
    fn base<F: Family>(repr: &F::Base) -> &F::Base {
        repr
    }
    fn make<F: Family>(base: F::Base) -> F::Base {
        base
    }
}

macro_rules! context_above {
    ($context:ty, $below:ty $(, $lifetime:lifetime)?) => {
        impl$(<$lifetime>)? DeviceContext for $context {
            type Repr<F: Family> = F::At<$below>;
            fn base<F: Family>(repr: &Self::Repr<F>) -> &F::Base {
                F::base_of::<$below>(repr)
            }
            fn make<F: Family>(base: F::Base) -> Self::Repr<F> {
                F::make::<$below>(base)
            }
        }
    };
}

context_above!(Bound, Normal);
context_above!(BoundInternal, Bound);
context_above!(Core<'a>, Bound, 'a);
context_above!(CoreInternal<'a>, Core<'a>, 'a);

/// Implement the dereferences from each context to the one below for a
/// family's device type, which must be a tuple-like or named structure
/// whose field `$field` holds `Ctx::Repr<Family>`.
#[doc(hidden)]
#[macro_export]
macro_rules! __impl_context_deref {
    ($device:ident, $field:tt) => {
        impl ::core::ops::Deref for $device<$crate::device::Bound> {
            type Target = $device<$crate::device::Normal>;
            fn deref(&self) -> &Self::Target {
                &self.$field
            }
        }
        impl ::core::ops::Deref for $device<$crate::device::BoundInternal> {
            type Target = $device<$crate::device::Bound>;
            fn deref(&self) -> &Self::Target {
                &self.$field
            }
        }
        impl<'a> ::core::ops::Deref for $device<$crate::device::Core<'a>> {
            type Target = $device<$crate::device::Bound>;
            fn deref(&self) -> &Self::Target {
                &self.$field
            }
        }
        impl<'a> ::core::ops::Deref for $device<$crate::device::CoreInternal<'a>> {
            type Target = $device<$crate::device::Core<'a>>;
            fn deref(&self) -> &Self::Target {
                &self.$field
            }
        }
    };
}

/// What all references to one device share.
pub struct DeviceInner {
    name: CString,
    fwnode: Option<FwNode>,
    /// The driver bound to the device, if any.
    driver: kestrel_core::sync::SpinLock<Option<&'static str>>,
    /// Counts bindings: odd while a driver is bound. Device resources
    /// (`Devres`) remember the value they were made under and stop
    /// working when it changes.
    binding: AtomicU64,
    /// What `devres::register` keeps until the driver is unbound.
    kept: kestrel_core::sync::SpinLock<rust_alloc::vec::Vec<rust_alloc::boxed::Box<dyn Send>>>,
    /// The device whose driver made this one, if any (Linux's
    /// `dev->parent`).
    parent: Option<Arc<DeviceInner>>,
    /// The register map the bound driver registered for the device, for
    /// its children to find (Linux's devres-managed regmap).
    regmap: kestrel_core::sync::SpinLock<Option<crate::regmap::Regmap>>,
    /// What the bound driver shares with the drivers of the devices it
    /// made (see [`Device::share`]).
    shared: kestrel_core::sync::SpinLock<Option<Arc<dyn core::any::Any + Send + Sync>>>,
    /// What the device addresses in streaming mappings and in coherent
    /// allocations; 32 bits until its driver says otherwise, as in Linux.
    dma_masks: (AtomicU64, AtomicU64),
    /// The streams and IO address space that the device's DMA
    /// allocations share, while there is one.
    dma: kestrel_core::sync::SpinLock<rust_alloc::sync::Weak<crate::dma::Context>>,
}

impl DeviceInner {
    pub(crate) fn new(name: CString, fwnode: Option<FwNode>) -> Arc<DeviceInner> {
        DeviceInner::new_child(name, fwnode, None)
    }

    /// A device made by `parent`'s driver.
    pub(crate) fn new_child(
        name: CString,
        fwnode: Option<FwNode>,
        parent: Option<Arc<DeviceInner>>,
    ) -> Arc<DeviceInner> {
        Arc::new(DeviceInner {
            name,
            fwnode,
            driver: kestrel_core::sync::SpinLock::new(None),
            binding: AtomicU64::new(0),
            kept: kestrel_core::sync::SpinLock::new(rust_alloc::vec::Vec::new()),
            parent,
            regmap: kestrel_core::sync::SpinLock::new(None),
            shared: kestrel_core::sync::SpinLock::new(None),
            dma_masks: (
                AtomicU64::new(u32::MAX as u64),
                AtomicU64::new(u32::MAX as u64),
            ),
            dma: kestrel_core::sync::SpinLock::new(rust_alloc::sync::Weak::new()),
        })
    }

    /// The device's name.
    pub(crate) fn name(&self) -> &CStr {
        &self.name
    }

    /// Mark the device bound to `driver`; returns the binding's number.
    pub(crate) fn bind(&self, driver: &'static str) -> u64 {
        *self.driver.lock() = Some(driver);
        self.binding.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Mark the device unbound, and drop what was kept for the binding.
    pub(crate) fn unbind(&self) {
        *self.driver.lock() = None;
        self.binding.fetch_add(1, Ordering::AcqRel);
        let kept = core::mem::take(&mut *self.kept.lock());
        let regmap = self.regmap.lock().take();
        let shared = self.shared.lock().take();
        // Dropped outside the lock: a value's drop may take a while.
        drop(kept);
        drop(regmap);
        drop(shared);
    }

    /// The bound driver's domain failed: the device is unbound, and what was
    /// kept for the binding goes with the domain, without its destructors.
    pub(crate) fn forget_driver(&self) {
        *self.driver.lock() = None;
        if self.binding().is_some() {
            self.binding.fetch_add(1, Ordering::AcqRel);
        }
        let kept = core::mem::take(&mut *self.kept.lock());
        kept.into_iter().for_each(core::mem::forget);
        core::mem::forget(self.regmap.lock().take());
        core::mem::forget(self.shared.lock().take());
        core::mem::forget(core::mem::take(&mut *self.dma.lock()));
    }

    /// Keep `map` as the device's register map until the driver is
    /// unbound.
    pub(crate) fn set_regmap(&self, map: crate::regmap::Regmap) {
        *self.regmap.lock() = Some(map);
    }

    /// The device's register map, if its driver registered one.
    pub(crate) fn regmap(&self) -> Option<crate::regmap::Regmap> {
        self.regmap.lock().clone()
    }

    /// Keep `value` until the driver is unbound.
    pub(crate) fn keep(&self, value: rust_alloc::boxed::Box<dyn Send>) {
        self.kept.lock().push(value);
    }

    /// The current binding's number, if a driver is bound.
    pub(crate) fn binding(&self) -> Option<u64> {
        let binding = self.binding.load(Ordering::Acquire);
        (binding % 2 == 1).then_some(binding)
    }
}

/// The family of the generic [`Device`].
pub struct DeviceFamily;

impl Family for DeviceFamily {
    type Base = Arc<DeviceInner>;
    type At<C: DeviceContext> = Device<C>;
    fn base_of<C: DeviceContext>(at: &Device<C>) -> &Arc<DeviceInner> {
        C::base::<DeviceFamily>(&at.0)
    }
    fn make<C: DeviceContext>(base: Arc<DeviceInner>) -> Device<C> {
        Device(C::make::<DeviceFamily>(base))
    }
}

/// A device, of any bus.
pub struct Device<Ctx: DeviceContext = Normal>(Ctx::Repr<DeviceFamily>);

crate::__impl_context_deref!(Device, 0);

impl<Ctx: DeviceContext> Device<Ctx> {
    /// The streaming and coherent DMA masks.
    pub(crate) fn dma_masks(&self) -> &(AtomicU64, AtomicU64) {
        &self.inner().dma_masks
    }

    /// The device's DMA context, while there is one.
    pub(crate) fn dma_context(
        &self,
    ) -> &kestrel_core::sync::SpinLock<rust_alloc::sync::Weak<crate::dma::Context>> {
        &self.inner().dma
    }

    pub(crate) fn from_inner(inner: Arc<DeviceInner>) -> Device<Ctx> {
        DeviceFamily::make::<Ctx>(inner)
    }

    pub(crate) fn inner_arc(&self) -> &Arc<DeviceInner> {
        DeviceFamily::base_of::<Ctx>(self)
    }

    fn inner(&self) -> &DeviceInner {
        self.inner_arc()
    }

    /// The device's name, such as `9010000.pl031`.
    pub fn name(&self) -> &CStr {
        &self.inner().name
    }

    /// The device's node in the firmware's description of the machine.
    pub fn fwnode(&self) -> Option<&FwNode> {
        self.inner().fwnode.as_ref()
    }

    /// The device whose driver made this one, if any.
    pub fn parent(&self) -> Option<ARef<Device>> {
        self.inner()
            .parent
            .clone()
            .map(|parent| ARef::from_owned(Device::from_inner(parent)))
    }

    /// What the device's bound driver shares (see [`Device::share`]), if
    /// it shares a `T`.
    pub fn shared<T: core::any::Any + Send + Sync>(&self) -> Option<Arc<T>> {
        let shared = self.inner().shared.lock().clone()?;
        shared.downcast::<T>().ok()
    }

    /// The name of the driver bound to it, if any.
    pub fn driver_name(&self) -> Option<&'static str> {
        *self.inner().driver.lock()
    }

    /// Whether both refer to the same device.
    pub fn is_same<C: DeviceContext>(&self, other: &Device<C>) -> bool {
        Arc::ptr_eq(self.inner_arc(), other.inner_arc())
    }

    /// A counted reference that can outlive this one.
    pub fn to_aref(&self) -> ARef<Device> {
        ARef::from_owned(Device::from_inner(self.inner_arc().clone()))
    }

    fn print(&self, level: crate::print::Level, args: fmt::Arguments<'_>) {
        match self.driver_name() {
            Some(driver) => crate::print::print(
                level,
                "",
                format_args!("{driver} {}: {args}", crate::fmt::Adapter(self.name())),
            ),
            None => crate::print::print(
                level,
                "",
                format_args!("{}: {args}", crate::fmt::Adapter(self.name())),
            ),
        }
    }

    /// Print an emergency message about the device.
    pub fn pr_emerg(&self, args: fmt::Arguments<'_>) {
        self.print(crate::print::Level::Emerg, args)
    }
    /// Print an alert about the device.
    pub fn pr_alert(&self, args: fmt::Arguments<'_>) {
        self.print(crate::print::Level::Alert, args)
    }
    /// Print a critical message about the device.
    pub fn pr_crit(&self, args: fmt::Arguments<'_>) {
        self.print(crate::print::Level::Crit, args)
    }
    /// Print an error about the device.
    pub fn pr_err(&self, args: fmt::Arguments<'_>) {
        self.print(crate::print::Level::Err, args)
    }
    /// Print a warning about the device.
    pub fn pr_warn(&self, args: fmt::Arguments<'_>) {
        self.print(crate::print::Level::Warning, args)
    }
    /// Print a notice about the device.
    pub fn pr_notice(&self, args: fmt::Arguments<'_>) {
        self.print(crate::print::Level::Notice, args)
    }
    /// Print an informational message about the device.
    pub fn pr_info(&self, args: fmt::Arguments<'_>) {
        self.print(crate::print::Level::Info, args)
    }
    /// A debug message: not printed (see `pr_debug!`).
    pub fn pr_dbg(&self, args: fmt::Arguments<'_>) {
        let _ = args;
    }
}

impl Device<Bound> {
    /// Share `data` with the drivers of the devices this device's driver
    /// makes, until it is unbound. In Linux those drivers read their
    /// parent's driver data (`dev_get_drvdata(dev->parent)`); here the
    /// driver data lives with the binding, so the driver shares what its
    /// children need, and they get it with [`Device::shared`].
    pub fn share<T: core::any::Any + Send + Sync>(&self, data: Arc<T>) {
        *self.inner().shared.lock() = Some(data);
    }

    /// The number of the binding this reference was made under, for
    /// device resources.
    pub(crate) fn binding(&self) -> u64 {
        // A `Device<Bound>` exists only while its driver is bound.
        self.inner().binding().unwrap_or(0)
    }
}

impl<Ctx: DeviceContext> AsRef<Device<Ctx>> for Device<Ctx> {
    fn as_ref(&self) -> &Device<Ctx> {
        self
    }
}

impl Clone for Device {
    fn clone(&self) -> Device {
        Device::from_inner(self.inner_arc().clone())
    }
}

impl AlwaysRefCounted for Device {}

impl<Ctx: DeviceContext> From<&Device<Ctx>> for ARef<Device> {
    fn from(device: &Device<Ctx>) -> ARef<Device> {
        device.to_aref()
    }
}

impl PartialEq for Device {
    fn eq(&self, other: &Device) -> bool {
        self.is_same(other)
    }
}

impl fmt::Debug for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Device({:?})", self.name())
    }
}
