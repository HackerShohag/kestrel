// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Virtio devices and their drivers.
//!
//! Linux's Rust crate has no virtio API; this one is Kestrel's, shaped like
//! Linux's C one (`include/linux/virtio.h`, `include/linux/virtio_config.h`
//! and the bus in `drivers/virtio/virtio.c`). A transport driver (the PCI
//! one is `kestrel-virtio`) registers each device it finds with
//! [`Registration::add`], giving the device's identifier, its
//! [`ConfigOps`] and the DMA of the device underneath. The device becomes
//! a [`Device`] on [`BUS`], named as Linux names them (`virtio0`), and is
//! offered to the drivers, which implement [`Driver`] with a
//! [`virtio_device_table!`] and are declared with
//! [`module_virtio_driver!`](crate::module_virtio_driver).
//!
//! Binding follows Linux's `virtio_dev_probe`: the device is told a
//! driver is there (`DRIVER`), the features both sides offer are
//! negotiated (plus the transport features the transport and the ring
//! accept), the device must accept them (`FEATURES_OK`), then the
//! driver's `probe` runs and the device is made ready (`DRIVER_OK`)
//! unless the driver did that itself. A driver asks for its queues with
//! [`Device::find_vqs`] and moves buffers through them with
//! [`Virtqueue`](ring::Virtqueue).
//!
//! Where Kestrel differs from Linux:
//!
//! - Only virtio 1.0 and later (`VIRTIO_F_VERSION_1`): a device without it
//!   is refused, as are devices that would not use the IOMMU
//!   (`VIRTIO_F_ACCESS_PLATFORM`), since Kestrel never gives a device a
//!   physical address.
//! - Features are 64 bits (Linux has 128 since 6.17; nothing uses the
//!   upper ones yet).
//! - The bus, not the driver, resets the device and deletes its queues
//!   when the driver is unbound, after the driver's `unbind` and before
//!   its data is dropped: a driver cannot forget either.
//! - Buffers are DMA allocations of the device ([`Device::dma`]): Kestrel
//!   has no streaming DMA mappings, see [`ring`].

use core::fmt;
use core::marker::PhantomData;
use core::pin::pin;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use crate::device::{self, Bound, Core, DeviceContext, DeviceInner, Family, Normal};
use crate::dma::DmaDevice;
use crate::driver::bus::{AnyDriver, BusType};
use crate::driver::{Binding, report};
use crate::error::{EBUSY, EINVAL, ENODEV, ENOENT, Error, Result};
use crate::ida::Ida;
use crate::init::PinInit;
use crate::str::{CStr, CString};
use crate::sync::aref::{ARef, AlwaysRefCounted};

#[cfg(not(target_os = "none"))]
pub mod fake;
pub mod ring;

pub use ring::{Callback, Sg, Virtqueue};

/// Device status bits (`include/uapi/linux/virtio_config.h`).
pub mod status {
    /// The guest has seen the device.
    pub const ACKNOWLEDGE: u8 = 1;
    /// The guest has found a driver for it.
    pub const DRIVER: u8 = 2;
    /// The driver is set up and ready to drive the device.
    pub const DRIVER_OK: u8 = 4;
    /// The driver has accepted the features.
    pub const FEATURES_OK: u8 = 8;
    /// The device has had an error it cannot recover from by itself.
    pub const NEEDS_RESET: u8 = 0x40;
    /// The driver gave up on the device.
    pub const FAILED: u8 = 0x80;
}

/// Feature bits that belong to the transport and the ring, not to a
/// device type (`include/uapi/linux/virtio_config.h`,
/// `virtio_ring.h`).
pub mod feature {
    /// The first transport feature bit.
    pub const TRANSPORT_F_START: u32 = 28;
    /// One past the last transport feature bit.
    pub const TRANSPORT_F_END: u32 = 42;
    /// Descriptors may point at tables of descriptors.
    pub const RING_F_INDIRECT_DESC: u32 = 28;
    /// Interrupts and notifications are suppressed by event indexes.
    pub const RING_F_EVENT_IDX: u32 = 29;
    /// Virtio 1.0 or later.
    pub const VERSION_1: u32 = 32;
    /// The device reaches memory through the platform's IOMMU.
    pub const ACCESS_PLATFORM: u32 = 33;
    /// The packed ring layout.
    pub const RING_PACKED: u32 = 34;
    /// Buffers are used in the order they were made available.
    pub const IN_ORDER: u32 = 35;
    /// Memory accesses are ordered as the platform orders them.
    pub const ORDER_PLATFORM: u32 = 36;
    /// The device has single root I/O virtualisation.
    pub const SR_IOV: u32 = 37;
    /// Notifications carry data.
    pub const NOTIFICATION_DATA: u32 = 38;
    /// The driver passes extra data with notifications.
    pub const NOTIF_CONFIG_DATA: u32 = 39;
    /// Queues can be reset one by one.
    pub const RING_RESET: u32 = 40;
    /// The device has an administration queue.
    pub const ADMIN_VQ: u32 = 41;
}

/// Device types (`include/uapi/linux/virtio_ids.h`), as far as Kestrel
/// knows them.
pub mod id {
    /// Network card.
    pub const NET: u32 = 1;
    /// Block device.
    pub const BLOCK: u32 = 2;
    /// Console.
    pub const CONSOLE: u32 = 3;
    /// Entropy source.
    pub const RNG: u32 = 4;
    /// Memory balloon.
    pub const BALLOON: u32 = 5;
    /// SCSI host.
    pub const SCSI: u32 = 8;
    /// GPU.
    pub const GPU: u32 = 16;
    /// Input device.
    pub const INPUT: u32 = 18;
    /// Socket device.
    pub const VSOCK: u32 = 19;
}

/// A device's identity: its type and the vendor its transport reports
/// (Linux's `struct virtio_device_id`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeviceId {
    device: u32,
    vendor: u32,
}

impl DeviceId {
    /// Matches any device type or vendor (`VIRTIO_DEV_ANY_ID`).
    pub const ANY: u32 = 0xffff_ffff;

    /// Devices of type `device`, of any vendor.
    pub const fn new(device: u32) -> DeviceId {
        DeviceId {
            device,
            vendor: DeviceId::ANY,
        }
    }

    /// Devices of type `device` from `vendor`.
    pub const fn with_vendor(device: u32, vendor: u32) -> DeviceId {
        DeviceId { device, vendor }
    }

    /// The device type.
    pub fn device(&self) -> u32 {
        self.device
    }

    /// The vendor.
    pub fn vendor(&self) -> u32 {
        self.vendor
    }

    /// Linux's `virtio_id_match`.
    fn matches(&self, id: &DeviceId) -> bool {
        (self.device == id.device || self.device == DeviceId::ANY)
            && (self.vendor == DeviceId::ANY || self.vendor == id.vendor)
    }
}

/// A driver's table of virtio identifiers.
pub type IdTable<T> = &'static dyn crate::device_id::IdTable<DeviceId, T>;

/// Declare a table of virtio identifiers, as Linux's `MODULE_DEVICE_TABLE`
/// of `virtio_device_id`s.
#[macro_export]
macro_rules! virtio_device_table {
    ($($tokens:tt)*) => {
        $crate::module_device_table!("virtio", $crate::virtio::DeviceId, $($tokens)*);
    };
}

/// A queue a driver asks for (Linux's `struct virtqueue_info`).
pub struct VirtqueueInfo {
    /// Its name; `None` skips the queue, as Linux's `NULL` name does.
    pub name: Option<&'static CStr>,
    /// What to call when the device has used buffers; `None` asks the
    /// device not to interrupt for this queue.
    pub callback: Option<Callback>,
}

/// What a transport does for its devices (Linux's
/// `struct virtio_config_ops`).
pub trait ConfigOps: Send + Sync + 'static {
    /// Read `buf.len()` bytes of the device-specific configuration at
    /// `offset`, in one access of that width (1, 2, 4 or 8 bytes).
    fn get(&self, offset: usize, buf: &mut [u8]);
    /// Write `buf` to the device-specific configuration at `offset`.
    fn set(&self, offset: usize, buf: &[u8]);
    /// The configuration generation: it changes when the device changes
    /// its configuration, so that a reader sees a consistent copy.
    fn generation(&self) -> u32;
    /// The device status.
    fn get_status(&self) -> u8;
    /// Set the device status (never 0: that is [`reset`](ConfigOps::reset)).
    fn set_status(&self, status: u8);
    /// Reset the device and wait until it is reset: it stops using
    /// memory and sending interrupts, and handlers running for it end.
    fn reset(&self);
    /// The features the device offers.
    fn get_features(&self) -> u64;
    /// Drop the transport features neither the transport nor the ring
    /// takes from `features`, then tell the device the rest.
    fn finalize_features(&self, features: &mut u64) -> Result;
    /// Make the queues in `vqs`, with the negotiated `features`; one
    /// entry per info, `None` where the info had no name.
    fn find_vqs(&self, features: u64, vqs: &[VirtqueueInfo]) -> Result<Vec<Option<Virtqueue>>>;
    /// Delete every queue: the device must be reset first.
    fn del_vqs(&self);
    /// Mark every queue broken: no buffer goes in or comes out any more
    /// (`virtio_break_device`, which walks the device's queues; here the
    /// transport holds them).
    fn break_vqs(&self);
    /// Wait for the queue callbacks running now to end
    /// (`synchronize_cbs`).
    fn synchronize_cbs(&self);
    /// The name of the device underneath (`0000:00:03.0`).
    fn bus_name(&self) -> &CStr;
    /// Take queue `vq` alone from the device (`disable_vq_and_reset`):
    /// once this returns, the device uses none of its buffers and its
    /// callback no longer runs. `ENOENT` where the transport cannot.
    fn disable_vq_and_reset(&self, _vq: &Virtqueue) -> Result {
        Err(ENOENT)
    }
    /// Give queue `vq` back to the device after
    /// [`disable_vq_and_reset`](ConfigOps::disable_vq_and_reset)
    /// (`enable_vq_after_reset`).
    fn enable_vq_after_reset(&self, _vq: &Virtqueue) -> Result {
        Err(ENOENT)
    }
}

/// Configuration change reporting (Linux's `config_lock` and the flags it
/// guards).
struct ConfigState {
    /// The bus lets changes through: from probe to unbind.
    core_enabled: bool,
    /// The driver stopped them for a while.
    driver_disabled: bool,
    /// A change came while they were stopped.
    pending: bool,
}

/// A bound driver's `config_changed`.
type ConfigChanged = Arc<dyn Fn() + Send + Sync>;

struct VirtioInner {
    index: Index,
    id: DeviceId,
    ops: Arc<dyn ConfigOps>,
    dma: DmaDevice,
    features: AtomicU64,
    /// A driver failed on the device and left it reset and marked
    /// failed: the next one starts with a reset.
    failed: AtomicBool,
    config: crate::sync::SpinLock<ConfigState>,
    config_changed: crate::sync::SpinLock<Option<ConfigChanged>>,
}

impl VirtioInner {
    fn add_status(&self, status: u8) {
        self.ops.set_status(self.ops.get_status() | status);
    }

    /// Linux's `__virtio_config_changed`, with the lock held.
    fn changed_locked(&self, config: &mut ConfigState) {
        if !config.core_enabled || config.driver_disabled {
            config.pending = true;
        } else if let Some(callback) = self.config_changed.lock().clone() {
            callback();
            config.pending = false;
        }
    }

    /// Let changes through (`enable`) or hold them back, on behalf of
    /// the bus or the driver; a change held back is reported once both
    /// let it through.
    fn set_reporting(&self, by_core: bool, enable: bool) {
        let mut config = self.config.lock();
        if by_core {
            config.core_enabled = enable;
        } else {
            config.driver_disabled = !enable;
        }
        if enable && config.pending {
            self.changed_locked(&mut config);
        }
    }
}

/// What every context's virtio device is made of.
#[doc(hidden)]
#[derive(Clone)]
pub struct VirtioBase {
    dev: Arc<DeviceInner>,
    inner: Arc<VirtioInner>,
}

/// The virtio bus type.
#[doc(hidden)]
pub struct Virtio;

impl BusType for Virtio {
    const NAME: &'static str = "virtio";
    type Base = VirtioBase;
    fn device(base: &VirtioBase) -> &Arc<DeviceInner> {
        &base.dev
    }
}

/// A virtio bus: its devices and drivers.
pub type Bus = crate::driver::bus::Bus<Virtio>;

/// The kernel's virtio bus, where every transport puts its devices.
pub static BUS: Bus = Bus::new();

/// The family of virtio devices.
#[doc(hidden)]
pub struct VirtioFamily;

impl Family for VirtioFamily {
    type Base = VirtioBase;
    type At<C: DeviceContext> = Device<C>;
    fn base_of<C: DeviceContext>(at: &Device<C>) -> &VirtioBase {
        C::base::<VirtioFamily>(&at.lower)
    }
    fn make<C: DeviceContext>(base: VirtioBase) -> Device<C> {
        Device {
            dev: device::Device::from_inner(base.dev.clone()),
            lower: C::make::<VirtioFamily>(base),
        }
    }
}

/// A virtio device (Linux's `struct virtio_device`).
pub struct Device<Ctx: DeviceContext = Normal> {
    lower: Ctx::Repr<VirtioFamily>,
    dev: device::Device<Ctx>,
}

crate::__impl_context_deref!(Device, lower);

impl<Ctx: DeviceContext> Device<Ctx> {
    fn inner(&self) -> &VirtioInner {
        &VirtioFamily::base_of::<Ctx>(self).inner
    }

    /// Its identity.
    pub fn id(&self) -> DeviceId {
        self.inner().id
    }

    /// Its number, as in its name.
    pub fn index(&self) -> u32 {
        self.inner().index.0
    }

    /// The negotiated features.
    pub fn features(&self) -> u64 {
        self.inner().features.load(Ordering::Acquire)
    }

    /// Whether feature `fbit` was negotiated (`virtio_has_feature`).
    pub fn has_feature(&self, fbit: u32) -> bool {
        fbit < 64 && self.features() & 1 << fbit != 0
    }

    /// Drop feature `fbit` before the features are final, as a driver's
    /// `validate` may (`__virtio_clear_bit`).
    pub fn clear_feature(&self, fbit: u32) {
        if fbit < 64 {
            self.inner()
                .features
                .fetch_and(!(1 << fbit), Ordering::AcqRel);
        }
    }

    /// The device status.
    pub fn status(&self) -> u8 {
        self.inner().ops.get_status()
    }

    /// The DMA of the device underneath: buffers for the queues are
    /// allocated from it.
    pub fn dma(&self) -> &DmaDevice {
        &self.inner().dma
    }

    /// Reset queue `vq` of this device alone, and start it over empty
    /// (Linux's `virtqueue_reset`): every chain the driver had not taken
    /// back goes to `recycle`, by its token. The driver must not use the
    /// queue meanwhile.
    ///
    /// `ENOENT` unless `VIRTIO_F_RING_RESET` was negotiated and the
    /// transport can; `EBUSY` if the device did not let the queue go or
    /// take it back, or the driver added a chain meanwhile, after which
    /// the queue may not work.
    pub fn virtqueue_reset(&self, vq: &Virtqueue, mut recycle: impl FnMut(usize)) -> Result {
        if !self.has_feature(feature::RING_RESET) {
            return Err(ENOENT);
        }
        let ops = &self.inner().ops;
        ops.disable_vq_and_reset(vq)?;
        while let Some(token) = vq.detach_unused_buf() {
            recycle(token);
        }
        // A chain added meanwhile leaves the ring as it was: the queue
        // stays off rather than give the device stale indexes.
        vq.reset()?;
        ops.enable_vq_after_reset(vq).map_err(|_| EBUSY)
    }

    /// The largest buffer one descriptor can point to
    /// (`virtio_max_dma_size`): what the DMA underneath maps at once, as
    /// Kestrel's devices always go through it (`VIRTIO_F_ACCESS_PLATFORM`).
    pub fn max_dma_size(&self) -> usize {
        crate::dma::max_mapping_size(self.dma().dev())
    }

    /// The name of the device underneath (`virtio_bus_name`).
    pub fn bus_name(&self) -> &CStr {
        self.inner().ops.bus_name()
    }

    /// Read `count` fields of `bytes` bytes each at `offset` as one
    /// consistent copy, rereading while the device changes them
    /// (`__virtio_cread_many`).
    fn cread_many(&self, offset: usize, buf: &mut [u8], bytes: usize) {
        let ops = &self.inner().ops;
        let mut generation = ops.generation();
        loop {
            let old = generation;
            for (at, field) in buf.chunks_mut(bytes).enumerate() {
                ops.get(offset + at * bytes, field);
            }
            generation = ops.generation();
            if generation == old {
                return;
            }
        }
    }

    /// Read a byte of the device-specific configuration. A field of up to
    /// four bytes is one access, consistent by itself: no generation.
    pub fn cread8(&self, offset: usize) -> u8 {
        let mut buf = [0; 1];
        self.inner().ops.get(offset, &mut buf);
        buf[0]
    }

    /// Read a little-endian 16-bit field of it.
    pub fn cread16(&self, offset: usize) -> u16 {
        let mut buf = [0; 2];
        self.inner().ops.get(offset, &mut buf);
        u16::from_le_bytes(buf)
    }

    /// Read a little-endian 32-bit field of it.
    pub fn cread32(&self, offset: usize) -> u32 {
        let mut buf = [0; 4];
        self.inner().ops.get(offset, &mut buf);
        u32::from_le_bytes(buf)
    }

    /// Read a little-endian 64-bit field of it, in two halves the
    /// generation keeps consistent.
    pub fn cread64(&self, offset: usize) -> u64 {
        let mut buf = [0; 8];
        self.cread_many(offset, &mut buf, 8);
        u64::from_le_bytes(buf)
    }

    /// Read `buf.len()` bytes of it, a byte at a time, as one consistent
    /// copy (`virtio_cread_bytes`).
    pub fn cread_bytes(&self, offset: usize, buf: &mut [u8]) {
        self.cread_many(offset, buf, 1);
    }

    /// Write a byte of the device-specific configuration.
    pub fn cwrite8(&self, offset: usize, value: u8) {
        self.inner().ops.set(offset, &[value]);
    }

    /// Write a little-endian 16-bit field of it.
    pub fn cwrite16(&self, offset: usize, value: u16) {
        self.inner().ops.set(offset, &value.to_le_bytes());
    }

    /// Write a little-endian 32-bit field of it.
    pub fn cwrite32(&self, offset: usize, value: u32) {
        self.inner().ops.set(offset, &value.to_le_bytes());
    }
}

impl Device<Bound> {
    /// Make the driver's queues (`virtio_find_vqs`): one per entry of
    /// `vqs`, `None` where the entry has no name.
    pub fn find_vqs(&self, vqs: &[VirtqueueInfo]) -> Result<Vec<Option<Virtqueue>>> {
        self.inner().ops.find_vqs(self.features(), vqs)
    }

    /// Make one queue (`virtio_find_single_vq`).
    pub fn find_single_vq(
        &self,
        name: &'static CStr,
        callback: Option<Callback>,
    ) -> Result<Virtqueue> {
        let mut vqs = self.find_vqs(&[VirtqueueInfo {
            name: Some(name),
            callback,
        }])?;
        vqs.pop().flatten().ok_or(EINVAL)
    }

    /// Tell the device the driver is ready (`virtio_device_ready`):
    /// queues may be used from here on. The bus does it after `probe`
    /// if the driver has not.
    pub fn device_ready(&self) {
        let inner = self.inner();
        let status = inner.ops.get_status();
        if status & status::DRIVER_OK != 0 {
            crate::dev_warn!(self.as_ref(), "virtio: device is ready already\n");
            return;
        }
        inner.ops.set_status(status | status::DRIVER_OK);
    }

    /// Reset the device (`virtio_reset_device`): it stops using memory
    /// and sending interrupts. The bus does it when the driver is
    /// unbound.
    pub fn reset_device(&self) {
        self.inner().ops.reset();
    }

    /// Hold configuration change reports back until
    /// [`config_driver_enable`](Device::config_driver_enable).
    pub fn config_driver_disable(&self) {
        self.inner().set_reporting(false, false);
    }

    /// Let configuration change reports through again, with one held
    /// back meanwhile.
    pub fn config_driver_enable(&self) {
        self.inner().set_reporting(false, true);
    }

    /// Report a configuration change to the driver as the device would
    /// (`virtio_config_changed`), for a driver that wants to read the
    /// configuration the way a change does. While reports are held back
    /// (by the driver, or by the bus until probing is done) it waits.
    pub fn config_changed(&self) {
        let inner = self.inner();
        let mut config = inner.config.lock();
        inner.changed_locked(&mut config);
    }
}

impl<Ctx: DeviceContext> AsRef<device::Device<Ctx>> for Device<Ctx> {
    fn as_ref(&self) -> &device::Device<Ctx> {
        &self.dev
    }
}

impl Clone for Device {
    fn clone(&self) -> Device {
        VirtioFamily::make::<Normal>(VirtioFamily::base_of::<Normal>(self).clone())
    }
}

impl AlwaysRefCounted for Device {}

impl<Ctx: DeviceContext> From<&Device<Ctx>> for ARef<Device> {
    fn from(device: &Device<Ctx>) -> ARef<Device> {
        ARef::from_owned(VirtioFamily::make::<Normal>(
            VirtioFamily::base_of::<Ctx>(device).clone(),
        ))
    }
}

impl fmt::Debug for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "virtio::Device({:?})", self.dev.name())
    }
}

/// Device numbers in use (Linux's `virtio_index_ida`).
static INDEX_IDA: Ida = Ida::new();

/// The number of a device, given back with it.
struct Index(u32);

impl Drop for Index {
    fn drop(&mut self) {
        INDEX_IDA.free(self.0);
    }
}

/// A device a transport registered; it is removed, its driver unbound
/// first, when this is dropped (Linux's `unregister_virtio_device`).
pub struct Registration {
    parent: Arc<DeviceInner>,
    inner: Arc<VirtioInner>,
}

impl Registration {
    /// Register a device of `parent`'s transport (Linux's
    /// `register_virtio_device`): it is reset, acknowledged and offered
    /// to the drivers. `ENODEV` if `parent` has no DMA.
    pub fn add(
        parent: &device::Device<Bound>,
        id: DeviceId,
        ops: Arc<dyn ConfigOps>,
    ) -> Result<Registration> {
        Registration::add_on(&BUS, parent, id, ops)
    }

    /// [`add`](Registration::add), with the device on `bus` (for tests).
    pub fn add_on(
        bus: &'static Bus,
        parent: &device::Device<Bound>,
        id: DeviceId,
        ops: Arc<dyn ConfigOps>,
    ) -> Result<Registration> {
        let index = Index(INDEX_IDA.alloc()?);
        let name = CString::try_from_fmt(format_args!("virtio{}", index.0))?;
        let inner = Arc::new(VirtioInner {
            index,
            id,
            ops,
            dma: DmaDevice::new(parent)?,
            features: AtomicU64::new(0),
            failed: AtomicBool::new(false),
            config: crate::sync::SpinLock::__new(ConfigState {
                core_enabled: false,
                driver_disabled: false,
                pending: false,
            }),
            config_changed: crate::sync::SpinLock::__new(None),
        });
        // Always reset first, in case a previous driver left it in a
        // mess, then acknowledge it.
        inner.ops.reset();
        inner.add_status(status::ACKNOWLEDGE);
        let parent = parent.inner_arc().clone();
        let base = VirtioBase {
            dev: DeviceInner::new_child(name, None, Some(parent.clone())),
            inner: inner.clone(),
        };
        bus.add(|adder| adder.push(base, None, Some(parent.clone())));
        bus.probe_all();
        Ok(Registration { parent, inner })
    }

    /// Report a configuration change to the driver, if one is bound and
    /// wants to know (`virtio_config_changed`); a transport calls it on
    /// its configuration interrupt.
    pub fn config_changed(&self) {
        let mut config = self.inner.config.lock();
        self.inner.changed_locked(&mut config);
    }

    /// A handle that reports configuration changes, for an interrupt
    /// handler.
    pub fn notifier(&self) -> ConfigNotifier {
        ConfigNotifier(self.inner.clone())
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        crate::driver::bus::remove_children_everywhere(&self.parent);
    }
}

/// Reports configuration changes of one device ([`Registration::notifier`]).
#[derive(Clone)]
pub struct ConfigNotifier(Arc<VirtioInner>);

impl ConfigNotifier {
    /// As [`Registration::config_changed`].
    pub fn config_changed(&self) {
        let mut config = self.0.config.lock();
        self.0.changed_locked(&mut config);
    }
}

/// A virtio driver.
pub trait Driver {
    /// What the driver knows about each device type it supports.
    type IdInfo: 'static;

    /// The driver's data for a bound device, which may borrow from the
    /// device for as long as it is bound.
    type Data<'bound>: Send + 'bound;

    /// The identifiers the driver supports.
    const ID_TABLE: IdTable<Self::IdInfo>;

    /// The device-type feature bits the driver understands (Linux's
    /// `feature_table`).
    const FEATURES: &'static [u32] = &[];

    /// Look at the device before the features are final, and drop some
    /// with [`Device::clear_feature`] (Linux's `validate`).
    fn validate(dev: &Device<Core<'_>>) -> Result {
        let _ = dev;
        Ok(())
    }

    /// Take over `dev`, which matched the entry with `id_info`.
    fn probe<'bound>(
        dev: &'bound Device<Core<'_>>,
        id_info: Option<&'bound Self::IdInfo>,
    ) -> impl PinInit<Self::Data<'bound>, Error> + 'bound;

    /// Called when the device is unbound, before it is reset and the
    /// driver's data and queues go (Linux's `remove`, without the reset
    /// and `del_vqs`, which the bus does).
    fn unbind<'bound>(dev: &'bound Device<Core<'_>>, this: core::pin::Pin<&Self::Data<'bound>>) {
        let _ = (dev, this);
    }

    /// The device changed its configuration (Linux's `config_changed`).
    /// Runs in the transport's interrupt handler: must not sleep.
    fn config_changed(dev: &Device) {
        let _ = dev;
    }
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

/// The feature bits in `table` (Linux's `feature_table`), as a mask.
fn feature_mask(table: &[u32]) -> u64 {
    table
        .iter()
        .filter(|&&fbit| fbit < 64)
        .fold(0, |mask, &fbit| mask | 1 << fbit)
}

/// The features a driver offering `driver` gets of a device offering
/// `device`, before the transport has its say: what both offer, plus every
/// transport feature the device offers (Linux's `virtio_dev_probe`).
fn negotiate(device: u64, driver: u64) -> u64 {
    let transport = (feature::TRANSPORT_F_START..feature::TRANSPORT_F_END)
        .fold(0u64, |mask, fbit| mask | 1 << fbit);
    device & driver | device & transport
}

/// Linux's `virtio_features_ok`: the features must include what Kestrel
/// needs, and the device must accept them.
fn features_ok(vdev: &Device<Core<'_>>) -> Result {
    let inner = vdev.inner();
    for (fbit, what) in [
        (feature::VERSION_1, "VIRTIO_F_VERSION_1"),
        (feature::ACCESS_PLATFORM, "VIRTIO_F_ACCESS_PLATFORM"),
    ] {
        if !vdev.has_feature(fbit) {
            crate::dev_warn!(vdev.as_ref(), "device must provide {}\n", what);
            return Err(ENODEV);
        }
    }
    inner.add_status(status::FEATURES_OK);
    let status = inner.ops.get_status();
    if status & status::FEATURES_OK == 0 {
        crate::dev_err!(
            vdev.as_ref(),
            "virtio: device refuses features: {:x}\n",
            status
        );
        return Err(ENODEV);
    }
    Ok(())
}

/// Everything of `virtio_dev_probe` before the driver's `probe`.
fn prepare<T: Driver>(vdev: &Device<Core<'_>>) -> Result {
    let inner = vdev.inner();
    // A device another driver failed on starts over. Otherwise it was
    // reset and acknowledged when it was found or last unbound, and Linux
    // goes straight on.
    if inner.failed.swap(false, Ordering::AcqRel) {
        inner.ops.reset();
        inner.add_status(status::ACKNOWLEDGE);
    }
    inner.add_status(status::DRIVER);
    let mut features = negotiate(inner.ops.get_features(), feature_mask(T::FEATURES));
    inner.ops.finalize_features(&mut features)?;
    inner.features.store(features, Ordering::Release);
    T::validate(vdev)?;
    let validated = vdev.features();
    if validated != features {
        let mut features = validated;
        inner.ops.finalize_features(&mut features)?;
        inner.features.store(features, Ordering::Release);
    }
    features_ok(vdev)
}

/// Stop a bound device before the machine goes down
/// (`virtio_device_shutdown`, the bus's shutdown for a driver without
/// one): queues broken so nothing kicks it after the reset, no callback
/// left running, then the reset, as the IOMMU's is next.
fn device_shutdown(inner: &VirtioInner) {
    inner.ops.break_vqs();
    inner.ops.synchronize_cbs();
    inner.ops.reset();
}

/// Stop the device and give its queues back, after a failed probe or an
/// unbind.
fn stop(inner: &VirtioInner) {
    inner.ops.reset();
    inner.ops.del_vqs();
}

impl<T: Driver + 'static> AnyDriver<Virtio> for Adapter<T> {
    fn name(&self) -> &'static str {
        self.name
    }

    fn match_node(&self, _node: &crate::device::property::FwNode) -> Option<usize> {
        None
    }

    fn match_name(&self, _name: &CStr) -> bool {
        false
    }

    fn match_base(&self, base: &VirtioBase) -> Option<usize> {
        T::ID_TABLE
            .ids()
            .iter()
            .position(|(id, _)| id.matches(&base.inner.id))
    }

    fn bind(&self, base: VirtioBase, id: Option<usize>) -> Result<Binding> {
        let name = self.name;
        let shutdown = base.inner.clone();
        Binding::start(move |unbound, outcome| async move {
            base.dev.bind(name);
            let vdev: Device<Core<'static>> = VirtioFamily::make(base.clone());
            let inner = base.inner.clone();
            let data = match prepare::<T>(&vdev) {
                Ok(()) => {
                    let info = id.and_then(|index| Some(T::ID_TABLE.ids().get(index)?.1));
                    report(&outcome, T::probe(&vdev, info).__pinned_init())
                }
                Err(error) => {
                    report::<()>(&outcome, Err(error));
                    None
                }
            };
            let Some(data) = data else {
                inner.add_status(status::FAILED);
                stop(&inner);
                inner.add_status(status::ACKNOWLEDGE | status::FAILED);
                inner.failed.store(true, Ordering::Release);
                base.dev.unbind();
                return;
            };
            if inner.ops.get_status() & status::DRIVER_OK == 0 {
                inner.add_status(status::DRIVER_OK);
            }
            let reporter = base.clone();
            *inner.config_changed.lock() = Some(Arc::new(move || {
                T::config_changed(&VirtioFamily::make::<Normal>(reporter.clone()));
            }));
            inner.set_reporting(true, true);
            {
                // The data lives in this block: the device is reset after
                // `unbind` and before the data is dropped.
                let data = pin!(data);
                unbound.await;
                inner.set_reporting(true, false);
                T::unbind(&vdev, data.as_ref());
                inner.ops.reset();
            }
            *inner.config_changed.lock() = None;
            stop(&inner);
            // Acknowledge the device's existence again.
            inner.add_status(status::ACKNOWLEDGE);
            base.dev.unbind();
        })
        .map(|binding| binding.on_shutdown(move || device_shutdown(&shutdown)))
    }
}

/// Declare a module with one virtio driver, as Linux's
/// `module_virtio_driver`.
#[macro_export]
macro_rules! module_virtio_driver {
    (type: $type:ty, name: $name:literal, $($rest:tt)*) => {
        static __VIRTIO_DRIVER: $crate::virtio::Adapter<$type> =
            $crate::virtio::Adapter::new($name);

        pub static THIS_MODULE: $crate::ThisModule = $crate::ThisModule::new(
            $name,
            $crate::module::ModuleDriver::Virtio(&__VIRTIO_DRIVER),
        );
    };
}

#[cfg(test)]
mod tests;
