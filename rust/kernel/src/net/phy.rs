// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2023 FUJITA Tomonori <fujita.tomonori@gmail.com>
// Copyright (c) 2004 Freescale Semiconductor, Inc.
// Copyright (c) 2006, 2007  Maciej W. Rozycki

// The API of Linux 7.3.5's rust/kernel/net/phy.rs (FUJITA Tomonori), on
// code translated in part from Linux 7.3.5's drivers/net/phy/phy_device.c,
// phy.c (Andy Fleming), phy-core.c, phy-c45.c and phy_caps.c
// (GPL-2.0-or-later and GPL-2.0-only, used here under GPL-2.0-only).

//! Network PHYs (Ethernet physical layer devices), as Linux's
//! `kernel::net::phy`.
//!
//! A PHY driver implements [`Driver`] and registers with
//! [`module_phy_driver!`](crate::module_phy_driver); PHYs are found on
//! MDIO buses ([`mdio`]) by their identifiers. As in Linux, what a driver
//! does not implement the generic code does (`genphy_*`, Clause 22, or
//! `genphy_c45_*`), and a PHY no driver claims gets the generic driver
//! when a MAC driver connects to it ([`connect`]). The state machine
//! (`phy_state_machine`) runs when the MAC driver calls
//! [`Connection::poll`]; Linux runs it every second from a workqueue.
//!
//! Where Kestrel differs from Linux: link modes are those up to
//! 5000baseT (ethtool's bits 0 to 48); there is no Energy Efficient
//! Ethernet, BASE-T1, master/slave configuration, cable test, paged
//! register access (`read_paged` is `EOPNOTSUPP`), interrupts, fixups,
//! SFP modules or `ethtool` interface.

pub mod fake;
pub mod mdio;
pub mod reg;
#[cfg(test)]
mod tests;

use rust_alloc::string::String;
use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use kestrel_core::sync::SpinLock;

use crate::device;
use crate::error::{EBUSY, EINVAL, EIO, ENODEV, ENOLINK, ENXIO, EOPNOTSUPP, Result};
use crate::str::CStr;
use crate::sync::Mutex;
use crate::time::Delta;
use crate::uapi::*;

/// A PHY's state, as Linux's `enum phy_state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum DeviceState {
    /// Not ready to be used.
    Down,
    /// Ready to be started.
    Ready,
    /// Stopped.
    Halted,
    /// Broken.
    Error,
    /// Started: autonegotiation is next.
    Up,
    /// The link is up.
    Running,
    /// The link is down.
    NoLink,
    /// Testing the cable.
    CableTest,
}

/// The duplex of the link.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DuplexMode {
    Full,
    Half,
    Unknown,
}

/// Ethtool's link mode bits (`ETHTOOL_LINK_MODE_*_BIT`) that Kestrel
/// knows, as a bitmap.
pub mod link_mode {
    pub const T10_HALF: u32 = 0;
    pub const T10_FULL: u32 = 1;
    pub const T100_HALF: u32 = 2;
    pub const T100_FULL: u32 = 3;
    pub const T1000_HALF: u32 = 4;
    pub const T1000_FULL: u32 = 5;
    pub const AUTONEG: u32 = 6;
    pub const TP: u32 = 7;
    pub const MII: u32 = 9;
    pub const T10000_FULL: u32 = 12;
    pub const PAUSE: u32 = 13;
    pub const ASYM_PAUSE: u32 = 14;
    pub const X2500_FULL: u32 = 15;
    pub const KX1000_FULL: u32 = 17;
    pub const KX4_10000_FULL: u32 = 18;
    pub const KR10000_FULL: u32 = 19;
    pub const X1000_FULL: u32 = 41;
    pub const CR10000_FULL: u32 = 42;
    pub const SR10000_FULL: u32 = 43;
    pub const LR10000_FULL: u32 = 44;
    pub const LRM10000_FULL: u32 = 45;
    pub const ER10000_FULL: u32 = 46;
    pub const T2500_FULL: u32 = 47;
    pub const T5000_FULL: u32 = 48;
}

const fn bit(mode: u32) -> u64 {
    1 << mode
}

/// Linux's `link_caps`, fastest first: a speed, a duplex, and the link
/// modes that have them.
const CAPS: [(i32, DuplexMode, u64); 9] = {
    use link_mode::*;
    [
        (
            SPEED_10000 as i32,
            DuplexMode::Full,
            bit(T10000_FULL)
                | bit(KX4_10000_FULL)
                | bit(KR10000_FULL)
                | bit(CR10000_FULL)
                | bit(SR10000_FULL)
                | bit(LR10000_FULL)
                | bit(LRM10000_FULL)
                | bit(ER10000_FULL),
        ),
        (SPEED_5000 as i32, DuplexMode::Full, bit(T5000_FULL)),
        (
            SPEED_2500 as i32,
            DuplexMode::Full,
            bit(X2500_FULL) | bit(T2500_FULL),
        ),
        (
            SPEED_1000 as i32,
            DuplexMode::Full,
            bit(T1000_FULL) | bit(KX1000_FULL) | bit(X1000_FULL),
        ),
        (SPEED_1000 as i32, DuplexMode::Half, bit(T1000_HALF)),
        (SPEED_100 as i32, DuplexMode::Full, bit(T100_FULL)),
        (SPEED_100 as i32, DuplexMode::Half, bit(T100_HALF)),
        (SPEED_10 as i32, DuplexMode::Full, bit(T10_FULL)),
        (SPEED_10 as i32, DuplexMode::Half, bit(T10_HALF)),
    ]
};

/// `phy_caps_lookup`: the capability of `speed` and `duplex` among those
/// `supported` has; unless `exact`, the fastest not faster, or the
/// slowest.
fn caps_lookup(
    speed: i32,
    duplex: DuplexMode,
    supported: u64,
    exact: bool,
) -> Option<(i32, DuplexMode, u64)> {
    let mut matched = None;
    let mut last = None;
    for cap in CAPS {
        if cap.2 & supported == 0 {
            continue;
        }
        last = Some(cap);
        if cap.0 == speed && cap.1 == duplex {
            return Some(cap);
        }
        if !exact {
            if matched.is_none() && cap.0 <= speed {
                matched = Some(cap);
            }
            if cap.0 < speed {
                break;
            }
        }
    }
    if matched.is_none() && !exact {
        matched = last;
    }
    matched
}

/// Set or clear `mode` in `modes`.
fn set_mode(modes: &mut u64, mode: u32, on: bool) {
    if on {
        *modes |= bit(mode);
    } else {
        *modes &= !bit(mode);
    }
}

/// `mii_adv_mod_linkmode_adv_t`.
fn mii_adv_mod_linkmode_adv(modes: &mut u64, adv: u32) {
    use link_mode::*;
    set_mode(modes, T10_HALF, adv & ADVERTISE_10HALF != 0);
    set_mode(modes, T10_FULL, adv & ADVERTISE_10FULL != 0);
    set_mode(modes, T100_HALF, adv & ADVERTISE_100HALF != 0);
    set_mode(modes, T100_FULL, adv & ADVERTISE_100FULL != 0);
    set_mode(modes, PAUSE, adv & ADVERTISE_PAUSE_CAP != 0);
    set_mode(modes, ASYM_PAUSE, adv & ADVERTISE_PAUSE_ASYM != 0);
}

/// `mii_lpa_mod_linkmode_lpa_t`.
fn mii_lpa_mod_linkmode_lpa(modes: &mut u64, lpa: u32) {
    mii_adv_mod_linkmode_adv(modes, lpa);
    set_mode(modes, link_mode::AUTONEG, lpa & LPA_LPACK != 0);
}

/// `mii_stat1000_mod_linkmode_lpa_t`.
fn mii_stat1000_mod_linkmode_lpa(modes: &mut u64, lpa: u32) {
    set_mode(modes, link_mode::T1000_HALF, lpa & LPA_1000HALF != 0);
    set_mode(modes, link_mode::T1000_FULL, lpa & LPA_1000FULL != 0);
}

/// `mii_10gbt_stat_mod_linkmode_lpa_t`.
fn mii_10gbt_stat_mod_linkmode_lpa(modes: &mut u64, lpa: u32) {
    set_mode(
        modes,
        link_mode::T2500_FULL,
        lpa & MDIO_AN_10GBT_STAT_LP2_5G != 0,
    );
    set_mode(
        modes,
        link_mode::T5000_FULL,
        lpa & MDIO_AN_10GBT_STAT_LP5G != 0,
    );
    set_mode(
        modes,
        link_mode::T10000_FULL,
        lpa & MDIO_AN_10GBT_STAT_LP10G != 0,
    );
}

/// `linkmode_adv_to_mii_adv_t`.
fn linkmode_adv_to_mii_adv(modes: u64) -> u16 {
    use link_mode::*;
    let mut adv = 0;
    for (mode, flag) in [
        (T10_HALF, ADVERTISE_10HALF),
        (T10_FULL, ADVERTISE_10FULL),
        (T100_HALF, ADVERTISE_100HALF),
        (T100_FULL, ADVERTISE_100FULL),
        (PAUSE, ADVERTISE_PAUSE_CAP),
        (ASYM_PAUSE, ADVERTISE_PAUSE_ASYM),
    ] {
        if modes & bit(mode) != 0 {
            adv |= flag;
        }
    }
    adv as u16
}

/// `linkmode_adv_to_mii_ctrl1000_t`.
fn linkmode_adv_to_mii_ctrl1000(modes: u64) -> u16 {
    let mut adv = 0;
    if modes & bit(link_mode::T1000_HALF) != 0 {
        adv |= ADVERTISE_1000HALF;
    }
    if modes & bit(link_mode::T1000_FULL) != 0 {
        adv |= ADVERTISE_1000FULL;
    }
    adv as u16
}

/// `linkmode_adv_to_mii_10gbt_adv_t`.
fn linkmode_adv_to_mii_10gbt_adv(modes: u64) -> u16 {
    let mut adv = 0;
    if modes & bit(link_mode::T2500_FULL) != 0 {
        adv |= MDIO_AN_10GBT_CTRL_ADV2_5G;
    }
    if modes & bit(link_mode::T5000_FULL) != 0 {
        adv |= MDIO_AN_10GBT_CTRL_ADV5G;
    }
    if modes & bit(link_mode::T10000_FULL) != 0 {
        adv |= MDIO_AN_10GBT_CTRL_ADV10G;
    }
    adv as u16
}

/// `mii_bmcr_encode_fixed`.
fn mii_bmcr_encode_fixed(speed: i32, duplex: DuplexMode) -> u16 {
    let mut bmcr = match speed {
        s if s == SPEED_2500 as i32 || s == SPEED_1000 as i32 => BMCR_SPEED1000,
        s if s == SPEED_100 as i32 => BMCR_SPEED100,
        _ => BMCR_SPEED10,
    };
    if duplex == DuplexMode::Full {
        bmcr |= BMCR_FULLDPLX;
    }
    bmcr as u16
}

/// The identifiers of a Clause 45 PHY's devices (`phy_c45_device_ids`).
#[derive(Clone, Copy, Debug)]
pub(crate) struct C45Ids {
    pub(crate) devices_in_package: u32,
    pub(crate) mmds_present: u32,
    pub(crate) device_ids: [u32; 32],
}

impl Default for C45Ids {
    fn default() -> C45Ids {
        C45Ids {
            devices_in_package: 0,
            mmds_present: 0,
            device_ids: [u32::MAX; 32],
        }
    }
}

/// The link as a PHY last read it, for the MAC driver.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Status {
    pub link: bool,
    /// In Mb/s; `SPEED_UNKNOWN` (-1) when not known.
    pub speed: i32,
    pub duplex: DuplexMode,
    pub pause: bool,
    pub asym_pause: bool,
}

/// What a MAC driver is told when the link changes (`adjust_link`).
pub type AdjustLink = Arc<dyn Fn(&Status) + Send + Sync>;

/// A PHY, as its driver sees it (Linux's `struct phy_device`). Drivers
/// get it while its lock is held.
pub struct Device {
    dev: device::Device,
    bus: Arc<mdio::Bus>,
    addr: u8,
    phy_id: u32,
    is_c45: bool,
    c45_ids: C45Ids,
    drv: Option<&'static DriverVTable>,
    state: DeviceState,
    link: bool,
    autoneg: bool,
    autoneg_complete: bool,
    speed: i32,
    duplex: DuplexMode,
    pause: bool,
    asym_pause: bool,
    is_gigabit_capable: bool,
    is_internal: bool,
    suspended: bool,
    supported: u64,
    advertising: u64,
    lp_advertising: u64,
    adjust_link: Option<AdjustLink>,
}

impl Device {
    /// `phy_device_create`.
    fn new(bus: Arc<mdio::Bus>, addr: u8, phy_id: u32, is_c45: bool, c45_ids: C45Ids) -> Device {
        let name = rust_alloc::format!("{}:{:02x}", bus.id(), addr);
        let name = crate::str::CString::try_from_str(&name).expect("a PHY's name");
        Device {
            dev: device::Device::from_inner(device::DeviceInner::new(name, None)),
            bus,
            addr,
            phy_id,
            is_c45,
            c45_ids,
            drv: None,
            state: DeviceState::Down,
            link: false,
            autoneg: true,
            autoneg_complete: false,
            speed: SPEED_UNKNOWN,
            duplex: DuplexMode::Unknown,
            pause: false,
            asym_pause: false,
            is_gigabit_capable: false,
            is_internal: false,
            suspended: false,
            supported: 0,
            advertising: 0,
            lp_advertising: 0,
            adjust_link: None,
        }
    }

    /// The PHY's identifier (zero for a Clause 45 PHY, whose devices have
    /// theirs).
    pub fn phy_id(&self) -> u32 {
        self.phy_id
    }

    pub fn state(&self) -> DeviceState {
        self.state
    }

    pub fn is_link_up(&self) -> bool {
        self.link
    }

    pub fn is_autoneg_enabled(&self) -> bool {
        self.autoneg
    }

    pub fn is_autoneg_completed(&self) -> bool {
        self.autoneg_complete
    }

    /// Set the speed in Mb/s (`SPEED_*`).
    pub fn set_speed(&mut self, speed: u32) {
        self.speed = speed as i32;
    }

    pub fn set_duplex(&mut self, mode: DuplexMode) {
        self.duplex = mode;
    }

    /// Read a register: `C22` on the MDIO bus, `C45` through the PHY's
    /// MMDs (directly or through Clause 22's indirect registers).
    pub fn read<R: reg::Register>(&mut self, reg: R) -> Result<u16> {
        reg.read(self)
    }

    /// Write a register.
    pub fn write<R: reg::Register>(&mut self, reg: R, val: u16) -> Result {
        reg.write(self, val)
    }

    /// `phy_read_paged`: Kestrel's drivers have no page callbacks.
    pub fn read_paged(&mut self, _page: u16, _regnum: u16) -> Result<u16> {
        Err(EOPNOTSUPP)
    }

    /// `phy_resolve_aneg_linkmode`: the speed and duplex both ends
    /// advertise, the fastest; then the pause modes.
    pub fn resolve_aneg_linkmode(&mut self) {
        let common = self.lp_advertising & self.advertising;
        if let Some((speed, duplex, _)) = CAPS.into_iter().find(|cap| cap.2 & common != 0) {
            self.speed = speed;
            self.duplex = duplex;
        }
        self.resolve_aneg_pause();
    }

    /// `phy_resolve_aneg_pause`.
    fn resolve_aneg_pause(&mut self) {
        if self.duplex == DuplexMode::Full {
            self.pause = self.lp_advertising & bit(link_mode::PAUSE) != 0;
            self.asym_pause = self.lp_advertising & bit(link_mode::ASYM_PAUSE) != 0;
        }
    }

    /// `genphy_soft_reset`: reset through `BMCR_RESET` and wait for it to
    /// end.
    pub fn genphy_soft_reset(&mut self) -> Result {
        let mut res = BMCR_RESET as u16;
        if self.autoneg {
            res |= BMCR_ANRESTART as u16;
        }
        self.phy_modify(MII_BMCR, BMCR_ISOLATE as u16, res)?;
        // Clause 22 says the reset sets the control registers to their
        // defaults: the PHY is powered up.
        self.suspended = false;
        self.poll_reset()?;
        if !self.autoneg {
            self.genphy_setup_forced()?;
        }
        Ok(())
    }

    /// `phy_poll_reset`: up to 0.6 s for `BMCR_RESET` to clear, then a
    /// millisecond more for slow chips.
    fn poll_reset(&mut self) -> Result {
        crate::io::poll::read_poll_timeout(
            || self.phy_read(MII_BMCR),
            |bmcr| u32::from(*bmcr) & BMCR_RESET == 0,
            Delta::from_millis(50),
            Delta::from_millis(600),
        )?;
        crate::time::delay::fsleep(Delta::from_millis(1));
        Ok(())
    }

    /// `phy_init_hw`: the driver's soft reset.
    pub fn init_hw(&mut self) -> Result {
        let Some(drv) = self.drv else {
            return Ok(());
        };
        if let Some(soft_reset) = drv.soft_reset {
            soft_reset(self)?;
            self.suspended = false;
        }
        Ok(())
    }

    /// `_phy_start_aneg`: configure autonegotiation (or the forced mode)
    /// and, if the PHY is started, look at the link.
    pub fn start_aneg(&mut self) -> Result {
        if self.drv.is_none() {
            return Err(EIO);
        }
        if !self.autoneg {
            self.sanitize_settings();
        }
        self.config_aneg()?;
        if self.state >= DeviceState::Up {
            self.check_link_status()?;
        }
        Ok(())
    }

    /// `genphy_resume`: power up.
    pub fn genphy_resume(&mut self) -> Result {
        self.phy_clear_bits(MII_BMCR, BMCR_PDOWN as u16)
    }

    /// `genphy_suspend`: power down.
    pub fn genphy_suspend(&mut self) -> Result {
        self.phy_set_bits(MII_BMCR, BMCR_PDOWN as u16)
    }

    /// The generic status read of clause `R` (`genphy_read_status` or
    /// `genphy_c45_read_status`).
    pub fn genphy_read_status<R: reg::Register>(&mut self) -> Result<u16> {
        R::read_status(self)
    }

    /// `genphy_update_link`: the link and autonegotiation bits of
    /// `BMSR`, which latches a lost link low.
    pub fn genphy_update_link(&mut self) -> Result {
        let bmcr = self.phy_read(MII_BMCR)?;
        let mut status = 0;
        // Autonegotiation restarts: the status is stale.
        if u32::from(bmcr) & BMCR_ANRESTART == 0 {
            // Kestrel always polls: a link that was up is read once, so
            // that a loss latched since is seen.
            let mut done = false;
            if !self.link {
                status = self.phy_read(MII_BMSR)?;
                done = u32::from(status) & BMSR_LSTATUS != 0;
            }
            if !done {
                status = self.phy_read(MII_BMSR)?;
            }
        }
        let status = u32::from(status);
        self.link = status & BMSR_LSTATUS != 0;
        self.autoneg_complete = status & BMSR_ANEGCOMPLETE != 0;
        // A link reported before autonegotiation completed is not one.
        if self.autoneg && !self.autoneg_complete {
            self.link = false;
        }
        Ok(())
    }

    /// `genphy_read_lpa`: what the link partner advertises.
    pub fn genphy_read_lpa(&mut self) -> Result {
        if !self.autoneg {
            self.lp_advertising = 0;
            return Ok(());
        }
        if !self.autoneg_complete {
            mii_stat1000_mod_linkmode_lpa(&mut self.lp_advertising, 0);
            mii_lpa_mod_linkmode_lpa(&mut self.lp_advertising, 0);
            return Ok(());
        }
        if self.is_gigabit_capable {
            let lpagb = u32::from(self.phy_read(MII_STAT1000)?);
            if lpagb & LPA_1000MSFAIL != 0 {
                let adv = u32::from(self.phy_read(MII_CTRL1000)?);
                if adv & CTL1000_ENABLE_MASTER != 0 {
                    crate::dev_err!(
                        self.dev,
                        "Master/Slave resolution failed, maybe conflicting manual settings?\n"
                    );
                } else {
                    crate::dev_err!(self.dev, "Master/Slave resolution failed\n");
                }
                return Err(ENOLINK);
            }
            mii_stat1000_mod_linkmode_lpa(&mut self.lp_advertising, lpagb);
        }
        let lpa = u32::from(self.phy_read(MII_LPA)?);
        mii_lpa_mod_linkmode_lpa(&mut self.lp_advertising, lpa);
        Ok(())
    }

    /// `genphy_read_abilities`: what `BMSR` and `ESTATUS` say the PHY
    /// can do.
    pub fn genphy_read_abilities(&mut self) -> Result {
        use link_mode::*;
        self.supported |= bit(AUTONEG) | bit(TP) | bit(MII);
        let bmsr = u32::from(self.phy_read(MII_BMSR)?);
        let supported = &mut self.supported;
        set_mode(supported, AUTONEG, bmsr & BMSR_ANEGCAPABLE != 0);
        set_mode(supported, T100_FULL, bmsr & BMSR_100FULL != 0);
        set_mode(supported, T100_HALF, bmsr & BMSR_100HALF != 0);
        set_mode(supported, T10_FULL, bmsr & BMSR_10FULL != 0);
        set_mode(supported, T10_HALF, bmsr & BMSR_10HALF != 0);
        if bmsr & BMSR_ESTATEN != 0 {
            let estatus = u32::from(self.phy_read(MII_ESTATUS)?);
            let supported = &mut self.supported;
            set_mode(supported, T1000_FULL, estatus & ESTATUS_1000_TFULL != 0);
            set_mode(supported, T1000_HALF, estatus & ESTATUS_1000_THALF != 0);
            set_mode(supported, X1000_FULL, estatus & ESTATUS_1000_XFULL != 0);
        }
        Ok(())
    }
}

/// Kestrel's view of a PHY for the MAC driver and the tests: its link
/// modes and speed.
impl Device {
    /// The link modes the PHY supports, a bitmap of [`link_mode`] bits.
    pub fn supported(&self) -> u64 {
        self.supported
    }

    /// The link modes it advertises.
    pub fn advertising(&self) -> u64 {
        self.advertising
    }

    /// Set what it advertises (masked by what it supports when
    /// autonegotiation is configured).
    pub fn set_advertising(&mut self, modes: u64) {
        self.advertising = modes;
    }

    /// The link modes the link partner advertises.
    pub fn lp_advertising(&self) -> u64 {
        self.lp_advertising
    }

    /// Turn autonegotiation on or off (`AUTONEG_ENABLE`), with the
    /// speed and duplex to force when it is off.
    pub fn set_autoneg(&mut self, on: bool, speed: u32, duplex: DuplexMode) {
        self.autoneg = on;
        self.speed = speed as i32;
        self.duplex = duplex;
    }

    /// The link as last read.
    pub fn status(&self) -> Status {
        Status {
            link: self.link,
            speed: self.speed,
            duplex: self.duplex,
            pause: self.pause,
            asym_pause: self.asym_pause,
        }
    }

    /// The name of the driver bound to it, if any.
    pub fn driver_name(&self) -> Option<&'static CStr> {
        self.drv.map(|drv| drv.name)
    }

    /// Whether it is suspended (powered down by its driver).
    pub fn is_suspended(&self) -> bool {
        self.suspended
    }
}

/// Register access and the generic code (`phy-core.c`, `phy_device.c`).
impl Device {
    /// `phy_read`.
    fn phy_read(&mut self, regnum: u32) -> Result<u16> {
        self.bus.read(self.addr, regnum as u8)
    }

    /// `phy_write`.
    fn phy_write(&mut self, regnum: u32, val: u16) -> Result {
        self.bus.write(self.addr, regnum as u8, val)
    }

    /// `phy_modify_changed`: whether the register changed.
    fn phy_modify_changed(&mut self, regnum: u32, mask: u16, set: u16) -> Result<bool> {
        let old = self.phy_read(regnum)?;
        let new = (old & !mask) | set;
        if new != old {
            self.phy_write(regnum, new)?;
        }
        Ok(new != old)
    }

    fn phy_modify(&mut self, regnum: u32, mask: u16, set: u16) -> Result {
        self.phy_modify_changed(regnum, mask, set).map(|_| ())
    }

    fn phy_set_bits(&mut self, regnum: u32, bits: u16) -> Result {
        self.phy_modify(regnum, 0, bits)
    }

    fn phy_clear_bits(&mut self, regnum: u32, bits: u16) -> Result {
        self.phy_modify(regnum, bits, 0)
    }

    /// `phy_read_mmd`: the driver's `read_mmd` if it has one, else
    /// Clause 45 or Clause 22's indirect access (`mmd_phy_read`).
    pub(crate) fn read_mmd(&mut self, devad: u8, regnum: u16) -> Result<u16> {
        if devad > 32 {
            return Err(EINVAL);
        }
        if let Some(read_mmd) = self.drv.and_then(|drv| drv.read_mmd) {
            return read_mmd(self, devad, regnum);
        }
        if self.is_c45 {
            self.bus.read_c45(self.addr, devad, regnum)
        } else {
            self.bus.read_indirect(self.addr, devad, regnum)
        }
    }

    /// `phy_write_mmd`.
    pub(crate) fn write_mmd(&mut self, devad: u8, regnum: u16, val: u16) -> Result {
        if devad > 32 {
            return Err(EINVAL);
        }
        if let Some(write_mmd) = self.drv.and_then(|drv| drv.write_mmd) {
            return write_mmd(self, devad, regnum, val);
        }
        if self.is_c45 {
            self.bus.write_c45(self.addr, devad, regnum, val)
        } else {
            self.bus.write_indirect(self.addr, devad, regnum, val)
        }
    }

    fn modify_mmd_changed(&mut self, devad: u32, regnum: u32, mask: u16, set: u16) -> Result<bool> {
        let old = self.read_mmd(devad as u8, regnum as u16)?;
        let new = (old & !mask) | set;
        if new != old {
            self.write_mmd(devad as u8, regnum as u16, new)?;
        }
        Ok(new != old)
    }

    fn mmd(&mut self, devad: u32, regnum: u32) -> Result<u32> {
        self.read_mmd(devad as u8, regnum as u16).map(u32::from)
    }

    /// `phy_sanitize_settings`: a forced speed and duplex the PHY has.
    fn sanitize_settings(&mut self) {
        match caps_lookup(self.speed, self.duplex, self.supported, false) {
            Some((speed, duplex, _)) => {
                self.speed = speed;
                self.duplex = duplex;
            }
            None => {
                self.speed = SPEED_UNKNOWN;
                self.duplex = DuplexMode::Unknown;
            }
        }
    }

    /// `genphy_setup_forced`.
    fn genphy_setup_forced(&mut self) -> Result {
        self.pause = false;
        self.asym_pause = false;
        let ctl = mii_bmcr_encode_fixed(self.speed, self.duplex);
        let keep = (BMCR_LOOPBACK | BMCR_ISOLATE | BMCR_PDOWN) as u16;
        self.phy_modify(MII_BMCR, !keep, ctl)
    }

    /// `genphy_config_advert`: whether the advertisement changed.
    fn genphy_config_advert(&mut self, advert: u64) -> Result<bool> {
        let mask = (ADVERTISE_ALL | ADVERTISE_100BASE4 | ADVERTISE_PAUSE_CAP | ADVERTISE_PAUSE_ASYM)
            as u16;
        let mut changed =
            self.phy_modify_changed(MII_ADVERTISE, mask, linkmode_adv_to_mii_adv(advert))?;
        let bmsr = u32::from(self.phy_read(MII_BMSR)?);
        // Only PHYs with extended status have 1000BASE-T registers.
        if bmsr & BMSR_ESTATEN == 0 {
            return Ok(changed);
        }
        let mask = (ADVERTISE_1000FULL | ADVERTISE_1000HALF) as u16;
        changed |=
            self.phy_modify_changed(MII_CTRL1000, mask, linkmode_adv_to_mii_ctrl1000(advert))?;
        Ok(changed)
    }

    /// `genphy_restart_aneg`.
    fn genphy_restart_aneg(&mut self) -> Result {
        self.phy_modify(
            MII_BMCR,
            BMCR_ISOLATE as u16,
            (BMCR_ANENABLE | BMCR_ANRESTART) as u16,
        )
    }

    /// `genphy_check_and_restart_aneg`.
    fn genphy_check_and_restart_aneg(&mut self, mut restart: bool) -> Result {
        if !restart {
            // The advertisement is the same; autonegotiation may never
            // have been on.
            let bmcr = u32::from(self.phy_read(MII_BMCR)?);
            restart = bmcr & BMCR_ANENABLE == 0 || bmcr & BMCR_ISOLATE != 0;
        }
        if restart {
            self.genphy_restart_aneg()?;
        }
        Ok(())
    }

    /// `genphy_config_aneg`.
    fn genphy_config_aneg(&mut self) -> Result {
        let advert = if self.autoneg {
            self.advertising &= self.supported;
            self.advertising
        } else if self.speed < SPEED_1000 as i32 {
            return self.genphy_setup_forced();
        } else {
            // Gigabit and faster need autonegotiation even when forced:
            // advertise only the forced mode.
            caps_lookup(self.speed, self.duplex, self.supported, true)
                .map_or(0, |cap| cap.2 & self.supported)
        };
        let changed = self.genphy_config_advert(advert)?;
        self.genphy_check_and_restart_aneg(changed)
    }

    /// `genphy_read_status_fixed`: the forced speed and duplex from
    /// `BMCR`.
    fn genphy_read_status_fixed(&mut self) -> Result {
        let bmcr = u32::from(self.phy_read(MII_BMCR)?);
        self.duplex = if bmcr & BMCR_FULLDPLX != 0 {
            DuplexMode::Full
        } else {
            DuplexMode::Half
        };
        self.speed = if bmcr & BMCR_SPEED1000 != 0 {
            SPEED_1000 as i32
        } else if bmcr & BMCR_SPEED100 != 0 {
            SPEED_100 as i32
        } else {
            SPEED_10 as i32
        };
        Ok(())
    }

    /// `genphy_read_status`.
    pub(crate) fn genphy_read_status_c22(&mut self) -> Result<u16> {
        let old_link = self.link;
        self.genphy_update_link()?;
        // Nothing can have changed.
        if self.autoneg && old_link && self.link {
            return Ok(0);
        }
        self.speed = SPEED_UNKNOWN;
        self.duplex = DuplexMode::Unknown;
        self.pause = false;
        self.asym_pause = false;
        self.genphy_read_lpa()?;
        if self.autoneg && self.autoneg_complete {
            self.resolve_aneg_linkmode();
        } else if !self.autoneg {
            self.genphy_read_status_fixed()?;
        }
        Ok(0)
    }
}

/// Clause 45 (`phy-c45.c`), without BASE-T1 and EEE.
impl Device {
    /// `genphy_c45_read_link`: up when every MMD that reports a link
    /// does (Kestrel: the PMA/PMD), unless autonegotiation restarts.
    fn genphy_c45_read_link(&mut self) -> Result {
        if self.c45_ids.mmds_present & MDIO_DEVS_AN != 0 {
            let ctrl1 = self.mmd(MDIO_MMD_AN, MDIO_CTRL1)?;
            if ctrl1 & MDIO_AN_CTRL1_RESTART != 0 {
                self.link = false;
                return Ok(());
            }
        }
        let mut link = true;
        let mut mmd_mask = MDIO_DEVS_PMAPMD;
        while mmd_mask != 0 && link {
            let devad = mmd_mask.trailing_zeros();
            mmd_mask &= !(1 << devad);
            // Latched low: a link that was up is read once.
            if !self.link {
                let stat1 = self.mmd(devad, MDIO_STAT1)?;
                if stat1 & MDIO_STAT1_LSTATUS != 0 {
                    continue;
                }
            }
            let stat1 = self.mmd(devad, MDIO_STAT1)?;
            if stat1 & MDIO_STAT1_LSTATUS == 0 {
                link = false;
            }
        }
        self.link = link;
        Ok(())
    }

    /// `genphy_c45_read_lpa`.
    fn genphy_c45_read_lpa(&mut self) -> Result {
        let stat1 = self.mmd(MDIO_MMD_AN, MDIO_STAT1)?;
        if stat1 & MDIO_AN_STAT1_COMPLETE == 0 {
            set_mode(&mut self.lp_advertising, link_mode::AUTONEG, false);
            mii_10gbt_stat_mod_linkmode_lpa(&mut self.lp_advertising, 0);
            mii_adv_mod_linkmode_adv(&mut self.lp_advertising, 0);
            self.pause = false;
            self.asym_pause = false;
            return Ok(());
        }
        self.autoneg_complete = true;
        set_mode(
            &mut self.lp_advertising,
            link_mode::AUTONEG,
            stat1 & MDIO_AN_STAT1_LPABLE != 0,
        );
        let lpa = self.mmd(MDIO_MMD_AN, MDIO_AN_LPA)?;
        mii_adv_mod_linkmode_adv(&mut self.lp_advertising, lpa);
        self.pause = lpa & LPA_PAUSE_CAP != 0;
        self.asym_pause = lpa & LPA_PAUSE_ASYM != 0;
        let lpa = self.mmd(MDIO_MMD_AN, MDIO_AN_10GBT_STAT)?;
        mii_10gbt_stat_mod_linkmode_lpa(&mut self.lp_advertising, lpa);
        Ok(())
    }

    /// `genphy_c45_read_pma`: the forced speed from the PMA/PMD.
    fn genphy_c45_read_pma(&mut self) -> Result {
        self.lp_advertising = 0;
        let ctrl1 = self.mmd(MDIO_MMD_PMAPMD, MDIO_CTRL1)?;
        self.speed = match ctrl1 & MDIO_CTRL1_SPEEDSEL {
            0 => SPEED_10 as i32,
            MDIO_PMA_CTRL1_SPEED100 => SPEED_100 as i32,
            MDIO_PMA_CTRL1_SPEED1000 => SPEED_1000 as i32,
            MDIO_PMA_CTRL1_SPEED2_5G => SPEED_2500 as i32,
            MDIO_PMA_CTRL1_SPEED5G => SPEED_5000 as i32,
            MDIO_CTRL1_SPEED10G => SPEED_10000 as i32,
            _ => SPEED_UNKNOWN,
        };
        self.duplex = DuplexMode::Full;
        Ok(())
    }

    /// `genphy_c45_read_status`.
    pub(crate) fn genphy_c45_read_status(&mut self) -> Result<u16> {
        self.genphy_c45_read_link()?;
        self.speed = SPEED_UNKNOWN;
        self.duplex = DuplexMode::Unknown;
        self.pause = false;
        self.asym_pause = false;
        if self.autoneg {
            self.genphy_c45_read_lpa()?;
            self.resolve_aneg_linkmode();
        } else {
            self.genphy_c45_read_pma()?;
        }
        Ok(0)
    }

    /// `genphy_c45_pma_read_abilities`, without BASE-T1 and EEE.
    fn genphy_c45_pma_read_abilities(&mut self) -> Result {
        use link_mode::*;
        set_mode(&mut self.supported, AUTONEG, false);
        if self.c45_ids.mmds_present & MDIO_DEVS_AN != 0 {
            let stat1 = self.mmd(MDIO_MMD_AN, MDIO_STAT1)?;
            set_mode(
                &mut self.supported,
                AUTONEG,
                stat1 & MDIO_AN_STAT1_ABLE != 0,
            );
        }
        let stat2 = self.mmd(MDIO_MMD_PMAPMD, MDIO_STAT2)?;
        let s = &mut self.supported;
        set_mode(s, SR10000_FULL, stat2 & MDIO_PMA_STAT2_10GBSR != 0);
        set_mode(s, LR10000_FULL, stat2 & MDIO_PMA_STAT2_10GBLR != 0);
        set_mode(s, ER10000_FULL, stat2 & MDIO_PMA_STAT2_10GBER != 0);
        if stat2 & MDIO_PMA_STAT2_EXTABLE != 0 {
            let ext = self.mmd(MDIO_MMD_PMAPMD, MDIO_PMA_EXTABLE)?;
            let s = &mut self.supported;
            set_mode(s, LRM10000_FULL, ext & MDIO_PMA_EXTABLE_10GBLRM != 0);
            set_mode(s, T10000_FULL, ext & MDIO_PMA_EXTABLE_10GBT != 0);
            set_mode(s, KX4_10000_FULL, ext & MDIO_PMA_EXTABLE_10GBKX4 != 0);
            set_mode(s, KR10000_FULL, ext & MDIO_PMA_EXTABLE_10GBKR != 0);
            set_mode(s, T1000_FULL, ext & MDIO_PMA_EXTABLE_1000BT != 0);
            set_mode(s, KX1000_FULL, ext & MDIO_PMA_EXTABLE_1000BKX != 0);
            set_mode(s, T100_FULL, ext & MDIO_PMA_EXTABLE_100BTX != 0);
            set_mode(s, T100_HALF, ext & MDIO_PMA_EXTABLE_100BTX != 0);
            set_mode(s, T10_FULL, ext & MDIO_PMA_EXTABLE_10BT != 0);
            set_mode(s, T10_HALF, ext & MDIO_PMA_EXTABLE_10BT != 0);
            if ext & MDIO_PMA_EXTABLE_NBT != 0 {
                let ng = self.mmd(MDIO_MMD_PMAPMD, MDIO_PMA_NG_EXTABLE)?;
                let s = &mut self.supported;
                set_mode(s, T2500_FULL, ng & MDIO_PMA_NG_EXTABLE_2_5GBT != 0);
                set_mode(s, T5000_FULL, ng & MDIO_PMA_NG_EXTABLE_5GBT != 0);
            }
        }
        Ok(())
    }

    /// `genphy_c45_pma_setup_forced`, then autonegotiation off.
    fn genphy_c45_pma_setup_forced(&mut self) -> Result {
        if self.duplex != DuplexMode::Full {
            return Err(EINVAL);
        }
        let mut ctrl1 = self.mmd(MDIO_MMD_PMAPMD, MDIO_CTRL1)?;
        let mut ctrl2 = self.mmd(MDIO_MMD_PMAPMD, MDIO_CTRL2)?;
        ctrl1 &= !MDIO_CTRL1_SPEEDSEL;
        // The PMA/PMD type selection is 7 bits on newer PHYs.
        ctrl2 &= !(MDIO_PMA_CTRL2_TYPE | 0x30);
        let (speed1, type2) = match self.speed {
            s if s == SPEED_10 as i32 => (0, MDIO_PMA_CTRL2_10BT),
            s if s == SPEED_100 as i32 => (MDIO_PMA_CTRL1_SPEED100, MDIO_PMA_CTRL2_100BTX),
            s if s == SPEED_1000 as i32 => (MDIO_PMA_CTRL1_SPEED1000, MDIO_PMA_CTRL2_1000BT),
            s if s == SPEED_2500 as i32 => (MDIO_PMA_CTRL1_SPEED2_5G, MDIO_PMA_CTRL2_2_5GBT),
            s if s == SPEED_5000 as i32 => (MDIO_PMA_CTRL1_SPEED5G, MDIO_PMA_CTRL2_5GBT),
            s if s == SPEED_10000 as i32 => (MDIO_CTRL1_SPEED10G, MDIO_PMA_CTRL2_10GBT),
            _ => return Err(EINVAL),
        };
        ctrl1 |= speed1;
        ctrl2 |= type2;
        self.write_mmd(MDIO_MMD_PMAPMD as u8, MDIO_CTRL1 as u16, ctrl1 as u16)?;
        self.write_mmd(MDIO_MMD_PMAPMD as u8, MDIO_CTRL2 as u16, ctrl2 as u16)?;
        if self.c45_ids.mmds_present & MDIO_DEVS_AN != 0 {
            let bits = (MDIO_AN_CTRL1_ENABLE | MDIO_AN_CTRL1_RESTART) as u16;
            self.modify_mmd_changed(MDIO_MMD_AN, MDIO_CTRL1, bits, 0)?;
        }
        Ok(())
    }

    /// `genphy_c45_config_aneg`, without master/slave.
    fn genphy_c45_config_aneg(&mut self) -> Result {
        if !self.autoneg {
            return self.genphy_c45_pma_setup_forced();
        }
        self.advertising &= self.supported;
        let mask = (ADVERTISE_ALL | ADVERTISE_100BASE4 | ADVERTISE_PAUSE_CAP | ADVERTISE_PAUSE_ASYM)
            as u16;
        let advert = self.advertising;
        let mut changed = self.modify_mmd_changed(
            MDIO_MMD_AN,
            MDIO_AN_ADVERTISE,
            mask,
            linkmode_adv_to_mii_adv(advert),
        )?;
        let mask = (MDIO_AN_10GBT_CTRL_ADV10G
            | MDIO_AN_10GBT_CTRL_ADV5G
            | MDIO_AN_10GBT_CTRL_ADV2_5G) as u16;
        changed |= self.modify_mmd_changed(
            MDIO_MMD_AN,
            MDIO_AN_10GBT_CTRL,
            mask,
            linkmode_adv_to_mii_10gbt_adv(advert),
        )?;
        let restart = changed || self.mmd(MDIO_MMD_AN, MDIO_CTRL1)? & MDIO_AN_CTRL1_ENABLE == 0;
        if restart {
            let bits = (MDIO_AN_CTRL1_ENABLE | MDIO_AN_CTRL1_RESTART) as u16;
            self.modify_mmd_changed(MDIO_MMD_AN, MDIO_CTRL1, 0, bits)?;
        }
        Ok(())
    }
}

/// The state machine (`phy.c`).
impl Device {
    /// `phy_read_status`.
    fn read_status(&mut self) -> Result {
        match self.drv.and_then(|drv| drv.read_status) {
            Some(read_status) => read_status(self).map(|_| ()),
            None if self.is_c45 => self.genphy_c45_read_status().map(|_| ()),
            None => self.genphy_read_status_c22().map(|_| ()),
        }
    }

    /// `phy_config_aneg`.
    fn config_aneg(&mut self) -> Result {
        match self.drv.and_then(|drv| drv.config_aneg) {
            Some(config_aneg) => config_aneg(self),
            None if self.is_c45 => self.genphy_c45_config_aneg(),
            None => self.genphy_config_aneg(),
        }
    }

    /// Tell the MAC driver (`phy_link_up`, `phy_link_down`).
    fn link_change(&self) {
        if let Some(adjust_link) = &self.adjust_link {
            adjust_link(&self.status());
        }
    }

    /// `phy_check_link_status`.
    fn check_link_status(&mut self) -> Result {
        self.read_status()?;
        if self.link && self.state != DeviceState::Running {
            self.state = DeviceState::Running;
            self.link_change();
        } else if !self.link && self.state != DeviceState::NoLink {
            self.state = DeviceState::NoLink;
            self.link_change();
        }
        Ok(())
    }

    /// `phy_suspend`.
    fn suspend(&mut self) -> Result {
        if self.suspended {
            return Ok(());
        }
        if let Some(suspend) = self.drv.and_then(|drv| drv.suspend) {
            suspend(self)?;
        }
        self.suspended = true;
        Ok(())
    }

    /// `__phy_resume`.
    fn resume(&mut self) -> Result {
        if let Some(resume) = self.drv.and_then(|drv| drv.resume) {
            resume(self)?;
        }
        self.suspended = false;
        Ok(())
    }

    /// One pass of `phy_state_machine`.
    fn state_machine(&mut self) {
        let old_state = self.state;
        let mut suspend = false;
        let result = match self.state {
            DeviceState::Down | DeviceState::Ready | DeviceState::CableTest => Ok(()),
            DeviceState::Up => self.start_aneg(),
            DeviceState::NoLink | DeviceState::Running => self.check_link_status(),
            DeviceState::Halted | DeviceState::Error => {
                if self.link {
                    if self.state == DeviceState::Halted {
                        if self.autoneg {
                            self.speed = SPEED_UNKNOWN;
                            self.duplex = DuplexMode::Unknown;
                        }
                        self.lp_advertising = 0;
                    }
                    self.link = false;
                    self.link_change();
                }
                suspend = true;
                Ok(())
            }
        };
        match result {
            Err(error) if error == ENODEV => return,
            Err(error) => {
                crate::dev_err!(self.dev, "Error while reading PHY status: {:?}\n", error);
                self.state = DeviceState::Error;
            }
            Ok(()) => {}
        }
        // `phy_process_state_change`.
        if self.state != old_state
            && let Some(link_change_notify) = self.drv.and_then(|drv| drv.link_change_notify)
        {
            link_change_notify(self);
        }
        if suspend {
            let _ = self.suspend();
        }
    }
}

impl AsRef<device::Device> for Device {
    fn as_ref(&self) -> &device::Device {
        &self.dev
    }
}

/// PHY driver flags (`PHY_IS_INTERNAL` and the others).
pub mod flags {
    pub const IS_INTERNAL: u32 = 0x0000_0001;
    pub const RST_AFTER_CLK_EN: u32 = 0x0000_0002;
    pub const POLL_CABLE_TEST: u32 = 0x0000_0004;
    pub const ALWAYS_CALL_SUSPEND: u32 = 0x0000_0008;
}

/// A driver's `read_mmd`.
type ReadMmd = fn(&mut Device, u8, u16) -> Result<u16>;
/// A driver's `write_mmd`.
type WriteMmd = fn(&mut Device, u8, u16, u16) -> Result;

/// A PHY driver's entry in the PHY layer (Linux's `struct phy_driver`).
pub struct DriverVTable {
    name: &'static CStr,
    flags: u32,
    phy_id: u32,
    phy_id_mask: u32,
    soft_reset: Option<fn(&mut Device) -> Result>,
    probe: Option<fn(&mut Device) -> Result>,
    get_features: Option<fn(&mut Device) -> Result>,
    match_phy_device: Option<fn(&Device) -> bool>,
    config_aneg: Option<fn(&mut Device) -> Result>,
    read_status: Option<fn(&mut Device) -> Result<u16>>,
    suspend: Option<fn(&mut Device) -> Result>,
    resume: Option<fn(&mut Device) -> Result>,
    read_mmd: Option<ReadMmd>,
    write_mmd: Option<WriteMmd>,
    link_change_notify: Option<fn(&mut Device)>,
}

/// The entry for driver `T`.
pub const fn create_phy_driver<T: Driver>() -> DriverVTable {
    DriverVTable {
        name: T::NAME,
        flags: T::FLAGS,
        phy_id: T::PHY_DEVICE_ID.id(),
        phy_id_mask: T::PHY_DEVICE_ID.mask_as_int(),
        soft_reset: if T::HAS_SOFT_RESET {
            Some(T::soft_reset)
        } else {
            None
        },
        probe: if T::HAS_PROBE { Some(T::probe) } else { None },
        get_features: if T::HAS_GET_FEATURES {
            Some(T::get_features)
        } else {
            None
        },
        match_phy_device: if T::HAS_MATCH_PHY_DEVICE {
            Some(T::match_phy_device)
        } else {
            None
        },
        config_aneg: if T::HAS_CONFIG_ANEG {
            Some(T::config_aneg)
        } else {
            None
        },
        read_status: if T::HAS_READ_STATUS {
            Some(T::read_status)
        } else {
            None
        },
        suspend: if T::HAS_SUSPEND {
            Some(T::suspend)
        } else {
            None
        },
        resume: if T::HAS_RESUME { Some(T::resume) } else { None },
        read_mmd: if T::HAS_READ_MMD {
            Some(T::read_mmd)
        } else {
            None
        },
        write_mmd: if T::HAS_WRITE_MMD {
            Some(T::write_mmd)
        } else {
            None
        },
        link_change_notify: if T::HAS_LINK_CHANGE_NOTIFY {
            Some(T::link_change_notify)
        } else {
            None
        },
    }
}

/// A PHY driver, as Linux's: what it leaves out, the generic code does.
#[macros::vtable]
pub trait Driver {
    /// `flags::*`.
    const FLAGS: u32 = 0;
    const NAME: &'static CStr;
    /// The PHYs it drives.
    const PHY_DEVICE_ID: DeviceId = DeviceId::new_with_custom_mask(0, 0);

    fn soft_reset(_dev: &mut Device) -> Result {
        crate::build_error!(crate::error::VTABLE_DEFAULT_ERROR)
    }

    fn probe(_dev: &mut Device) -> Result {
        crate::build_error!(crate::error::VTABLE_DEFAULT_ERROR)
    }

    fn get_features(_dev: &mut Device) -> Result {
        crate::build_error!(crate::error::VTABLE_DEFAULT_ERROR)
    }

    /// Whether it drives `dev`, instead of the identifier comparison.
    fn match_phy_device(_dev: &Device) -> bool {
        false
    }

    fn config_aneg(_dev: &mut Device) -> Result {
        crate::build_error!(crate::error::VTABLE_DEFAULT_ERROR)
    }

    fn read_status(_dev: &mut Device) -> Result<u16> {
        crate::build_error!(crate::error::VTABLE_DEFAULT_ERROR)
    }

    fn suspend(_dev: &mut Device) -> Result {
        crate::build_error!(crate::error::VTABLE_DEFAULT_ERROR)
    }

    fn resume(_dev: &mut Device) -> Result {
        crate::build_error!(crate::error::VTABLE_DEFAULT_ERROR)
    }

    fn read_mmd(_dev: &mut Device, _devnum: u8, _regnum: u16) -> Result<u16> {
        crate::build_error!(crate::error::VTABLE_DEFAULT_ERROR)
    }

    fn write_mmd(_dev: &mut Device, _devnum: u8, _regnum: u16, _val: u16) -> Result {
        crate::build_error!(crate::error::VTABLE_DEFAULT_ERROR)
    }

    fn link_change_notify(_dev: &mut Device) {}
}

/// A PHY found on a bus, behind its lock (Linux's `phydev->lock`).
pub(crate) struct Phy {
    name: String,
    inner: Mutex<Device>,
}

/// The PHYs found, and the drivers registered.
static PHYS: SpinLock<Vec<Arc<Phy>>> = SpinLock::new(Vec::new());
static DRIVERS: SpinLock<Vec<&'static DriverVTable>> = SpinLock::new(Vec::new());

/// `phy_id_compare`.
const fn id_matches(id: u32, phy_id: u32, mask: u32) -> bool {
    (id ^ phy_id) & mask == 0
}

/// `phy_bus_match`.
fn matches(dev: &Device, drv: &DriverVTable) -> bool {
    if let Some(match_phy_device) = drv.match_phy_device {
        return match_phy_device(dev);
    }
    if dev.is_c45 {
        return dev.c45_ids.device_ids[1..]
            .iter()
            .any(|&id| id != u32::MAX && id_matches(id, drv.phy_id, drv.phy_id_mask));
    }
    id_matches(dev.phy_id, drv.phy_id, drv.phy_id_mask)
}

/// `phy_probe`.
fn probe(dev: &mut Device, drv: &'static DriverVTable) -> Result {
    dev.drv = Some(drv);
    dev.is_internal = drv.flags & flags::IS_INTERNAL != 0;
    let result = (|| {
        if let Some(probe) = drv.probe {
            probe(dev)?;
        }
        match drv.get_features {
            Some(get_features) => get_features(dev),
            None if dev.is_c45 => dev.genphy_c45_pma_read_abilities(),
            None => dev.genphy_read_abilities(),
        }
    })();
    if let Err(error) = result {
        dev.drv = None;
        return Err(error);
    }
    use link_mode::*;
    if dev.supported & bit(AUTONEG) == 0 {
        dev.autoneg = false;
    }
    dev.is_gigabit_capable = dev.supported & (bit(T1000_HALF) | bit(T1000_FULL)) != 0;
    dev.advertising = dev.supported;
    // The MAC decides about pause frames; the PHY passes them.
    if dev.supported & (bit(PAUSE) | bit(ASYM_PAUSE)) == 0 {
        dev.supported |= bit(PAUSE) | bit(ASYM_PAUSE);
    }
    dev.state = DeviceState::Ready;
    Ok(())
}

/// Bind the first of `drivers` that matches and probes; whether one did.
fn bind(phy: &Phy, drivers: &[&'static DriverVTable]) -> bool {
    let mut dev = phy.inner.lock();
    if dev.drv.is_some() {
        return true;
    }
    for &drv in drivers {
        if !matches(&dev, drv) {
            continue;
        }
        match probe(&mut dev, drv) {
            Ok(()) => return true,
            Err(error) if error == ENODEV || error == ENXIO => {}
            Err(error) => {
                crate::pr_warn!(
                    "{}: probe of {} failed with error {}\n",
                    drv.name.to_str().unwrap_or("?"),
                    phy.name,
                    error.to_errno()
                );
            }
        }
    }
    false
}

/// `phy_remove`.
fn unbind(phy: &Phy) {
    let mut dev = phy.inner.lock();
    dev.state = DeviceState::Down;
    dev.drv = None;
    dev.supported = 0;
    dev.advertising = 0;
    dev.lp_advertising = 0;
    dev.link = false;
    dev.autoneg = true;
}

/// Add a PHY a bus found, and bind it.
pub(crate) fn add(dev: Device) -> Arc<Phy> {
    let phy = Arc::new(Phy {
        name: rust_alloc::format!("{}:{:02x}", dev.bus.id(), dev.addr),
        inner: Mutex::__new(dev),
    });
    PHYS.lock().push(phy.clone());
    let drivers = DRIVERS.lock().clone();
    bind(&phy, &drivers);
    phy
}

/// Remove a PHY whose bus goes.
pub(crate) fn remove(phy: &Arc<Phy>) {
    PHYS.lock().retain(|there| !Arc::ptr_eq(there, phy));
    unbind(phy);
}

/// The PHY driver entries a module registered (`phy_drivers_register`);
/// unregistered when dropped.
pub struct Registration {
    drivers: &'static [DriverVTable],
}

impl Registration {
    /// Register `drivers`, and bind them to the PHYs they match.
    pub fn register(
        _module: &'static crate::ThisModule,
        drivers: &'static [DriverVTable],
    ) -> Result<Self> {
        if drivers.is_empty() {
            return Err(EINVAL);
        }
        let entries: Vec<&'static DriverVTable> = drivers.iter().collect();
        {
            let mut registered = DRIVERS.lock();
            if registered
                .iter()
                .any(|there| entries.iter().any(|new| core::ptr::eq(*there, *new)))
            {
                return Err(EBUSY);
            }
            registered.extend(entries.iter().copied());
        }
        let phys = PHYS.lock().clone();
        for phy in phys {
            bind(&phy, &entries);
        }
        Ok(Registration { drivers })
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let ours = |drv: &DriverVTable| self.drivers.iter().any(|own| core::ptr::eq(own, drv));
        DRIVERS.lock().retain(|drv| !ours(drv));
        let phys = PHYS.lock().clone();
        for phy in phys {
            let bound = phy.inner.lock().drv.is_some_and(ours);
            if bound {
                unbind(&phy);
            }
        }
    }
}

/// The PHY's identifier and the bits of it that count (Linux's
/// `struct mdio_device_id`).
#[derive(Clone, Copy, Debug)]
pub struct DeviceId {
    phy_id: u32,
    phy_id_mask: u32,
}

impl DeviceId {
    const MASK_EXACT: u32 = !0;
    const MASK_MODEL: u32 = !0 << 4;
    const MASK_VENDOR: u32 = !0 << 10;

    /// Every bit of `id`.
    pub const fn new_with_exact_mask(id: u32) -> Self {
        DeviceId {
            phy_id: id,
            phy_id_mask: Self::MASK_EXACT,
        }
    }

    /// All but the revision (the low 4 bits).
    pub const fn new_with_model_mask(id: u32) -> Self {
        DeviceId {
            phy_id: id,
            phy_id_mask: Self::MASK_MODEL,
        }
    }

    /// The vendor's part (all but the low 10 bits).
    pub const fn new_with_vendor_mask(id: u32) -> Self {
        DeviceId {
            phy_id: id,
            phy_id_mask: Self::MASK_VENDOR,
        }
    }

    pub const fn new_with_custom_mask(id: u32, mask: u32) -> Self {
        DeviceId {
            phy_id: id,
            phy_id_mask: mask,
        }
    }

    /// Driver `T`'s identifier.
    pub const fn new_with_driver<T: Driver>() -> Self {
        T::PHY_DEVICE_ID
    }

    pub const fn id(&self) -> u32 {
        self.phy_id
    }

    pub const fn mask_as_int(&self) -> u32 {
        self.phy_id_mask
    }
}

/// The generic drivers (`genphy_driver`, `genphy_c45_driver`), which a
/// MAC driver gets for a PHY no driver claims.
struct GenericPhy;

#[macros::vtable]
impl Driver for GenericPhy {
    const NAME: &'static CStr = c"Generic PHY";

    fn soft_reset(dev: &mut Device) -> Result {
        dev.genphy_soft_reset()
    }

    fn suspend(dev: &mut Device) -> Result {
        dev.genphy_suspend()
    }

    fn resume(dev: &mut Device) -> Result {
        dev.genphy_resume()
    }
}

struct GenericC45Phy;

#[macros::vtable]
impl Driver for GenericC45Phy {
    const NAME: &'static CStr = c"Generic Clause 45 PHY";
}

static GENERIC: DriverVTable = create_phy_driver::<GenericPhy>();
static GENERIC_C45: DriverVTable = create_phy_driver::<GenericC45Phy>();

/// A MAC driver's hold on a PHY (`phy_connect`); dropped, the PHY is
/// detached (`phy_disconnect`).
pub struct Connection {
    phy: Arc<Phy>,
    /// The generic driver was bound for the connection.
    generic: bool,
}

/// Connect to the PHY called `name` (`<bus>:<address>`, as
/// `0000:00:1f.6-mii:01`): bind the generic driver if no driver claims
/// it, reset it (`phy_init_hw`) and power it up. `adjust_link` is told
/// when the link comes and goes, with the PHY's lock held: it must not
/// call back into the connection.
pub fn connect(name: &str, adjust_link: AdjustLink) -> Result<Connection> {
    let phy = PHYS
        .lock()
        .iter()
        .find(|phy| phy.name == name)
        .cloned()
        .ok_or(ENODEV)?;
    let mut dev = phy.inner.lock();
    if dev.adjust_link.is_some() {
        return Err(EBUSY);
    }
    let mut generic = false;
    if dev.drv.is_none() {
        let drv = if dev.is_c45 { &GENERIC_C45 } else { &GENERIC };
        probe(&mut dev, drv)?;
        generic = true;
    }
    let result = dev.init_hw().and_then(|()| dev.resume());
    if let Err(error) = result {
        if generic {
            drop(dev);
            unbind(&phy);
        }
        return Err(error);
    }
    dev.adjust_link = Some(adjust_link);
    drop(dev);
    Ok(Connection { phy, generic })
}

impl Connection {
    /// `phy_start`: start autonegotiation and watching the link.
    pub fn start(&self) -> Result {
        let mut dev = self.phy.inner.lock();
        if dev.state != DeviceState::Ready && dev.state != DeviceState::Halted {
            return Err(EBUSY);
        }
        dev.resume()?;
        dev.state = DeviceState::Up;
        dev.state_machine();
        Ok(())
    }

    /// `phy_stop`: the link goes down and the PHY is suspended.
    pub fn stop(&self) {
        let mut dev = self.phy.inner.lock();
        if dev.state >= DeviceState::Up {
            dev.state = DeviceState::Halted;
            dev.state_machine();
        }
    }

    /// Run the state machine once: read the link, tell the MAC driver
    /// of a change. Linux does this every second.
    pub fn poll(&self) {
        self.phy.inner.lock().state_machine();
    }

    /// Do `f` with the PHY, its lock held.
    pub fn with<R>(&self, f: impl FnOnce(&mut Device) -> R) -> R {
        f(&mut self.phy.inner.lock())
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.stop();
        self.phy.inner.lock().adjust_link = None;
        if self.generic {
            unbind(&self.phy);
        }
    }
}

/// Declare a module of PHY drivers, as Linux's `module_phy_driver!`.
#[macro_export]
macro_rules! module_phy_driver {
    (drivers: [$($driver:ident),+ $(,)?], device_table: [$($dev:expr),+ $(,)?], $($f:tt)*) => {
        struct Module {
            _reg: $crate::net::phy::Registration,
        }

        $crate::module! {
            type: Module,
            $($f)*
        }

        const _: () = {
            static DRIVERS: [$crate::net::phy::DriverVTable;
                <[&str]>::len(&[$(stringify!($driver)),+])] =
                [$($crate::net::phy::create_phy_driver::<$driver>()),+];

            impl $crate::Module for Module {
                fn init(module: &'static $crate::ThisModule) -> $crate::error::Result<Self> {
                    let reg = $crate::net::phy::Registration::register(module, &DRIVERS)?;
                    Ok(Module { _reg: reg })
                }
            }
        };

        /// The PHYs the module's drivers drive (Linux exports it for
        /// module loading; Kestrel builds its drivers in).
        #[allow(dead_code)]
        const DEVICE_TABLE: &[$crate::net::phy::DeviceId] = &[$($dev),+];
    };
}
