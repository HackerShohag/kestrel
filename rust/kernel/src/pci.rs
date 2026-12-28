// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! PCI devices and their drivers, as Linux's `kernel::pci`.
//!
//! The core enumerates PCI at boot; [`Bus::populate`] makes a device of
//! each function it found, named as Linux names them (`0000:00:04.0`).
//! Drivers implement [`Driver`] with a [`pci_device_table!`] of vendor and
//! device or class codes, and are declared with
//! [`module_pci_driver!`](crate::module_pci_driver). Binding claims the
//! function from the core, so one driver at a time drives it.
//!
//! Where it differs from Linux:
//! - A function masters the bus only through an IOMMU: [`set_master`]
//!   gives it a DMA space of its own, which [`dma`](crate::dma)
//!   allocations then use, for as long as the driver is bound. Without an
//!   IOMMU it cannot master the bus, and allocations fail with `ENODEV`.
//! - Interrupts: MSI-X and MSI on x86 (through interrupt remapping), the
//!   legacy pin on AArch64 (no GIC ITS yet); one MSI vector at most.
//! - Configuration space writes to the BARs and to the MSI, MSI-X and
//!   other capabilities the core keeps are dropped, with a warning.
//!
//! [`set_master`]: Device::set_master

use core::fmt;
use core::pin::pin;

use kestrel_core::pci::PciAddress;
use kestrel_core::sync::SpinLock;
use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use crate::device::{self, Bound, Core, DeviceContext, DeviceInner, Family, Normal};
use crate::devres::Devres;
use crate::driver::bus::{AnyDriver, BusType};
use crate::driver::{Binding, report};
use crate::error::{EINVAL, ENODEV, ENOMEM, ENOSPC, Error, Result};
use crate::init::PinInit;
use crate::io::{Io, RawIo};
use crate::irq::{IrqRequest, Source};
use crate::str::{CStr, CString};
use crate::sync::aref::{ARef, AlwaysRefCounted};

mod id;

pub use id::{Class, ClassMask, Vendor};

/// Configuration space offsets the bus reads.
#[cfg(target_os = "none")]
const REVISION_ID: u16 = 0x08;
#[cfg(target_os = "none")]
const SUBSYSTEM_VENDOR_ID: u16 = 0x2c;
#[cfg(target_os = "none")]
const SUBSYSTEM_ID: u16 = 0x2e;
const INTERRUPT_PIN: u16 = 0x3d;
const COMMAND: u16 = 0x04;
const COMMAND_MEMORY: u16 = 1 << 1;
#[cfg(not(target_os = "none"))]
const COMMAND_MASTER: u16 = 1 << 2;
const STATUS: u16 = 0x06;
/// The status bit that says there is a capability list.
const STATUS_CAPABILITIES: u8 = 1 << 4;
/// Where the capability list starts.
const CAPABILITIES: u16 = 0x34;
#[cfg(target_os = "none")]
const CAPABILITY_MSI: u8 = 0x05;

/// The capability `id` the list reaches from the pointer at `pointer`
/// (read a byte at a time with `read8`), as Linux's
/// `__pci_find_next_cap`. The walk stops after 48 entries, so a looping
/// list ends it.
fn next_capability(read8: impl Fn(u16) -> u8, pointer: u16, id: u8) -> Option<u8> {
    let mut at = read8(pointer);
    for _ in 0..48 {
        if at < 0x40 {
            return None;
        }
        at &= !3;
        let found = read8(u16::from(at));
        if found == 0xff {
            return None;
        }
        if found == id {
            return Some(at);
        }
        at = read8(u16::from(at) + 1);
    }
    None
}

/// The first capability `id` of the list, if the function has one
/// (Linux's `pci_find_capability`).
fn first_capability(read8: impl Fn(u16) -> u8, id: u8) -> Option<u8> {
    if read8(STATUS) & STATUS_CAPABILITIES == 0 {
        return None;
    }
    next_capability(read8, CAPABILITIES, id)
}

/// Whether the function has capability `id`.
#[cfg(target_os = "none")]
fn has_capability(read8: impl Fn(u16) -> u8, id: u8) -> bool {
    first_capability(read8, id).is_some()
}

/// A BAR as the bus knows it.
#[derive(Clone, Copy, Debug)]
struct BarInfo {
    start: u64,
    len: u64,
    io: bool,
}

/// What the bus knows of a function, read when the device was made.
#[derive(Clone, Debug)]
struct Info {
    address: PciAddress,
    vendor: u16,
    device: u16,
    class: u32,
    revision: u8,
    subsystem_vendor: u16,
    subsystem_device: u16,
    bars: [Option<BarInfo>; 6],
}

/// What a PCI device is made of.
struct PciInner {
    info: Info,
    /// The function, claimed from the core while a driver is bound.
    function: SpinLock<Option<Arc<backend::Function>>>,
}

/// Every PCI device made, for finding a function by its requester
/// identifier when its interrupt is requested.
static DEVICES: SpinLock<Vec<Arc<PciInner>>> = SpinLock::new(Vec::new());

/// The base of every context's PCI device.
#[doc(hidden)]
#[derive(Clone)]
pub struct PciBase {
    dev: Arc<DeviceInner>,
    pci: Arc<PciInner>,
}

/// The family of PCI devices.
#[doc(hidden)]
pub struct PciFamily;

impl Family for PciFamily {
    type Base = PciBase;
    type At<C: DeviceContext> = Device<C>;
    fn base_of<C: DeviceContext>(at: &Device<C>) -> &PciBase {
        C::base::<PciFamily>(&at.lower)
    }
    fn make<C: DeviceContext>(base: PciBase) -> Device<C> {
        Device {
            dev: device::Device::from_inner(base.dev.clone()),
            lower: C::make::<PciFamily>(base),
        }
    }
}

/// A PCI function.
pub struct Device<Ctx: DeviceContext = Normal> {
    lower: Ctx::Repr<PciFamily>,
    dev: device::Device<Ctx>,
}

crate::__impl_context_deref!(Device, lower);

impl<Ctx: DeviceContext> Device<Ctx> {
    fn base(&self) -> &PciBase {
        PciFamily::base_of::<Ctx>(self)
    }

    fn info(&self) -> &Info {
        &self.base().pci.info
    }

    /// The vendor identifier.
    pub fn vendor_id(&self) -> Vendor {
        Vendor::from_raw(self.info().vendor)
    }

    /// The device identifier.
    pub fn device_id(&self) -> u16 {
        self.info().device
    }

    /// The revision.
    pub fn revision_id(&self) -> u8 {
        self.info().revision
    }

    /// Bus, device and function in one number (Linux's `PCI_DEVID`).
    pub fn dev_id(&self) -> u16 {
        self.info().address.requester_id()
    }

    /// The subsystem vendor identifier.
    pub fn subsystem_vendor_id(&self) -> u16 {
        self.info().subsystem_vendor
    }

    /// The subsystem identifier.
    pub fn subsystem_device_id(&self) -> u16 {
        self.info().subsystem_device
    }

    /// Where BAR `bar` starts (0 if it decodes nothing). `EINVAL` past
    /// the six BARs.
    pub fn resource_start(&self, bar: u32) -> Result<u64> {
        Ok(self.bar_info(bar)?.map_or(0, |bar| bar.start))
    }

    /// How long BAR `bar` is (0 if it decodes nothing).
    pub fn resource_len(&self, bar: u32) -> Result<u64> {
        Ok(self.bar_info(bar)?.map_or(0, |bar| bar.len))
    }

    /// The class code.
    pub fn pci_class(&self) -> Class {
        Class::from_raw(self.info().class)
    }

    fn bar_info(&self, bar: u32) -> Result<Option<BarInfo>> {
        self.info().bars.get(bar as usize).copied().ok_or(EINVAL)
    }
}

impl Device<Bound> {
    /// The claimed function.
    fn function(&self) -> Result<Arc<backend::Function>> {
        self.base().pci.function.lock().clone().ok_or(ENODEV)
    }

    /// Map BAR `bar`, which must hold at least `SIZE` bytes, for the
    /// driver (`name` is what Linux shows in `/proc/iomem`).
    pub fn iomap_region_sized<'a, const SIZE: usize>(
        &'a self,
        bar: u32,
        name: &'static CStr,
    ) -> Result<Bar<'a, SIZE>> {
        let _ = name;
        let info = self.bar_info(bar)?.ok_or(ENOMEM)?;
        if info.io || info.len == 0 || (info.len as usize) < SIZE {
            return Err(ENOMEM);
        }
        let raw = self.function()?.bar(bar as usize, info)?;
        Ok(Bar {
            raw,
            dev: (**self).as_ref().clone(),
            _bound: core::marker::PhantomData,
        })
    }

    /// Map BAR `bar`, whatever its size.
    pub fn iomap_region<'a>(&'a self, bar: u32, name: &'static CStr) -> Result<Bar<'a>> {
        self.iomap_region_sized::<0>(bar, name)
    }

    /// The function's configuration space (its first 256 bytes).
    pub fn config_space(&self) -> ConfigSpace<'_> {
        ConfigSpace { pdev: self }
    }

    /// The offset of the function's first capability with identifier
    /// `cap` (`PCI_CAP_ID_*`), if it has one (Linux's
    /// `pci_find_capability`).
    pub fn find_capability(&self, cap: u8) -> Option<u8> {
        let config = self.config_space();
        first_capability(|offset| config.read8(offset.into()), cap)
    }

    /// The offset of the next capability `cap` after the one at `pos`
    /// (Linux's `pci_find_next_capability`).
    pub fn find_next_capability(&self, pos: u8, cap: u8) -> Option<u8> {
        let config = self.config_space();
        next_capability(
            |offset| config.read8(offset.into()),
            u16::from(pos) + 1,
            cap,
        )
    }

    /// Allocate between `min_vecs` and `max_vecs` interrupt vectors of
    /// one of `irq_types`, preferring MSI-X, then MSI, then the legacy
    /// pin, as Linux's `pci_alloc_irq_vectors`. `ENOSPC` if the function
    /// cannot have `min_vecs` of any allowed kind here.
    pub fn alloc_irq_vectors(
        &self,
        min_vecs: u32,
        max_vecs: u32,
        irq_types: IrqTypes,
    ) -> Result<IrqVectorRegistration<'_>> {
        if min_vecs == 0 || min_vecs > max_vecs {
            return Err(EINVAL);
        }
        let function = self.function()?;
        let offer = |kind: IrqType| -> usize {
            if !irq_types.has(kind) || !MESSAGES_DELIVERED && kind != IrqType::Intx {
                return 0;
            }
            match kind {
                IrqType::MsiX => function.msix_entries().unwrap_or(0),
                IrqType::Msi => usize::from(function.has_msi()),
                IrqType::Intx => usize::from(INTX_ROUTED && function.read8(INTERRUPT_PIN) != 0),
            }
        };
        for kind in [IrqType::MsiX, IrqType::Msi, IrqType::Intx] {
            let available = offer(kind);
            if available >= min_vecs as usize {
                return Ok(IrqVectorRegistration {
                    dev: self,
                    kind,
                    len: available.min(max_vecs as usize),
                });
            }
        }
        Err(ENOSPC)
    }
}

/// Whether the machine delivers message-signalled interrupts: on x86,
/// through interrupt remapping; AArch64 would need the GIC's ITS.
const MESSAGES_DELIVERED: bool = cfg!(any(target_arch = "x86_64", not(target_os = "none")));

/// Whether legacy pins are routed: from the host bridge's
/// `interrupt-map` on AArch64; on x86 the routing is in ACPI's `_PRT`.
const INTX_ROUTED: bool = cfg!(any(target_arch = "aarch64", not(target_os = "none")));

impl<'a> Device<Core<'a>> {
    /// Let the function decode its memory BARs.
    pub fn enable_device_mem(&self) -> Result {
        let function = self.function()?;
        let command = function.read16(COMMAND);
        function.write16(COMMAND, command | COMMAND_MEMORY)
    }

    /// Let the function master the bus: it gets a DMA space of its own,
    /// which DMA allocations for it use, until the driver is unbound.
    /// Without an IOMMU it stays off, with a warning.
    pub fn set_master(&self) {
        let dev: &device::Device<Bound> = (**self).as_ref();
        let result = self.function().and_then(|function| {
            let context = function.dma_context(dev)?;
            function.set_bus_master(true)?;
            // Held until unbinding; allocations hold it as well.
            dev.inner_arc().keep(rust_alloc::boxed::Box::new(context));
            Ok(())
        });
        if let Err(error) = result {
            crate::dev_warn!(dev, "cannot master the bus: {:?}\n", error);
        }
    }
}

impl<'a> crate::dma::Device<'a> for Device<Core<'a>> {}

impl<Ctx: DeviceContext> AsRef<device::Device<Ctx>> for Device<Ctx> {
    fn as_ref(&self) -> &device::Device<Ctx> {
        &self.dev
    }
}

impl Clone for Device {
    fn clone(&self) -> Device {
        PciFamily::make::<Normal>(self.base().clone())
    }
}

impl AlwaysRefCounted for Device {}

impl<Ctx: DeviceContext> From<&Device<Ctx>> for ARef<Device> {
    fn from(device: &Device<Ctx>) -> ARef<Device> {
        ARef::from_owned(PciFamily::make::<Normal>(device.base().clone()))
    }
}

impl fmt::Debug for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "pci::Device({:?})", self.dev.name())
    }
}

/// A mapped BAR, good while the device is bound (`'a`). At least `SIZE`
/// bytes long.
pub struct Bar<'a, const SIZE: usize = 0> {
    raw: RawIo,
    dev: device::Device,
    _bound: core::marker::PhantomData<&'a ()>,
}

/// A mapped BAR that outlives the borrow of the device, checked on each
/// access instead.
pub type DevresBar<const SIZE: usize = 0> = Devres<Bar<'static, SIZE>>;

impl<const SIZE: usize> Bar<'_, SIZE> {
    /// Keep the mapping beyond the device borrow, as a device resource.
    pub fn into_devres(self) -> Result<DevresBar<SIZE>> {
        let dev = self.dev.clone();
        let bar = Bar::<'static, SIZE> {
            raw: self.raw,
            dev: self.dev,
            _bound: core::marker::PhantomData,
        };
        // Mapped from a bound device: valid for the binding current now.
        Devres::from_current(&dev, bar)
    }

    /// The size of the BAR in bytes.
    pub fn maxsize(&self) -> usize {
        self.raw.len()
    }
}

impl<'a, const SIZE: usize> Io<'a> for &'a Bar<'_, SIZE> {
    fn size(self) -> usize {
        self.raw.len()
    }

    fn raw(self) -> &'a RawIo {
        &self.raw
    }
}

/// A function's configuration space. Reads past its 256 bytes panic, as
/// any access outside a mapping does.
#[derive(Clone, Copy)]
pub struct ConfigSpace<'a> {
    pdev: &'a Device<Bound>,
}

impl ConfigSpace<'_> {
    fn function(&self) -> Arc<backend::Function> {
        self.pdev
            .function()
            .expect("a bound device's function is claimed")
    }

    /// The checks before every access.
    fn offset(offset: usize, width: usize) -> u16 {
        crate::isolation::point();
        assert!(
            offset + width <= 256 && offset.is_multiple_of(width),
            "configuration space access at {offset:#x} is outside it or unaligned"
        );
        offset as u16
    }

    /// Read a byte.
    pub fn read8(&self, offset: usize) -> u8 {
        self.function().read8(Self::offset(offset, 1))
    }

    /// Read 16 bits.
    pub fn read16(&self, offset: usize) -> u16 {
        self.function().read16(Self::offset(offset, 2))
    }

    /// Read 32 bits.
    pub fn read32(&self, offset: usize) -> u32 {
        self.function().read32(Self::offset(offset, 4))
    }

    fn written(&self, offset: usize, result: Result) {
        if result.is_err() {
            crate::dev_warn!(
                (**self.pdev).as_ref(),
                "configuration write at {:#x} refused\n",
                offset
            );
        }
    }

    /// Write a byte.
    pub fn write8(&self, value: u8, offset: usize) {
        let result = self.function().write8(Self::offset(offset, 1), value);
        self.written(offset, result);
    }

    /// Write 16 bits.
    pub fn write16(&self, value: u16, offset: usize) {
        let result = self.function().write16(Self::offset(offset, 2), value);
        self.written(offset, result);
    }

    /// Write 32 bits.
    pub fn write32(&self, value: u32, offset: usize) {
        let result = self.function().write32(Self::offset(offset, 4), value);
        self.written(offset, result);
    }
}

/// A kind of interrupt vector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IrqType {
    /// The legacy pin.
    Intx,
    /// Message-signalled.
    Msi,
    /// Message-signalled, from the function's MSI-X table.
    MsiX,
}

impl IrqType {
    const fn bit(self) -> u32 {
        match self {
            IrqType::Intx => 1,
            IrqType::Msi => 2,
            IrqType::MsiX => 4,
        }
    }
}

/// A set of interrupt kinds.
#[derive(Debug, Clone, Copy, Default)]
pub struct IrqTypes(u32);

impl IrqTypes {
    /// Every kind.
    pub const fn all() -> Self {
        Self(7)
    }

    /// The set with `irq_type` added.
    pub const fn with(self, irq_type: IrqType) -> Self {
        Self(self.0 | irq_type.bit())
    }

    fn has(self, irq_type: IrqType) -> bool {
        self.0 & irq_type.bit() != 0
    }
}

/// Interrupt vectors of a function, from
/// [`alloc_irq_vectors`](Device::alloc_irq_vectors).
pub struct IrqVectorRegistration<'a> {
    dev: &'a Device<Bound>,
    kind: IrqType,
    len: usize,
}

impl<'a> IrqVectorRegistration<'a> {
    /// How many vectors there are.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Their kind.
    pub fn irq_type(&self) -> IrqType {
        self.kind
    }

    /// Vector `index`, to request with a handler. Unlike Linux's, the
    /// vector does not borrow the registration: the vectors stay the
    /// function's until its driver is unbound, so a handler may outlive
    /// the registration value.
    pub fn index(&self, index: usize) -> Result<IrqVector<'a>> {
        if index >= self.len {
            return Err(EINVAL);
        }
        let source = Source::Pci {
            requester: self.dev.dev_id(),
            kind: self.kind,
            entry: u16::try_from(index)?,
        };
        Ok(IrqVector {
            request: IrqRequest::new(self.dev.as_ref(), source),
            kind: self.kind,
        })
    }
}

/// One interrupt vector of a function.
pub struct IrqVector<'a> {
    request: IrqRequest<'a>,
    kind: IrqType,
}

impl IrqVector<'_> {
    /// Its kind.
    pub fn irq_type(&self) -> IrqType {
        self.kind
    }
}

impl<'a> From<IrqVector<'a>> for IrqRequest<'a> {
    fn from(vector: IrqVector<'a>) -> Self {
        vector.request
    }
}

/// The core's line for interrupt `entry` of `kind` of the bound function
/// with requester identifier `requester`.
#[cfg(target_os = "none")]
pub(crate) fn irq_line(
    requester: u16,
    kind: IrqType,
    entry: u16,
) -> Result<kestrel_core::irq::IrqLine> {
    let function = DEVICES
        .lock()
        .iter()
        .filter(|device| device.info.address.requester_id() == requester)
        .find_map(|device| device.function.lock().clone())
        .ok_or(ENODEV)?;
    function.irq_line(kind, entry)
}

/// A PCI identifier a driver matches: vendor and device, or class.
#[derive(Clone, Copy, Debug)]
pub struct DeviceId {
    vendor: u32,
    device: u32,
    subvendor: u32,
    subdevice: u32,
    class: u32,
    class_mask: u32,
}

impl DeviceId {
    const PCI_ANY_ID: u32 = !0;

    /// Functions of `vendor` with device identifier `device`.
    pub const fn from_id(vendor: Vendor, device: u32) -> Self {
        DeviceId {
            vendor: vendor.as_raw() as u32,
            device,
            subvendor: DeviceId::PCI_ANY_ID,
            subdevice: DeviceId::PCI_ANY_ID,
            class: 0,
            class_mask: 0,
        }
    }

    /// Functions whose class code, masked with `class_mask`, is `class`.
    pub const fn from_class(class: u32, class_mask: u32) -> Self {
        DeviceId {
            vendor: DeviceId::PCI_ANY_ID,
            device: DeviceId::PCI_ANY_ID,
            subvendor: DeviceId::PCI_ANY_ID,
            subdevice: DeviceId::PCI_ANY_ID,
            class,
            class_mask,
        }
    }

    /// Functions of `vendor` of a class.
    pub const fn from_class_and_vendor(
        class: Class,
        class_mask: ClassMask,
        vendor: Vendor,
    ) -> Self {
        DeviceId {
            vendor: vendor.as_raw() as u32,
            device: DeviceId::PCI_ANY_ID,
            subvendor: DeviceId::PCI_ANY_ID,
            subdevice: DeviceId::PCI_ANY_ID,
            class: class.as_raw(),
            class_mask: class_mask.as_raw(),
        }
    }

    /// Linux's `pci_match_one_device`.
    fn matches(&self, info: &Info) -> bool {
        let field = |want: u32, have: u16| want == DeviceId::PCI_ANY_ID || want == u32::from(have);
        field(self.vendor, info.vendor)
            && field(self.device, info.device)
            && field(self.subvendor, info.subsystem_vendor)
            && field(self.subdevice, info.subsystem_device)
            && (self.class ^ info.class) & self.class_mask == 0
    }
}

/// A driver's table of PCI identifiers.
pub type IdTable<T> = &'static dyn crate::device_id::IdTable<DeviceId, T>;

/// Declare a table of PCI identifiers, as Linux's `pci_device_table!`.
#[macro_export]
macro_rules! pci_device_table {
    ($($tokens:tt)*) => {
        $crate::module_device_table!("pci", $crate::pci::DeviceId, $($tokens)*);
    };
}

/// A PCI driver.
pub trait Driver {
    /// What the driver knows about each device it supports.
    type IdInfo: 'static;

    /// The driver's data for a bound device, which may borrow from the
    /// device for as long as it is bound.
    type Data<'bound>: Send + 'bound;

    /// The identifiers the driver supports.
    const ID_TABLE: IdTable<Self::IdInfo>;

    /// Whether the driver runs in a domain of its own for each device
    /// ([`isolation`](crate::isolation)), and is started again when it
    /// fails there. Not in Linux.
    const ISOLATED: bool = false;

    /// Take over `dev`, which matched the entry with `id_info`.
    fn probe<'bound>(
        dev: &'bound Device<Core<'_>>,
        id_info: Option<&'bound Self::IdInfo>,
    ) -> impl PinInit<Self::Data<'bound>, Error> + 'bound;

    /// Bring the device into a safe state before the machine restarts or
    /// goes off (Linux's `pci_driver.shutdown`). It stays bound, and may
    /// still be unbound afterwards.
    fn shutdown<'bound>(dev: &'bound Device<Core<'_>>, this: core::pin::Pin<&Self::Data<'bound>>) {
        let _ = (dev, this);
    }

    /// Called before the driver's data is dropped when the device is
    /// unbound, while the device can still be used.
    fn unbind<'bound>(dev: &'bound Device<Core<'_>>, this: core::pin::Pin<&Self::Data<'bound>>) {
        let _ = (dev, this);
    }
}

/// The PCI bus type.
#[doc(hidden)]
pub struct Pci;

impl BusType for Pci {
    const NAME: &'static str = "pci";
    type Base = PciBase;
    fn device(base: &PciBase) -> &Arc<DeviceInner> {
        &base.dev
    }

    #[cfg(target_os = "none")]
    fn life(base: &PciBase) -> Option<crate::isolation::Life> {
        crate::isolation::domains::life_for(base)
    }

    #[cfg(target_os = "none")]
    fn vacated(base: &PciBase) {
        crate::isolation::domains::vacated(base);
    }

    fn failed(base: &PciBase) {
        // Its claim on the function goes with the domain.
        core::mem::forget(base.pci.function.lock().take());
    }
}

#[cfg(target_os = "none")]
impl PciBase {
    pub(crate) fn inner(&self) -> &Arc<DeviceInner> {
        &self.dev
    }

    pub(crate) fn address(&self) -> kestrel_core::pci::PciAddress {
        self.pci.info.address
    }

    pub(crate) fn requester(&self) -> u16 {
        self.pci.info.address.requester_id()
    }
}

/// Turns a [`Driver`] into an [`AnyDriver`].
pub struct Adapter<T: Driver> {
    name: &'static str,
    _driver: core::marker::PhantomData<fn() -> T>,
}

impl<T: Driver> Adapter<T> {
    /// The adapter for driver `T` called `name`.
    pub const fn new(name: &'static str) -> Adapter<T> {
        Adapter {
            name,
            _driver: core::marker::PhantomData,
        }
    }
}

impl<T: Driver + 'static> AnyDriver<Pci> for Adapter<T> {
    fn name(&self) -> &'static str {
        self.name
    }

    fn match_node(&self, _node: &crate::device::property::FwNode) -> Option<usize> {
        None
    }

    fn isolated(&self) -> bool {
        T::ISOLATED
    }

    fn match_name(&self, _name: &CStr) -> bool {
        false
    }

    fn match_base(&self, base: &PciBase) -> Option<usize> {
        T::ID_TABLE
            .ids()
            .iter()
            .position(|(id, _)| id.matches(&base.pci.info))
    }

    fn bind(&self, base: PciBase, id: Option<usize>) -> Result<Binding> {
        let name = self.name;
        Binding::start(move |unbound, outcome| async move {
            let function = match backend::Function::claim(&base.pci.info) {
                Ok(function) => Arc::new(function),
                Err(error) => {
                    report::<()>(&outcome, Err(error));
                    return;
                }
            };
            base.dev.bind(name);
            *base.pci.function.lock() = Some(function.clone());
            let pdev: Device<Core<'static>> = PciFamily::make(base.clone());
            let data = {
                let info = id.and_then(|index| Some(T::ID_TABLE.ids().get(index)?.1));
                report(&outcome, T::probe(&pdev, info).__pinned_init())
            };
            if let Some(data) = data {
                // The data lives in this block: dropped at its end, after
                // `unbind`, before the device is marked unbound.
                let data = pin!(data);
                while unbound.or_shutdown().await {
                    T::shutdown(&pdev, data.as_ref());
                }
                T::unbind(&pdev, data.as_ref());
            }
            // Drops the DMA context `set_master` kept: the function stops
            // mastering the bus with its space gone.
            base.dev.unbind();
            *base.pci.function.lock() = None;
            function.disable();
        })
        .map(Binding::shut_down_inside)
    }
}

/// A PCI bus: its devices and its drivers.
pub type Bus = crate::driver::bus::Bus<Pci>;

/// The kernel's PCI bus.
pub static BUS: Bus = Bus::new();

impl Bus {
    /// Make a device of every function the core enumerated (simulated
    /// ones in host tests) and offer them to the drivers. Returns how
    /// many were made.
    pub fn populate(&'static self) -> usize {
        let found = backend::functions();
        let count = found.len();
        self.add(|adder| {
            for info in found {
                let Ok(name) = CString::try_from_str(&rust_alloc::format!("{}", info.address))
                else {
                    continue;
                };
                if adder.taken(&name) {
                    continue;
                }
                let pci = Arc::new(PciInner {
                    info,
                    function: SpinLock::new(None),
                });
                DEVICES.lock().push(pci.clone());
                let base = PciBase {
                    dev: DeviceInner::new(name, None),
                    pci,
                };
                adder.push(base, None, None);
            }
        });
        self.probe_all();
        count
    }

    /// A device by name.
    pub fn device(&self, name: &CStr) -> Option<ARef<Device>> {
        self.base(name)
            .map(|base| ARef::from_owned(PciFamily::make::<Normal>(base)))
    }
}

/// Declare a module with one PCI driver, as Linux's `module_pci_driver!`.
#[macro_export]
macro_rules! module_pci_driver {
    (type: $type:ty, name: $name:literal, $($rest:tt)*) => {
        static __PCI_DRIVER: $crate::pci::Adapter<$type> = $crate::pci::Adapter::new($name);

        /// This module, for the kernel to start.
        pub static THIS_MODULE: $crate::ThisModule =
            $crate::ThisModule::new($name, $crate::module::ModuleDriver::Pci(&__PCI_DRIVER));
    };
}

/// The functions the core enumerated, claimed from it.
#[cfg(target_os = "none")]
mod backend {
    use kestrel_core::io::IoError;
    use kestrel_core::irq::{IrqError, IrqLine};
    use kestrel_core::pci::{BarKind, PciFunction};
    use rust_alloc::sync::Arc;
    use rust_alloc::vec::Vec;

    use super::{BarInfo, Info, IrqType, REVISION_ID, SUBSYSTEM_ID, SUBSYSTEM_VENDOR_ID};
    use crate::device::{self, Bound};
    use crate::error::{EBUSY, EINVAL, ENODEV, ENOMEM, ENXIO, EPERM, Error, Result};
    use crate::io::RawIo;

    fn error(why: IoError) -> Error {
        match why {
            IoError::Busy => EBUSY,
            IoError::Reserved => EPERM,
            IoError::OutOfMemory => ENOMEM,
            IoError::BadRange => EINVAL,
            _ => ENODEV,
        }
    }

    pub(super) fn functions() -> Vec<Info> {
        kestrel_core::pci::functions()
            .map(|found| {
                // Read what enumeration did not keep; a function somebody
                // holds already shows zeros.
                let (revision, subsystem_vendor, subsystem_device) =
                    match PciFunction::claim(found.address) {
                        Ok(function) => (
                            function.read8(REVISION_ID),
                            function.read16(SUBSYSTEM_VENDOR_ID),
                            function.read16(SUBSYSTEM_ID),
                        ),
                        Err(_) => (0, 0, 0),
                    };
                let mut bars = [None; 6];
                for (slot, bar) in bars.iter_mut().zip(found.bars.iter()) {
                    *slot = bar.map(|bar| BarInfo {
                        start: bar.address,
                        len: bar.size,
                        io: bar.kind == BarKind::Io,
                    });
                }
                Info {
                    address: found.address,
                    vendor: found.vendor,
                    device: found.device,
                    class: found.class,
                    revision,
                    subsystem_vendor,
                    subsystem_device,
                    bars,
                }
            })
            .collect()
    }

    /// A claimed function.
    pub(super) struct Function(PciFunction);

    impl Function {
        pub(super) fn claim(info: &Info) -> Result<Function> {
            PciFunction::claim(info.address)
                .map(Function)
                .map_err(error)
        }

        pub(super) fn read8(&self, offset: u16) -> u8 {
            self.0.read8(offset)
        }

        pub(super) fn read16(&self, offset: u16) -> u16 {
            self.0.read16(offset)
        }

        pub(super) fn read32(&self, offset: u16) -> u32 {
            self.0.read32(offset)
        }

        pub(super) fn write8(&self, offset: u16, value: u8) -> Result {
            self.0.write8(offset, value).map_err(error)
        }

        pub(super) fn write16(&self, offset: u16, value: u16) -> Result {
            self.0.write16(offset, value).map_err(error)
        }

        pub(super) fn write32(&self, offset: u16, value: u32) -> Result {
            self.0.write32(offset, value).map_err(error)
        }

        pub(super) fn bar(&self, index: usize, _info: BarInfo) -> Result<RawIo> {
            self.0.bar(index).map(RawIo::from_core).map_err(error)
        }

        pub(super) fn msix_entries(&self) -> Option<usize> {
            self.0.msix_entries()
        }

        pub(super) fn has_msi(&self) -> bool {
            super::has_capability(|offset| self.0.read8(offset), super::CAPABILITY_MSI)
        }

        pub(super) fn dma_context(
            &self,
            dev: &device::Device<Bound>,
        ) -> Result<Arc<crate::dma::Context>> {
            crate::dma::pci_context(dev, &self.0)
        }

        pub(super) fn set_bus_master(&self, enabled: bool) -> Result {
            self.0.set_bus_master(enabled).map_err(error)
        }

        pub(super) fn irq_line(&self, kind: IrqType, entry: u16) -> Result<IrqLine> {
            let line = match kind {
                IrqType::MsiX => IrqLine::msix(&self.0, usize::from(entry)),
                IrqType::Msi if entry == 0 => IrqLine::msi(&self.0),
                IrqType::Intx if entry == 0 => IrqLine::intx(&self.0),
                _ => return Err(EINVAL),
            };
            line.map_err(|why| match why {
                IrqError::Busy => EBUSY,
                _ => ENXIO,
            })
        }

        /// What Linux's `pci_disable_device` does after a driver's
        /// removal: no bus mastering. Decoding stays as the core set it.
        pub(super) fn disable(&self) {
            let _ = self.0.set_bus_master(false);
        }
    }
}

/// Simulated functions for host tests: [`fake::add`] makes one, with its
/// configuration space and its BARs as [`io::fake`](crate::io::fake)
/// regions.
#[cfg(not(target_os = "none"))]
pub mod fake {
    use kestrel_core::pci::PciAddress;
    use kestrel_core::sync::SpinLock;
    use rust_alloc::sync::Arc;
    use rust_alloc::vec::Vec;

    use super::{BarInfo, Info};

    /// A simulated function.
    pub struct Function {
        info: Info,
        config: SpinLock<[u8; 256]>,
        msix: usize,
        msi: bool,
        /// Whether it masters the bus.
        pub master: SpinLock<bool>,
    }

    impl Function {
        /// Read configuration space.
        pub fn config(&self, offset: usize, width: usize) -> u32 {
            let config = self.config.lock();
            (0..width).fold(0, |value, at| {
                value | u32::from(config[offset + at]) << (8 * at)
            })
        }

        /// Write configuration space as the function's hardware would
        /// have it, capabilities for instance.
        pub fn set_config(&self, offset: usize, width: usize, value: u32) {
            self.set(offset, width, value);
        }

        fn set(&self, offset: usize, width: usize, value: u32) {
            let mut config = self.config.lock();
            for at in 0..width {
                config[offset + at] = (value >> (8 * at)) as u8;
            }
        }
    }

    /// What a test describes of a function.
    pub struct Description {
        pub bus: u8,
        pub device: u8,
        pub function: u8,
        pub vendor: u16,
        pub device_id: u16,
        pub class: u32,
        pub revision: u8,
        /// Memory BARs: where each starts and how long it is. Regions are
        /// added for them.
        pub bars: [Option<(u64, u64)>; 6],
        /// Its MSI-X table's entries (0: no MSI-X).
        pub msix: usize,
        /// Whether it has MSI.
        pub msi: bool,
        /// Whether it has a legacy pin.
        pub intx: bool,
    }

    static FUNCTIONS: SpinLock<Vec<Arc<Function>>> = SpinLock::new(Vec::new());

    /// Add a simulated function; the next `populate` makes a device of it.
    pub fn add(description: Description) -> Arc<Function> {
        let mut bars = [None; 6];
        for (slot, bar) in bars.iter_mut().zip(description.bars.iter()) {
            if let Some((start, len)) = *bar {
                crate::io::fake::add(start as usize, len as usize);
                *slot = Some(BarInfo {
                    start,
                    len,
                    io: false,
                });
            }
        }
        let function = Arc::new(Function {
            info: Info {
                address: PciAddress {
                    segment: 0,
                    bus: description.bus,
                    device: description.device,
                    function: description.function,
                },
                vendor: description.vendor,
                device: description.device_id,
                class: description.class,
                revision: description.revision,
                subsystem_vendor: description.vendor,
                subsystem_device: 0,
                bars,
            },
            config: SpinLock::new([0; 256]),
            msix: description.msix,
            msi: description.msi,
            master: SpinLock::new(false),
        });
        function.set(0x00, 2, u32::from(description.vendor));
        function.set(0x02, 2, u32::from(description.device_id));
        function.set(
            0x08,
            4,
            description.class << 8 | u32::from(description.revision),
        );
        function.set(0x2c, 2, u32::from(description.vendor));
        function.set(0x3d, 1, u32::from(description.intx));
        FUNCTIONS.lock().push(function.clone());
        function
    }

    pub(super) fn functions() -> Vec<Arc<Function>> {
        FUNCTIONS.lock().clone()
    }

    pub(super) fn info(function: &Function) -> Info {
        function.info.clone()
    }

    pub(super) fn find(info: &Info) -> Option<Arc<Function>> {
        FUNCTIONS
            .lock()
            .iter()
            .find(|function| function.info.address == info.address)
            .cloned()
    }

    pub(super) fn msix(function: &Function) -> usize {
        function.msix
    }

    pub(super) fn msi(function: &Function) -> bool {
        function.msi
    }

    pub(super) fn write(function: &Function, offset: usize, width: usize, value: u32) {
        function.set(offset, width, value);
    }
}

#[cfg(not(target_os = "none"))]
mod backend {
    use rust_alloc::sync::Arc;
    use rust_alloc::vec::Vec;

    use super::{BarInfo, COMMAND, COMMAND_MASTER, Info, fake};
    use crate::device::{self, Bound};
    use crate::error::{EBUSY, ENODEV, Result};
    use crate::io::RawIo;

    /// Functions a binding holds, so that a second claim is refused.
    static CLAIMED: kestrel_core::sync::SpinLock<Vec<kestrel_core::pci::PciAddress>> =
        kestrel_core::sync::SpinLock::new(Vec::new());

    pub(super) fn functions() -> Vec<Info> {
        fake::functions().iter().map(|f| fake::info(f)).collect()
    }

    pub(super) struct Function(Arc<fake::Function>, Info);

    impl Function {
        pub(super) fn claim(info: &Info) -> Result<Function> {
            let function = fake::find(info).ok_or(ENODEV)?;
            let mut claimed = CLAIMED.lock();
            if claimed.contains(&info.address) {
                return Err(EBUSY);
            }
            claimed.push(info.address);
            Ok(Function(function, info.clone()))
        }

        pub(super) fn read8(&self, offset: u16) -> u8 {
            self.0.config(offset.into(), 1) as u8
        }

        pub(super) fn read16(&self, offset: u16) -> u16 {
            self.0.config(offset.into(), 2) as u16
        }

        pub(super) fn read32(&self, offset: u16) -> u32 {
            self.0.config(offset.into(), 4)
        }

        pub(super) fn write8(&self, offset: u16, value: u8) -> Result {
            fake::write(&self.0, offset.into(), 1, value.into());
            Ok(())
        }

        pub(super) fn write16(&self, offset: u16, value: u16) -> Result {
            let value = if offset == COMMAND {
                // The bus-master bit follows `set_bus_master`, as the
                // core keeps it.
                let master = if *self.0.master.lock() {
                    COMMAND_MASTER
                } else {
                    0
                };
                value & !COMMAND_MASTER | master
            } else {
                value
            };
            fake::write(&self.0, offset.into(), 2, value.into());
            Ok(())
        }

        pub(super) fn write32(&self, offset: u16, value: u32) -> Result {
            fake::write(&self.0, offset.into(), 4, value);
            Ok(())
        }

        pub(super) fn bar(&self, _index: usize, info: BarInfo) -> Result<RawIo> {
            RawIo::claim(info.start, info.len as usize)
        }

        pub(super) fn msix_entries(&self) -> Option<usize> {
            let entries = fake::msix(&self.0);
            (entries > 0).then_some(entries)
        }

        pub(super) fn has_msi(&self) -> bool {
            fake::msi(&self.0)
        }

        pub(super) fn dma_context(
            &self,
            dev: &device::Device<Bound>,
        ) -> Result<Arc<crate::dma::Context>> {
            crate::dma::pci_context(dev)
        }

        pub(super) fn set_bus_master(&self, enabled: bool) -> Result {
            *self.0.master.lock() = enabled;
            let command = self.read16(COMMAND) & !COMMAND_MASTER;
            let bit = if enabled { COMMAND_MASTER } else { 0 };
            fake::write(&self.0, COMMAND.into(), 2, (command | bit).into());
            Ok(())
        }

        pub(super) fn disable(&self) {
            let _ = self.set_bus_master(false);
        }
    }

    impl Drop for Function {
        fn drop(&mut self) {
            CLAIMED.lock().retain(|address| *address != self.1.address);
        }
    }
}

#[cfg(test)]
mod tests;
