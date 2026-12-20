// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2004 Freescale Semiconductor, Inc.

// Translated in part from Linux 7.3.5's drivers/net/phy/mdio_bus.c,
// mdio_bus_provider.c, phy_device.c (finding PHYs) and phy-core.c
// (indirect MMD access); Andy Fleming wrote them (GPL-2.0-or-later, used
// here under GPL-2.0-only).

//! MDIO buses (Linux's `struct mii_bus`): what a MAC driver with an MDIO
//! controller implements ([`MiiBus`]) and registers ([`register`]). The
//! bus is scanned for PHYs at its 32 addresses, through Clause 22's
//! identifier registers and, if the bus speaks it, Clause 45's; each PHY
//! found is offered to the PHY drivers.
//!
//! Linux's Rust crate has no MDIO bus API; this one is Kestrel's.

use rust_alloc::string::String;
use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use super::{C45Ids, Device, Phy};
use crate::error::{EIO, ENODEV, ENXIO, EOPNOTSUPP, Result};
use crate::sync::Mutex;
use crate::uapi::*;

/// The number of addresses on a bus (`PHY_MAX_ADDR`).
pub const PHY_MAX_ADDR: u8 = 32;

/// An MDIO bus's operations. Nothing is on an address that reads
/// `0xffff` (the bus's pull-ups).
pub trait MiiBus: Send + Sync {
    /// Read Clause 22 register `regnum` of the PHY at `addr`.
    fn read(&self, addr: u8, regnum: u8) -> Result<u16>;

    fn write(&self, addr: u8, regnum: u8, val: u16) -> Result;

    /// Whether the bus speaks Clause 45 (Linux: `read_c45` is set).
    fn has_c45(&self) -> bool {
        false
    }

    /// Read register `regnum` of MMD `devad` of the PHY at `addr`.
    fn read_c45(&self, _addr: u8, _devad: u8, _regnum: u16) -> Result<u16> {
        Err(EOPNOTSUPP)
    }

    fn write_c45(&self, _addr: u8, _devad: u8, _regnum: u16, _val: u16) -> Result {
        Err(EOPNOTSUPP)
    }

    /// Addresses not to scan, a bit for each (`phy_mask`).
    fn phy_mask(&self) -> u32 {
        0
    }
}

/// A registered bus.
pub(crate) struct Bus {
    id: String,
    ops: Arc<dyn MiiBus>,
    /// Linux's `mdio_lock`: one transaction at a time, and the indirect
    /// MMD accesses (three writes and a read) whole.
    lock: Mutex<()>,
}

impl Bus {
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    pub(crate) fn read(&self, addr: u8, regnum: u8) -> Result<u16> {
        let _held = self.lock.lock();
        self.ops.read(addr, regnum)
    }

    pub(crate) fn write(&self, addr: u8, regnum: u8, val: u16) -> Result {
        let _held = self.lock.lock();
        self.ops.write(addr, regnum, val)
    }

    pub(crate) fn read_c45(&self, addr: u8, devad: u8, regnum: u16) -> Result<u16> {
        let _held = self.lock.lock();
        self.ops.read_c45(addr, devad, regnum)
    }

    pub(crate) fn write_c45(&self, addr: u8, devad: u8, regnum: u16, val: u16) -> Result {
        let _held = self.lock.lock();
        self.ops.write_c45(addr, devad, regnum, val)
    }

    /// `mmd_phy_indirect`: select MMD `devad`'s register `regnum`
    /// through Clause 22's `MMD_CTRL` and `MMD_DATA`.
    fn indirect(&self, addr: u8, devad: u8, regnum: u16) -> Result {
        self.ops.write(addr, MII_MMD_CTRL as u8, devad.into())?;
        self.ops.write(addr, MII_MMD_DATA as u8, regnum)?;
        self.ops.write(
            addr,
            MII_MMD_CTRL as u8,
            u16::from(devad) | MII_MMD_CTRL_NOINCR as u16,
        )
    }

    pub(crate) fn read_indirect(&self, addr: u8, devad: u8, regnum: u16) -> Result<u16> {
        let _held = self.lock.lock();
        self.indirect(addr, devad, regnum)?;
        self.ops.read(addr, MII_MMD_DATA as u8)
    }

    pub(crate) fn write_indirect(&self, addr: u8, devad: u8, regnum: u16, val: u16) -> Result {
        let _held = self.lock.lock();
        self.indirect(addr, devad, regnum)?;
        self.ops.write(addr, MII_MMD_DATA as u8, val)
    }
}

/// Whether `id` says nothing is there (mostly ones).
fn absent(id: u32) -> bool {
    id & 0x1fff_ffff == 0x1fff_ffff
}

/// `get_phy_c22_id`.
fn c22_id(bus: &Bus, addr: u8) -> Result<u32> {
    let high = bus.read(addr, MII_PHYSID1 as u8).map_err(|_| EIO)?;
    let low = bus.read(addr, MII_PHYSID2 as u8).map_err(|_| EIO)?;
    let id = u32::from(high) << 16 | u32::from(low);
    if absent(id) {
        return Err(ENODEV);
    }
    Ok(id)
}

/// `get_phy_c45_devs_in_pkg`.
fn devs_in_pkg(bus: &Bus, addr: u8, devad: u8) -> Result<u32> {
    let high = bus
        .read_c45(addr, devad, MDIO_DEVS2 as u16)
        .map_err(|_| EIO)?;
    let low = bus
        .read_c45(addr, devad, MDIO_DEVS1 as u16)
        .map_err(|_| EIO)?;
    Ok(u32::from(high) << 16 | u32::from(low))
}

/// `phy_c45_probe_present`: whether MMD `devad` says a device is there.
fn present(bus: &Bus, addr: u8, devad: u8) -> Result<bool> {
    let stat2 = u32::from(bus.read_c45(addr, devad, MDIO_STAT2 as u16)?);
    Ok(stat2 & MDIO_STAT2_DEVPRST == MDIO_STAT2_DEVPRST_VAL)
}

/// `get_phy_c45_ids`.
fn c45_ids(bus: &Bus, addr: u8) -> Result<C45Ids> {
    let vendor = |devad: u8| devad == MDIO_MMD_VEND1 as u8 || devad == MDIO_MMD_VEND2 as u8;
    let mut devs = 0;
    // The first MMD with a devices-in-package list; MMD 0 is reserved.
    for devad in 1..32u8 {
        if devs != 0 && !absent(devs) {
            break;
        }
        if vendor(devad) && !present(bus, addr, devad).map_err(|_| EIO)? {
            continue;
        }
        devs = devs_in_pkg(bus, addr, devad)?;
    }
    if absent(devs) {
        // Some 10G PHYs list their devices only in MMD 0.
        devs = devs_in_pkg(bus, addr, 0)?;
        if absent(devs) {
            return Err(ENODEV);
        }
    }
    let mut ids = C45Ids::default();
    for devad in 1..32u8 {
        if devs & (1 << devad) == 0 {
            continue;
        }
        if vendor(devad) && !present(bus, addr, devad)? {
            continue;
        }
        let high = bus
            .read_c45(addr, devad, MII_PHYSID1 as u16)
            .map_err(|_| EIO)?;
        let low = bus
            .read_c45(addr, devad, MII_PHYSID2 as u16)
            .map_err(|_| EIO)?;
        ids.device_ids[usize::from(devad)] = u32::from(high) << 16 | u32::from(low);
    }
    ids.devices_in_package = devs;
    // Bit 0 says Clause 22 registers are there, not a device.
    ids.mmds_present = devs & !1;
    Ok(ids)
}

/// A registered bus and the PHYs found on it; dropped, they go.
pub struct Registration {
    phys: Vec<Arc<Phy>>,
}

/// Register the bus `id` (`mdiobus_register`): scan it, and offer what
/// is found to the PHY drivers. An error reading the bus fails the
/// registration.
pub fn register(id: &str, ops: Arc<dyn MiiBus>) -> Result<Registration> {
    let bus = Arc::new(Bus {
        id: id.into(),
        ops,
        lock: Mutex::__new(()),
    });
    let mask = bus.ops.phy_mask();
    let mut found: Vec<Device> = Vec::new();
    for addr in 0..PHY_MAX_ADDR {
        if mask & (1 << addr) != 0 {
            continue;
        }
        match c22_id(&bus, addr) {
            Ok(id) => found.push(Device::new(bus.clone(), addr, id, false, C45Ids::default())),
            Err(error) if error == ENODEV || error == ENXIO => {}
            Err(error) => return Err(error),
        }
    }
    if bus.ops.has_c45() {
        for addr in 0..PHY_MAX_ADDR {
            if mask & (1 << addr) != 0 || found.iter().any(|dev| dev.addr == addr) {
                continue;
            }
            match c45_ids(&bus, addr) {
                Ok(ids) => found.push(Device::new(bus.clone(), addr, 0, true, ids)),
                Err(error) if error == ENODEV || error == ENXIO => {}
                Err(error) => return Err(error),
            }
        }
    }
    let phys = found.into_iter().map(super::add).collect();
    Ok(Registration { phys })
}

impl Registration {
    /// The names of the PHYs found (`<bus>:<address>`).
    pub fn phys(&self) -> Vec<String> {
        self.phys.iter().map(|phy| phy.name.clone()).collect()
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        for phy in &self.phys {
            super::remove(phy);
        }
    }
}
