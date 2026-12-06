// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! SPMI, the System Power Management Interface: the two-wire bus between
//! an SoC and its power management chips.
//!
//! Linux's Rust crate has no SPMI API; this one is Kestrel's, shaped like
//! Linux's C one (`include/linux/spmi.h`, `drivers/spmi/spmi.c`). A
//! controller driver (Qualcomm's PMIC arbiter) registers its operations
//! with [`Registration::add`]; the controller's device tree node lists
//! the chips on the bus (`reg = <usid SPMI_USID>`), and each becomes a
//! [`Device`] on [`BUS`], named as Linux names them (`0-02`: controller
//! 0, slave 2). Drivers implement [`Driver`] and reach their chip's
//! registers through the `spmi_*` access functions on [`Device`], or a
//! register map from [`regmap_init_ext`].

use core::fmt;
use core::marker::PhantomData;
use core::pin::pin;
use core::sync::atomic::{AtomicU32, Ordering};

use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use crate::device::property::FwNode;
use crate::device::{self, Bound, Core, DeviceContext, DeviceInner, Family, Normal};
use crate::driver::bus::{AnyDriver, BusType};
use crate::driver::{Binding, report};
use crate::error::{EINVAL, ENODEV, Error, Result};
use crate::init::PinInit;
use crate::regmap::{Regmap, RegmapBus};
use crate::str::CString;
use crate::sync::aref::{ARef, AlwaysRefCounted};
use crate::{of, platform};

/// The highest slave identifier plus one.
pub const SPMI_MAX_SLAVE_ID: u32 = 16;

/// The `reg` cell that says a node's address is a unique slave ID (the
/// only kind Linux supports).
const SPMI_USID: u32 = 0;

/// SPMI commands (opcodes), as the controller's operations get them.
pub const SPMI_CMD_EXT_WRITE: u8 = 0x00;
/// Reset the slave.
pub const SPMI_CMD_RESET: u8 = 0x10;
/// Put the slave to sleep.
pub const SPMI_CMD_SLEEP: u8 = 0x11;
/// Shut the slave down.
pub const SPMI_CMD_SHUTDOWN: u8 = 0x12;
/// Wake the slave up.
pub const SPMI_CMD_WAKEUP: u8 = 0x13;
/// Authenticate.
pub const SPMI_CMD_AUTHENTICATE: u8 = 0x14;
/// Master read.
pub const SPMI_CMD_MSTR_READ: u8 = 0x15;
/// Master write.
pub const SPMI_CMD_MSTR_WRITE: u8 = 0x16;
/// Transfer bus ownership.
pub const SPMI_CMD_TRANSFER_BUS_OWNERSHIP: u8 = 0x1a;
/// Device descriptor block, master read.
pub const SPMI_CMD_DDB_MASTER_READ: u8 = 0x1b;
/// Device descriptor block, slave read.
pub const SPMI_CMD_DDB_SLAVE_READ: u8 = 0x1c;
/// Extended register read: 8-bit address, up to 16 bytes.
pub const SPMI_CMD_EXT_READ: u8 = 0x20;
/// Extended register write, long: 16-bit address, up to 8 bytes.
pub const SPMI_CMD_EXT_WRITEL: u8 = 0x30;
/// Extended register read, long: 16-bit address, up to 8 bytes.
pub const SPMI_CMD_EXT_READL: u8 = 0x38;
/// Register write: 5-bit address, one byte.
pub const SPMI_CMD_WRITE: u8 = 0x40;
/// Register read: 5-bit address, one byte.
pub const SPMI_CMD_READ: u8 = 0x60;
/// Register 0 write.
pub const SPMI_CMD_ZERO_WRITE: u8 = 0x80;

/// What a controller driver does, Linux's operations of
/// `struct spmi_controller`.
pub trait ControllerOps: Send + Sync + 'static {
    /// Send command `opcode` (no data) to slave `sid`. `EINVAL` if the
    /// controller has no such operation, as in Linux.
    fn cmd(&self, opcode: u8, sid: u8) -> Result {
        let _ = (opcode, sid);
        Err(EINVAL)
    }
    /// Read `buf.len()` bytes from register `addr` of slave `sid` with
    /// command `opcode`.
    fn read_cmd(&self, opcode: u8, sid: u8, addr: u16, buf: &mut [u8]) -> Result;
    /// Write `buf` to register `addr` of slave `sid` with command
    /// `opcode`.
    fn write_cmd(&self, opcode: u8, sid: u8, addr: u16, buf: &[u8]) -> Result;
}

/// A registered controller, Linux's `struct spmi_controller`.
pub struct Controller {
    nr: u32,
    ops: Arc<dyn ControllerOps>,
    /// Where its slaves' functions become platform devices: the bus of
    /// the controller's own device.
    platform: &'static platform::Bus,
}

impl Controller {
    /// The controller's number, as in its devices' names.
    pub fn nr(&self) -> u32 {
        self.nr
    }
}

static NEXT_CONTROLLER: AtomicU32 = AtomicU32::new(0);

/// A controller while it is registered; its devices are removed when
/// this is dropped (Linux's `spmi_controller_remove`).
pub struct Registration {
    parent: Arc<DeviceInner>,
}

impl Registration {
    /// Register a controller for `parent`, whose device tree node lists
    /// the slaves, and make a device of each: Linux's
    /// `spmi_controller_add`. The devices go when `parent`'s driver is
    /// unbound.
    pub fn add(
        parent: &platform::Device<Bound>,
        ops: Arc<dyn ControllerOps>,
    ) -> Result<Registration> {
        Registration::add_on(&BUS, parent, ops)
    }

    /// [`add`](Registration::add), with the devices on `bus` (for tests).
    pub fn add_on(
        bus: &'static Bus,
        parent: &platform::Device<Bound>,
        ops: Arc<dyn ControllerOps>,
    ) -> Result<Registration> {
        let node = parent.as_ref().fwnode().ok_or(ENODEV)?.clone();
        let ctrl = Arc::new(Controller {
            nr: NEXT_CONTROLLER.fetch_add(1, Ordering::Relaxed),
            ops,
            platform: parent.bus(),
        });
        let parent_dev = parent.as_ref().inner_arc().clone();
        bus.add(|adder| {
            for child in node.children() {
                let Some(usid) = slave_id(&parent_dev, &child) else {
                    continue;
                };
                let Ok(name) = CString::try_from_fmt(format_args!("{}-{:02x}", ctrl.nr, usid))
                else {
                    continue;
                };
                let base = SpmiBase {
                    dev: DeviceInner::new_child(
                        name,
                        Some((*child).clone()),
                        Some(parent_dev.clone()),
                    ),
                    ctrl: ctrl.clone(),
                    usid,
                };
                adder.push(base, Some((*child).clone()), Some(parent_dev.clone()));
            }
        });
        bus.probe_all();
        Ok(Registration { parent: parent_dev })
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        crate::driver::bus::remove_children_everywhere(&self.parent);
    }
}

/// The slave ID in `child`'s `reg`, if it is a device on the bus.
fn slave_id(parent: &DeviceInner, child: &FwNode) -> Option<u8> {
    let node = child.node();
    if !node.is_enabled() {
        return None;
    }
    let reg: Vec<u32> = node.cells("reg").collect();
    let report = |what: fmt::Arguments<'_>| {
        crate::print::print(
            crate::print::Level::Err,
            "spmi",
            format_args!(
                "{}: node {} {}\n",
                crate::fmt::Adapter(parent.name()),
                node.name(),
                what
            ),
        )
    };
    let [usid, kind] = reg[..] else {
        report(format_args!("does not have 'reg' property"));
        return None;
    };
    if kind != SPMI_USID {
        report(format_args!("contains unsupported 'reg' entry"));
        return None;
    }
    if usid >= SPMI_MAX_SLAVE_ID {
        report(format_args!("has an invalid usid"));
        return None;
    }
    Some(usid as u8)
}

/// What every context's SPMI device is made of.
#[doc(hidden)]
#[derive(Clone)]
pub struct SpmiBase {
    dev: Arc<DeviceInner>,
    ctrl: Arc<Controller>,
    usid: u8,
}

/// The SPMI bus type.
#[doc(hidden)]
pub struct Spmi;

impl BusType for Spmi {
    const NAME: &'static str = "spmi";
    type Base = SpmiBase;
    fn device(base: &SpmiBase) -> &Arc<DeviceInner> {
        &base.dev
    }
}

/// An SPMI bus: its devices and drivers.
pub type Bus = crate::driver::bus::Bus<Spmi>;

/// The kernel's SPMI bus, where every controller's slaves are.
pub static BUS: Bus = Bus::new();

/// The family of SPMI devices.
#[doc(hidden)]
pub struct SpmiFamily;

impl Family for SpmiFamily {
    type Base = SpmiBase;
    type At<C: DeviceContext> = Device<C>;
    fn base_of<C: DeviceContext>(at: &Device<C>) -> &SpmiBase {
        C::base::<SpmiFamily>(&at.lower)
    }
    fn make<C: DeviceContext>(base: SpmiBase) -> Device<C> {
        Device {
            dev: device::Device::from_inner(base.dev.clone()),
            lower: C::make::<SpmiFamily>(base),
        }
    }
}

/// A chip on an SPMI bus, Linux's `struct spmi_device`.
pub struct Device<Ctx: DeviceContext = Normal> {
    lower: Ctx::Repr<SpmiFamily>,
    dev: device::Device<Ctx>,
}

crate::__impl_context_deref!(Device, lower);

impl<Ctx: DeviceContext> Device<Ctx> {
    fn base(&self) -> &SpmiBase {
        SpmiFamily::base_of::<Ctx>(self)
    }

    fn read_cmd(&self, opcode: u8, addr: u16, buf: &mut [u8]) -> Result {
        let base = self.base();
        base.ctrl.ops.read_cmd(opcode, base.usid, addr, buf)
    }

    fn write_cmd(&self, opcode: u8, addr: u16, buf: &[u8]) -> Result {
        let base = self.base();
        base.ctrl.ops.write_cmd(opcode, base.usid, addr, buf)
    }

    /// The chip's unique slave ID.
    pub fn usid(&self) -> u8 {
        self.base().usid
    }

    /// The controller the chip is on.
    pub fn ctrl(&self) -> &Controller {
        &self.base().ctrl
    }

    /// Read register `addr` (5 bits): `spmi_register_read`.
    pub fn register_read(&self, addr: u8) -> Result<u8> {
        if addr > 0x1f {
            return Err(EINVAL);
        }
        let mut buf = [0];
        self.read_cmd(SPMI_CMD_READ, addr.into(), &mut buf)?;
        Ok(buf[0])
    }

    /// Read up to 16 bytes from register `addr` (8 bits) on:
    /// `spmi_ext_register_read`.
    pub fn ext_register_read(&self, addr: u8, buf: &mut [u8]) -> Result {
        if buf.is_empty() || buf.len() > 16 {
            return Err(EINVAL);
        }
        self.read_cmd(SPMI_CMD_EXT_READ, addr.into(), buf)
    }

    /// Read up to 8 bytes from register `addr` (16 bits) on:
    /// `spmi_ext_register_readl`.
    pub fn ext_register_readl(&self, addr: u16, buf: &mut [u8]) -> Result {
        if buf.is_empty() || buf.len() > 8 {
            return Err(EINVAL);
        }
        self.read_cmd(SPMI_CMD_EXT_READL, addr, buf)
    }

    /// Write `data` to register `addr` (5 bits): `spmi_register_write`.
    pub fn register_write(&self, addr: u8, data: u8) -> Result {
        if addr > 0x1f {
            return Err(EINVAL);
        }
        self.write_cmd(SPMI_CMD_WRITE, addr.into(), &[data])
    }

    /// Write `data` to register 0: `spmi_register_zero_write`.
    pub fn register_zero_write(&self, data: u8) -> Result {
        self.write_cmd(SPMI_CMD_ZERO_WRITE, 0, &[data])
    }

    /// Write up to 16 bytes to register `addr` (8 bits) on:
    /// `spmi_ext_register_write`.
    pub fn ext_register_write(&self, addr: u8, buf: &[u8]) -> Result {
        if buf.is_empty() || buf.len() > 16 {
            return Err(EINVAL);
        }
        self.write_cmd(SPMI_CMD_EXT_WRITE, addr.into(), buf)
    }

    /// Write up to 8 bytes to register `addr` (16 bits) on:
    /// `spmi_ext_register_writel`.
    pub fn ext_register_writel(&self, addr: u16, buf: &[u8]) -> Result {
        if buf.is_empty() || buf.len() > 8 {
            return Err(EINVAL);
        }
        self.write_cmd(SPMI_CMD_EXT_WRITEL, addr, buf)
    }

    fn command(&self, opcode: u8) -> Result {
        let base = self.base();
        base.ctrl.ops.cmd(opcode, base.usid)
    }

    /// `spmi_command_reset`.
    pub fn command_reset(&self) -> Result {
        self.command(SPMI_CMD_RESET)
    }

    /// `spmi_command_sleep`.
    pub fn command_sleep(&self) -> Result {
        self.command(SPMI_CMD_SLEEP)
    }

    /// `spmi_command_wakeup`.
    pub fn command_wakeup(&self) -> Result {
        self.command(SPMI_CMD_WAKEUP)
    }

    /// `spmi_command_shutdown`.
    pub fn command_shutdown(&self) -> Result {
        self.command(SPMI_CMD_SHUTDOWN)
    }
}

impl Device<Bound> {
    /// Make platform devices of the chip's child nodes (its functions)
    /// and offer them to the drivers, as Linux's
    /// `devm_of_platform_populate`: they go away when this device's
    /// driver is unbound. Returns how many were made.
    pub fn populate_children(&self) -> Result<usize> {
        let node = self.as_ref().fwnode().ok_or(ENODEV)?.clone();
        let base = self.base();
        Ok(platform::populate_children_of(
            base.ctrl.platform,
            &base.dev,
            &node,
        ))
    }
}

impl<Ctx: DeviceContext> AsRef<device::Device<Ctx>> for Device<Ctx> {
    fn as_ref(&self) -> &device::Device<Ctx> {
        &self.dev
    }
}

impl Clone for Device {
    fn clone(&self) -> Device {
        SpmiFamily::make::<Normal>(self.base().clone())
    }
}

impl AlwaysRefCounted for Device {}

impl<Ctx: DeviceContext> From<&Device<Ctx>> for ARef<Device> {
    fn from(device: &Device<Ctx>) -> ARef<Device> {
        ARef::from_owned(SpmiFamily::make::<Normal>(device.base().clone()))
    }
}

impl fmt::Debug for Device {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "spmi::Device({:?})", self.dev.name())
    }
}

/// An SPMI driver, Linux's `struct spmi_driver`.
pub trait Driver {
    /// What the driver knows about each device it supports.
    type IdInfo: 'static;

    /// The driver's data for a bound device, which may borrow from the
    /// device for as long as it is bound.
    type Data<'bound>: Send + 'bound;

    /// The device tree identifiers the driver supports.
    const OF_ID_TABLE: Option<of::IdTable<Self::IdInfo>> = None;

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

/// Turns a [`Driver`] into a driver the bus can hold.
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

impl<T: Driver + 'static> AnyDriver<Spmi> for Adapter<T> {
    fn name(&self) -> &'static str {
        self.name
    }

    fn match_node(&self, node: &FwNode) -> Option<usize> {
        of::match_node(T::OF_ID_TABLE?, node)
    }

    fn bind(&self, base: SpmiBase, id: Option<usize>) -> Result<Binding> {
        let name = self.name;
        Binding::start(move |unbound, outcome| async move {
            base.dev.bind(name);
            let sdev: Device<Core<'static>> = SpmiFamily::make(base.clone());
            // Its pins first, as Linux's driver core does for every bus.
            let pins = match crate::pinctrl::bind_pins(sdev.as_ref()) {
                Ok(pins) => pins,
                Err(error) => {
                    report::<()>(&outcome, Err(error));
                    base.dev.unbind();
                    return;
                }
            };
            let data = {
                let info = id.and_then(|index| Some(T::OF_ID_TABLE?.ids().get(index)?.1));
                report(&outcome, T::probe(&sdev, info).__pinned_init())
            };
            let Some(data) = data else {
                drop(pins);
                base.dev.unbind();
                return;
            };
            if let Some(pins) = &pins
                && let Err(error) = crate::pinctrl::init_done(pins)
            {
                crate::pr_err!(
                    "{}: failed to select the default pin state: {:?}\n",
                    sdev.as_ref().name(),
                    error
                );
            }
            {
                // The data lives in this block: dropped at its end, after
                // `unbind`, before the device is marked unbound.
                let data = pin!(data);
                unbound.await;
                T::unbind(&sdev, data.as_ref());
            }
            drop(pins);
            base.dev.unbind();
        })
    }
}

/// Declare an SPMI driver module: `module_spmi_driver!` in Linux.
#[macro_export]
macro_rules! module_spmi_driver {
    (type: $type:ty, name: $name:literal, $($rest:tt)*) => {
        static __SPMI_DRIVER: $crate::spmi::Adapter<$type> = $crate::spmi::Adapter::new($name);

        /// This module, for the kernel to start.
        pub static THIS_MODULE: $crate::ThisModule =
            $crate::ThisModule::new($name, $crate::module::ModuleDriver::Spmi(&__SPMI_DRIVER));
    };
}

/// A slave's extended register space as a register map of 8-bit
/// registers with 16-bit addresses: Linux's `regmap_init_spmi_ext`.
struct ExtBus(SpmiBase);

impl ExtBus {
    fn device(&self) -> Device {
        SpmiFamily::make::<Normal>(self.0.clone())
    }
}

impl RegmapBus for ExtBus {
    fn reg_read(&self, reg: u32) -> Result<u32> {
        let mut value = [0];
        self.raw_read(reg, &mut value)?;
        Ok(value[0].into())
    }

    fn reg_write(&self, reg: u32, value: u32) -> Result {
        let value = u8::try_from(value).map_err(|_| EINVAL)?;
        self.raw_write(reg, &[value])
    }

    /// `regmap_spmi_ext_read`: addresses below 0x100 with the shorter
    /// extended read, 16 bytes at a time, the rest 8 at a time.
    fn raw_read(&self, reg: u32, values: &mut [u8]) -> Result {
        let mut addr = u16::try_from(reg).map_err(|_| EINVAL)?;
        let sdev = self.device();
        let mut rest = values;
        while addr <= 0xff && !rest.is_empty() {
            let len = rest.len().min(16);
            let (now, later) = rest.split_at_mut(len);
            sdev.ext_register_read(addr as u8, now)?;
            addr += len as u16;
            rest = later;
        }
        while !rest.is_empty() {
            let len = rest.len().min(8);
            let (now, later) = rest.split_at_mut(len);
            sdev.ext_register_readl(addr, now)?;
            addr = addr.checked_add(len as u16).ok_or(EINVAL)?;
            rest = later;
        }
        Ok(())
    }

    /// `regmap_spmi_ext_gather_write`, split the same way.
    fn raw_write(&self, reg: u32, values: &[u8]) -> Result {
        let mut addr = u16::try_from(reg).map_err(|_| EINVAL)?;
        let sdev = self.device();
        let mut rest = values;
        while addr <= 0xff && !rest.is_empty() {
            let len = rest.len().min(16);
            let (now, later) = rest.split_at(len);
            sdev.ext_register_write(addr as u8, now)?;
            addr += len as u16;
            rest = later;
        }
        while !rest.is_empty() {
            let len = rest.len().min(8);
            let (now, later) = rest.split_at(len);
            sdev.ext_register_writel(addr, now)?;
            addr = addr.checked_add(len as u16).ok_or(EINVAL)?;
            rest = later;
        }
        Ok(())
    }
}

/// A register map over `sdev`'s extended register space (16-bit
/// addresses, 8-bit values): Linux's `devm_regmap_init_spmi_ext`.
pub fn regmap_init_ext<Ctx: DeviceContext>(sdev: &Device<Ctx>) -> Regmap {
    Regmap::init(Arc::new(ExtBus(sdev.base().clone())))
}

#[cfg(test)]
mod tests;
