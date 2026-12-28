// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The drivers of what is plugged in, and the bus they find it on.
//!
//! [`Driver`], [`Interface`] and [`DeviceId`] are those of Linux's Rust
//! crate (`rust/kernel/usb.rs`), which can bind an interface but has nothing
//! yet to talk to it. What a driver needs for that is Kestrel's: [`Urb`] for
//! transfers that come and go, and the methods of [`UsbDevice`] for those
//! that are waited for.

use core::fmt;
use core::marker::PhantomData;
use core::pin::{Pin, pin};

use rust_alloc::boxed::Box;
use rust_alloc::sync::{Arc, Weak};
use rust_alloc::vec::Vec;

use super::ch9::{CtrlRequest, DeviceDescriptor};
use super::config::{HostConfig, HostInterface};
use super::device::{Strings, UsbDevice};
use super::hcd::{Buffer, CANCEL_TIMEOUT, Outcome};
use crate::device::{self, Core, DeviceContext, DeviceInner, Family, Normal};
use crate::driver::bus::{AnyDriver, BusType};
use crate::driver::{Binding, report};
use crate::error::{EBUSY, EPERM, Error, Result};
use crate::init::PinInit;
use crate::str::{CStr, CString};
use crate::sync::aref::{ARef, AlwaysRefCounted};
use crate::sync::{SpinLock, WaitQueue};
use crate::time::Delta;

#[cfg(test)]
mod tests;

/// A device's identity as a driver's table has it (`struct usb_device_id`):
/// what is `None` may be anything.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceId {
    device: Option<(u16, u16)>,
    /// From the first to the last of `bcdDevice`.
    versions: Option<(u16, u16)>,
    device_info: Option<(u8, u8, u8)>,
    class: Option<u8>,
    subclass: Option<u8>,
    protocol: Option<u8>,
    number: Option<u8>,
}

impl DeviceId {
    const ANY: DeviceId = DeviceId {
        device: None,
        versions: None,
        device_info: None,
        class: None,
        subclass: None,
        protocol: None,
        number: None,
    };

    /// `USB_DEVICE`.
    pub const fn from_id(vendor: u16, product: u16) -> DeviceId {
        DeviceId {
            device: Some((vendor, product)),
            ..DeviceId::ANY
        }
    }

    /// `USB_DEVICE_VER`.
    pub const fn from_device_ver(vendor: u16, product: u16, bcd_lo: u16, bcd_hi: u16) -> DeviceId {
        DeviceId {
            versions: Some((bcd_lo, bcd_hi)),
            ..DeviceId::from_id(vendor, product)
        }
    }

    /// `USB_DEVICE_INFO`.
    pub const fn from_device_info(class: u8, subclass: u8, protocol: u8) -> DeviceId {
        DeviceId {
            device_info: Some((class, subclass, protocol)),
            ..DeviceId::ANY
        }
    }

    /// `USB_INTERFACE_INFO`.
    pub const fn from_interface_info(class: u8, subclass: u8, protocol: u8) -> DeviceId {
        DeviceId {
            class: Some(class),
            subclass: Some(subclass),
            protocol: Some(protocol),
            ..DeviceId::ANY
        }
    }

    /// `USB_DEVICE_INTERFACE_CLASS`.
    pub const fn from_device_interface_class(vendor: u16, product: u16, class: u8) -> DeviceId {
        DeviceId {
            class: Some(class),
            ..DeviceId::from_id(vendor, product)
        }
    }

    /// `USB_DEVICE_INTERFACE_PROTOCOL`.
    pub const fn from_device_interface_protocol(
        vendor: u16,
        product: u16,
        protocol: u8,
    ) -> DeviceId {
        DeviceId {
            protocol: Some(protocol),
            ..DeviceId::from_id(vendor, product)
        }
    }

    /// `USB_DEVICE_INTERFACE_NUMBER`.
    pub const fn from_device_interface_number(vendor: u16, product: u16, number: u8) -> DeviceId {
        DeviceId {
            number: Some(number),
            ..DeviceId::from_id(vendor, product)
        }
    }

    /// `USB_DEVICE_AND_INTERFACE_INFO`.
    pub const fn from_device_and_interface_info(
        vendor: u16,
        product: u16,
        class: u8,
        subclass: u8,
        protocol: u8,
    ) -> DeviceId {
        DeviceId {
            device: Some((vendor, product)),
            ..DeviceId::from_interface_info(class, subclass, protocol)
        }
    }

    /// `usb_match_one_id`.
    fn matches(&self, device: &DeviceDescriptor, interface: &HostInterface) -> bool {
        fn is<T: PartialEq>(wanted: Option<T>, value: T) -> bool {
            wanted.is_none_or(|wanted| wanted == value)
        }
        let at = &interface.desc;
        let vendors = device.bDeviceClass == super::ch9::USB_CLASS_VENDOR_SPEC;
        // The interfaces of a vendor's own device mean what the vendor
        // wants: only who knows the device can tell.
        let by_interface = self.class.is_some() || self.subclass.is_some();
        if vendors && self.device.is_none() && (by_interface || self.protocol.is_some()) {
            return false;
        }
        let info = (
            device.bDeviceClass,
            device.bDeviceSubClass,
            device.bDeviceProtocol,
        );
        let versions = self.versions.unwrap_or((0, u16::MAX));
        is(self.device, (device.idVendor, device.idProduct))
            && (versions.0..=versions.1).contains(&device.bcdDevice)
            && is(self.device_info, info)
            && is(self.class, at.bInterfaceClass)
            && is(self.subclass, at.bInterfaceSubClass)
            && is(self.protocol, at.bInterfaceProtocol)
            && is(self.number, at.bInterfaceNumber)
    }
}

/// A driver's table of USB identifiers.
pub type IdTable<T> = &'static dyn crate::device_id::IdTable<DeviceId, T>;

/// Create a USB `IdTable`, as Linux's macro does.
#[macro_export]
macro_rules! usb_device_table {
    ($($tokens:tt)*) => {
        $crate::module_device_table!("usb", $crate::usb::DeviceId, $($tokens)*);
    };
}

/// What is known of a plugged device, for the drivers of its interfaces.
struct About {
    device: Arc<UsbDevice>,
    descriptor: DeviceDescriptor,
    strings: Strings,
}

struct InterfaceInner {
    about: Arc<About>,
    /// Its place in the configuration.
    place: usize,
    settings: Vec<HostInterface>,
    /// Those that its driver has made.
    urbs: SpinLock<Vec<Weak<UrbInner>>>,
}

/// What every context's interface is made of.
#[doc(hidden)]
#[derive(Clone)]
pub struct UsbBase {
    dev: Arc<DeviceInner>,
    inner: Arc<InterfaceInner>,
}

/// The USB bus type.
#[doc(hidden)]
pub struct Usb;

impl BusType for Usb {
    const NAME: &'static str = "usb";
    type Base = UsbBase;
    fn device(base: &UsbBase) -> &Arc<DeviceInner> {
        &base.dev
    }
}

/// A USB bus: the interfaces of what is plugged in, and their drivers.
pub type Bus = crate::driver::bus::Bus<Usb>;

/// The kernel's one, for all controllers.
pub static BUS: Bus = Bus::new();

#[doc(hidden)]
pub struct UsbFamily;

impl Family for UsbFamily {
    type Base = UsbBase;
    type At<C: DeviceContext> = Interface<C>;
    fn base_of<C: DeviceContext>(at: &Interface<C>) -> &UsbBase {
        C::base::<UsbFamily>(&at.lower)
    }
    fn make<C: DeviceContext>(base: UsbBase) -> Interface<C> {
        Interface {
            dev: device::Device::from_inner(base.dev.clone()),
            lower: C::make::<UsbFamily>(base),
        }
    }
}

/// An interface of a plugged device (`struct usb_interface`).
pub struct Interface<Ctx: DeviceContext = Normal> {
    lower: Ctx::Repr<UsbFamily>,
    dev: device::Device<Ctx>,
}

crate::__impl_context_deref!(Interface, lower);

impl<Ctx: DeviceContext> Interface<Ctx> {
    fn inner(&self) -> &Arc<InterfaceInner> {
        &UsbFamily::base_of::<Ctx>(self).inner
    }

    /// The device it is a part of (`interface_to_usbdev`).
    pub fn usb_device(&self) -> &Arc<UsbDevice> {
        &self.inner().about.device
    }

    /// What the device says about itself.
    pub fn descriptor(&self) -> &DeviceDescriptor {
        &self.inner().about.descriptor
    }

    pub fn strings(&self) -> &Strings {
        &self.inner().about.strings
    }

    /// The ways it can be set; the first is the one in use after probe
    /// begins.
    pub fn settings(&self) -> &[HostInterface] {
        &self.inner().settings
    }

    /// Use the setting with number `setting` (`usb_set_interface`).
    pub fn set_setting(&self, setting: u8) -> Result {
        let inner = self.inner();
        let device = &inner.about.device;
        device.set_interface(inner.place, &inner.settings, setting)
    }

    /// Where the device is, for `phys` of an input device
    /// (`usb_make_path`).
    pub fn phys(&self) -> Result<CString> {
        let device = self.usb_device();
        let controller = device.hcd.dev().name();
        let name = CString::try_from_fmt(format_args!(
            "usb-{}-{}/input{}",
            controller.to_str().unwrap_or("?"),
            device.path.split_once('-').map_or("", |path| path.1),
            self.settings()[0].desc.bInterfaceNumber,
        ))?;
        Ok(name)
    }
}

impl<Ctx: DeviceContext> AsRef<device::Device<Ctx>> for Interface<Ctx> {
    fn as_ref(&self) -> &device::Device<Ctx> {
        &self.dev
    }
}

impl Clone for Interface {
    fn clone(&self) -> Interface {
        UsbFamily::make::<Normal>(UsbFamily::base_of::<Normal>(self).clone())
    }
}

impl AlwaysRefCounted for Interface {}

impl<Ctx: DeviceContext> From<&Interface<Ctx>> for ARef<Interface> {
    fn from(interface: &Interface<Ctx>) -> ARef<Interface> {
        ARef::from_owned(UsbFamily::make::<Normal>(
            UsbFamily::base_of::<Ctx>(interface).clone(),
        ))
    }
}

impl fmt::Debug for Interface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "usb::Interface({:?})", self.dev.name())
    }
}

/// Put the interfaces of a device that was set up on the bus. They go with
/// the returned [`Interfaces`].
pub(super) fn publish(
    device: &Arc<UsbDevice>,
    descriptor: DeviceDescriptor,
    strings: Strings,
    config: &HostConfig,
) -> Result<Interfaces> {
    let name = CString::try_from_fmt(format_args!("{}", device.path))?;
    let parent = DeviceInner::new_child(name, None, None);
    let about = Arc::new(About {
        device: device.clone(),
        descriptor,
        strings,
    });
    let mut all = Vec::new();
    for (place, settings) in config.interfaces.iter().enumerate() {
        let name = CString::try_from_fmt(format_args!(
            "{}:{}.{}",
            device.path, config.value, settings[0].desc.bInterfaceNumber
        ))?;
        all.push(UsbBase {
            dev: DeviceInner::new_child(name, None, Some(parent.clone())),
            inner: Arc::new(InterfaceInner {
                about: about.clone(),
                place,
                settings: settings.clone(),
                urbs: SpinLock::__new(Vec::new()),
            }),
        });
    }
    BUS.add(|adder| {
        for base in all {
            adder.push(base, None, Some(parent.clone()));
        }
    });
    BUS.probe_all();
    Ok(Interfaces(parent))
}

/// The interfaces of a device on the bus. When it is dropped their drivers
/// are unbound.
pub(super) struct Interfaces(Arc<DeviceInner>);

impl Drop for Interfaces {
    fn drop(&mut self) {
        crate::driver::bus::remove_children_everywhere(&self.0);
    }
}

/// The USB driver trait, as in Linux's Rust crate.
pub trait Driver {
    /// The type holding information about each one of the device ids
    /// supported by the driver.
    type IdInfo: 'static;

    /// The type of the driver's bus device private data.
    type Data<'bound>: Send + 'bound;

    /// The table of device ids supported by the driver.
    const ID_TABLE: IdTable<Self::IdInfo>;

    /// Called when a new USB interface is bound to this driver.
    fn probe<'bound>(
        interface: &'bound Interface<Core<'_>>,
        id: &DeviceId,
        id_info: Option<&'bound Self::IdInfo>,
    ) -> impl PinInit<Self::Data<'bound>, Error> + 'bound;

    /// Called when the USB interface is about to be unbound from this
    /// driver. None of its [`Urb`]s is under way any more, and none can be
    /// started.
    fn disconnect<'bound>(interface: &'bound Interface<Core<'_>>, data: Pin<&Self::Data<'bound>>);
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

impl InterfaceInner {
    /// End what the driver has under way, for good (`usb_disable_interface`).
    fn disable(&self) {
        let urbs = core::mem::take(&mut *self.urbs.lock());
        for urb in urbs.iter().filter_map(Weak::upgrade) {
            urb.poison();
        }
    }
}

impl<T: Driver + 'static> AnyDriver<Usb> for Adapter<T> {
    fn name(&self) -> &'static str {
        self.name
    }

    fn match_node(&self, _node: &crate::device::property::FwNode) -> Option<usize> {
        None
    }

    fn match_name(&self, _name: &CStr) -> bool {
        false
    }

    fn match_base(&self, base: &UsbBase) -> Option<usize> {
        let inner = &base.inner;
        T::ID_TABLE
            .ids()
            .iter()
            .position(|(id, _)| id.matches(&inner.about.descriptor, &inner.settings[0]))
    }

    fn bind(&self, base: UsbBase, id: Option<usize>) -> Result<Binding> {
        let name = self.name;
        Binding::start(move |unbound, outcome| async move {
            base.dev.bind(name);
            let interface: Interface<Core<'static>> = UsbFamily::make(base.clone());
            let entry = id.and_then(|index| T::ID_TABLE.ids().get(index));
            let (id, info) = match entry {
                Some((id, info)) => (id, Some(*info)),
                None => (&DeviceId::ANY, None),
            };
            let probed = T::probe(&interface, id, info).__pinned_init();
            if let Some(data) = report(&outcome, probed) {
                let data = pin!(data);
                unbound.await;
                base.inner.disable();
                T::disconnect(&interface, data.as_ref());
            }
            base.inner.disable();
            base.dev.unbind();
        })
    }
}

/// Declare a module with one USB driver, as Linux's `module_usb_driver`.
#[macro_export]
macro_rules! module_usb_driver {
    (type: $type:ty, name: $name:literal, $($rest:tt)*) => {
        static __USB_DRIVER: $crate::usb::Adapter<$type> = $crate::usb::Adapter::new($name);

        pub static THIS_MODULE: $crate::ThisModule =
            $crate::ThisModule::new($name, $crate::module::ModuleDriver::Usb(&__USB_DRIVER));
    };
}

/// On the host waiting takes no time, but many tries.
const CANCEL_STEP: Delta = if cfg!(target_os = "none") {
    Delta::from_millis(100)
} else {
    CANCEL_TIMEOUT
};

/// What to do when a transfer has ended. It may start the [`Urb`] again, and
/// must not wait.
pub type Complete = Box<dyn Fn(&Urb, Outcome) + Send + Sync>;

#[derive(Default)]
struct UrbState {
    /// The controller's side has it.
    active: bool,
    /// How often it was started without `complete` having returned since:
    /// two when `complete` starts it again.
    uses: u32,
    /// What the controller's side calls it.
    id: Option<u64>,
    /// It must not be started: so many want that.
    reject: u32,
}

struct UrbInner {
    device: Arc<UsbDevice>,
    endpoint: u8,
    buffer: Buffer,
    complete: Complete,
    state: SpinLock<UrbState>,
    idle: WaitQueue,
}

/// A transfer that can be started again and again (`struct urb`).
///
/// It ends when the driver of the interface is unbound. What `complete`
/// uses must not hold the `Urb` itself, or neither ever goes.
#[derive(Clone)]
pub struct Urb(Arc<UrbInner>);

impl Urb {
    /// A transfer with the endpoint of `interface` that has address
    /// `endpoint`, or with the control endpoint, address 0.
    pub fn new<Ctx: DeviceContext>(
        interface: &Interface<Ctx>,
        endpoint: u8,
        buffer: Buffer,
        complete: Complete,
    ) -> Urb {
        let inner = interface.inner();
        let urb = Arc::new(UrbInner {
            device: inner.about.device.clone(),
            endpoint,
            buffer,
            complete,
            state: SpinLock::__new(UrbState::default()),
            idle: WaitQueue::new(),
        });
        let mut urbs = inner.urbs.lock();
        urbs.retain(|urb| urb.strong_count() != 0);
        urbs.push(Arc::downgrade(&urb));
        Urb(urb)
    }

    pub fn buffer(&self) -> &Buffer {
        &self.0.buffer
    }

    /// Start it, with the first `len` bytes of its buffer
    /// (`usb_submit_urb`). `EBUSY` if it has not ended, `EPERM` if it is
    /// being stopped.
    pub fn submit(&self, request: Option<CtrlRequest>, len: u32) -> Result {
        let inner = &self.0;
        {
            let mut state = inner.state.lock();
            if state.reject > 0 {
                return Err(EPERM);
            }
            if state.active {
                return Err(EBUSY);
            }
            state.active = true;
            state.uses += 1;
            state.id = None;
        }
        let this = self.clone();
        let device = &inner.device;
        let started = device.hcd.submit(
            device.slot,
            inner.endpoint,
            request,
            Some((&inner.buffer, len)),
            Box::new(move |outcome| this.ended(outcome)),
        );
        let mut state = inner.state.lock();
        match started {
            Ok(id) => {
                // It may have ended, and even been started again.
                if state.active && state.id.is_none_or(|newer| newer < id) {
                    state.id = Some(id);
                }
                Ok(())
            }
            Err(error) => {
                state.active = false;
                drop(state);
                inner.put();
                Err(error)
            }
        }
    }

    fn ended(&self, outcome: Outcome) {
        self.0.state.lock().active = false;
        (self.0.complete)(self, outcome);
        self.0.put();
    }

    /// End it, and wait until it has ended (`usb_kill_urb`).
    pub fn kill(&self) {
        self.0.poison();
        self.0.state.lock().reject -= 1;
    }
}

impl UrbInner {
    /// One use is over.
    fn put(&self) {
        self.state.lock().uses -= 1;
        self.idle.wake_all();
    }

    /// `usb_poison_urb`: it cannot be started any more, and has ended.
    fn poison(&self) {
        self.state.lock().reject += 1;
        let unused = || (self.state.lock().uses == 0).then_some(());
        let mut waited = Delta::ZERO;
        while unused().is_none() {
            // Again and again, as it may be about to start.
            let id = self.state.lock().id;
            let hcd = &self.device.hcd;
            if let Some(id) = id {
                hcd.cancel(self.device.slot, self.endpoint, id);
                if waited >= CANCEL_TIMEOUT {
                    hcd.abandon(id);
                }
            }
            self.idle.wait_until_timeout(CANCEL_STEP, unused);
            waited = waited + CANCEL_STEP;
        }
    }
}
