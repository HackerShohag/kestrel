// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the PHY layer on simulated MDIO buses.

use std::sync::{Arc, Mutex as StdMutex, MutexGuard};

use super::fake::{self, Access, C22Phy, C45Phy};
use super::{DeviceState, DuplexMode, Status, connect, link_mode, mdio};
use crate::error::{EBUSY, ENODEV};
use crate::uapi::*;

/// The PHYs and drivers are global: one test at a time.
static SERIAL: StdMutex<()> = StdMutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The link changes a connection was told of.
fn watcher() -> (super::AdjustLink, Arc<StdMutex<Vec<Status>>>) {
    let seen = Arc::new(StdMutex::new(Vec::new()));
    let kept = seen.clone();
    let adjust: super::AdjustLink = Arc::new(move |status: &Status| {
        kept.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(*status)
    });
    (adjust, seen)
}

const LPA_100FULL_PARTNER: u16 =
    (LPA_LPACK | LPA_100FULL | LPA_100HALF | LPA_10FULL | LPA_10HALF | LPA_PAUSE_CAP) as u16;

#[test]
fn a_bus_is_scanned_for_phys() {
    let _serial = serial();
    let bus = fake::Bus::new(false);
    bus.attach(1, C22Phy::new(0x0022_1622));
    bus.attach(7, C22Phy::new(0x0141_0dd1));
    let registration = mdio::register("scan-0", bus.clone()).unwrap();
    assert_eq!(registration.phys(), ["scan-0:01", "scan-0:07"]);
    // Every address was asked for its identifier, and nothing written.
    let log = bus.take_log();
    assert!(log.contains(&Access::Read {
        addr: 31,
        regnum: MII_PHYSID1 as u8
    }));
    assert!(
        !log.iter()
            .any(|access| matches!(access, Access::Write { .. }))
    );
    drop(registration);
    assert_eq!(connect("scan-0:01", watcher().0).err(), Some(ENODEV));

    // A Clause 45 bus finds a PHY that has no Clause 22 registers.
    let bus = fake::Bus::new(true);
    bus.attach(
        0,
        C45Phy::new(0x0043_a400, 1 << MDIO_MMD_PMAPMD | 1 << MDIO_MMD_PCS),
    );
    bus.attach(3, C22Phy::new(0x0022_1622));
    let registration = mdio::register("scan-1", bus).unwrap();
    assert_eq!(registration.phys(), ["scan-1:03", "scan-1:00"]);
}

#[test]
fn the_generic_phy_negotiates_and_follows_the_link() {
    let _serial = serial();
    let bus = fake::Bus::new(false);
    let phy = C22Phy::new(0x0022_1622);
    bus.attach(1, phy.clone());
    let _registration = mdio::register("gen-0", bus.clone()).unwrap();
    let (adjust, seen) = watcher();
    let connection = connect("gen-0:01", adjust.clone()).unwrap();
    assert_eq!(connect("gen-0:01", adjust).err(), Some(EBUSY));
    connection.with(|dev| {
        assert_eq!(dev.driver_name(), Some(c"Generic PHY"));
        assert_eq!(dev.state(), DeviceState::Ready);
        let modes = dev.supported();
        for mode in [
            link_mode::T100_FULL,
            link_mode::T10_HALF,
            link_mode::AUTONEG,
        ] {
            assert!(modes & 1 << mode != 0, "mode {mode}");
        }
        assert!(modes & 1 << link_mode::T1000_FULL == 0);
    });
    // `phy_init_hw` reset it, through `BMCR_RESET`.
    let log = bus.take_log();
    assert!(log.iter().any(|access| matches!(access,
        Access::Write { regnum: 0, val, .. } if u32::from(*val) & BMCR_RESET != 0)));

    // Started without a partner: no link.
    connection.start().unwrap();
    connection.with(|dev| assert_eq!(dev.state(), DeviceState::NoLink));
    assert_eq!(
        u32::from(phy.get(MII_ADVERTISE)) & ADVERTISE_ALL,
        ADVERTISE_ALL,
        "it advertises what it supports"
    );
    // A partner: negotiated, 100 Mb/s full duplex with pause.
    phy.plug(LPA_100FULL_PARTNER);
    connection.poll();
    let up = Status {
        link: true,
        speed: SPEED_100 as i32,
        duplex: DuplexMode::Full,
        pause: true,
        asym_pause: false,
    };
    assert_eq!(seen.lock().unwrap().last(), Some(&up));
    connection.with(|dev| assert_eq!(dev.state(), DeviceState::Running));
    // Polled again with nothing changed, nothing is said.
    let told = seen.lock().unwrap().len();
    connection.poll();
    assert_eq!(seen.lock().unwrap().len(), told);

    // Unplugged: the latched-low bit is seen at the next poll.
    phy.unplug();
    connection.poll();
    assert_eq!(
        seen.lock().unwrap().last().map(|status| status.link),
        Some(false)
    );
    connection.with(|dev| assert_eq!(dev.state(), DeviceState::NoLink));

    // Stopped: halted and powered down.
    connection.stop();
    connection.with(|dev| {
        assert_eq!(dev.state(), DeviceState::Halted);
        assert!(dev.is_suspended());
    });
    assert!(u32::from(phy.get(MII_BMCR)) & BMCR_PDOWN != 0);
    // Started again, it powers up and the partner is found.
    phy.plug(LPA_100FULL_PARTNER);
    connection.start().unwrap();
    connection.poll();
    assert!(u32::from(phy.get(MII_BMCR)) & BMCR_PDOWN == 0);
    assert_eq!(seen.lock().unwrap().last(), Some(&up));
    drop(connection);
    // Disconnected, the generic driver lets go.
    let connection = connect("gen-0:01", watcher().0).unwrap();
    connection.with(|dev| assert_eq!(dev.driver_name(), Some(c"Generic PHY")));
}

#[test]
fn a_forced_mode_is_written_and_read_back() {
    let _serial = serial();
    let bus = fake::Bus::new(false);
    let phy = C22Phy::new(0x0022_1622);
    bus.attach(2, phy.clone());
    let _registration = mdio::register("forced-0", bus).unwrap();
    let (adjust, seen) = watcher();
    let connection = connect("forced-0:02", adjust).unwrap();
    connection.with(|dev| dev.set_autoneg(false, SPEED_10, DuplexMode::Half));
    phy.plug(LPA_100FULL_PARTNER);
    connection.start().unwrap();
    let bmcr = u32::from(phy.get(MII_BMCR));
    assert_eq!(bmcr & (BMCR_ANENABLE | BMCR_SPEED100 | BMCR_FULLDPLX), 0);
    assert_eq!(
        seen.lock().unwrap().last(),
        Some(&Status {
            link: true,
            speed: SPEED_10 as i32,
            duplex: DuplexMode::Half,
            pause: false,
            asym_pause: false,
        })
    );
    // A forced speed it does not have becomes one it has.
    connection.stop();
    connection.with(|dev| dev.set_autoneg(false, SPEED_1000, DuplexMode::Full));
    connection.start().unwrap();
    assert_eq!(
        seen.lock().unwrap().last().map(|status| status.speed),
        Some(SPEED_100 as i32)
    );
}

#[test]
fn clause_45_registers_of_a_clause_22_phy_are_reached_indirectly() {
    let _serial = serial();
    let bus = fake::Bus::new(false);
    let phy = C22Phy::new(0x0022_1622);
    bus.attach(4, phy.clone());
    let _registration = mdio::register("mmd-0", bus.clone()).unwrap();
    let connection = connect("mmd-0:04", watcher().0).unwrap();
    bus.take_log();
    let register = super::reg::C45::new(super::reg::Mmd::VEND1, 0x1234);
    connection.with(|dev| dev.write(register, 0xbeef)).unwrap();
    assert_eq!(phy.mmd(MDIO_MMD_VEND1 as u8, 0x1234), 0xbeef);
    let register = super::reg::C45::new(super::reg::Mmd::VEND1, 0x1234);
    assert_eq!(connection.with(|dev| dev.read(register)), Ok(0xbeef));
    let ctrl = MII_MMD_CTRL as u8;
    let data = MII_MMD_DATA as u8;
    let vend1 = MDIO_MMD_VEND1 as u16;
    assert_eq!(
        bus.take_log()[..4],
        [
            Access::Write {
                addr: 4,
                regnum: ctrl,
                val: vend1
            },
            Access::Write {
                addr: 4,
                regnum: data,
                val: 0x1234
            },
            Access::Write {
                addr: 4,
                regnum: ctrl,
                val: vend1 | MII_MMD_CTRL_NOINCR as u16
            },
            Access::Write {
                addr: 4,
                regnum: data,
                val: 0xbeef
            },
        ]
    );
}

/// Drivers of the tests below, as a module.
mod drivers {
    use crate::net::phy::{self, DeviceId, Driver};
    use crate::prelude::*;

    crate::module_phy_driver! {
        drivers: [Picky, Exact],
        device_table: [DeviceId::new_with_driver::<Picky>(), DeviceId::new_with_driver::<Exact>()],
        name: "phy_test",
        authors: ["Kestrel"],
        description: "PHY layer test drivers",
        license: "GPL",
    }

    /// Drives any 0x1234_56x0 PHY whose register 16 is not zero.
    pub struct Picky;

    #[vtable]
    impl Driver for Picky {
        const NAME: &'static CStr = c"Picky";
        const PHY_DEVICE_ID: DeviceId = DeviceId::new_with_model_mask(0x1234_5670);

        fn probe(dev: &mut phy::Device) -> Result {
            if dev.read(phy::reg::C22::vendor_specific::<16>())? == 0 {
                return Err(ENODEV);
            }
            Ok(())
        }
    }

    /// Drives 0x1234_5671 only; reads status itself.
    pub struct Exact;

    #[vtable]
    impl Driver for Exact {
        const FLAGS: u32 = phy::flags::IS_INTERNAL;
        const NAME: &'static CStr = c"Exact";
        const PHY_DEVICE_ID: DeviceId = DeviceId::new_with_exact_mask(0x1234_5671);

        fn read_status(dev: &mut phy::Device) -> Result<u16> {
            dev.genphy_read_status::<phy::reg::C22>()?;
            dev.set_speed(crate::uapi::SPEED_10);
            Ok(0)
        }
    }
}

#[test]
fn drivers_bind_by_identifier_and_probe() {
    let _serial = serial();
    let bus = fake::Bus::new(false);
    let picky = C22Phy::new(0x1234_5673);
    picky.set(16, 1);
    let refused = C22Phy::new(0x1234_5672);
    let exact = C22Phy::new(0x1234_5671);
    bus.attach(1, picky);
    bus.attach(2, refused);
    bus.attach(3, exact.clone());
    // Found before the drivers come: bound when they do.
    let _registration = mdio::register("drv-0", bus).unwrap();
    drivers::THIS_MODULE.start().unwrap();
    assert_eq!(drivers::THIS_MODULE.start().err(), Some(EBUSY));
    let name = |phy: &str| {
        connect(phy, watcher().0)
            .unwrap()
            .with(|dev| dev.driver_name())
    };
    assert_eq!(name("drv-0:01"), Some(c"Picky"));
    // Picky's probe refused it, and Exact's identifier does not match it.
    assert_eq!(name("drv-0:02"), Some(c"Generic PHY"));
    // The first match in order is Picky (its mask leaves the revision
    // out), and it refuses: Exact is next.
    assert_eq!(name("drv-0:03"), Some(c"Exact"));
    let (adjust, seen) = watcher();
    let connection = connect("drv-0:03", adjust).unwrap();
    exact.plug(LPA_100FULL_PARTNER);
    connection.start().unwrap();
    assert_eq!(
        seen.lock().unwrap().last().map(|status| status.speed),
        Some(SPEED_10 as i32)
    );
    drop(connection);
    // Ended, its PHYs are unbound.
    drivers::THIS_MODULE.exit();
    assert_eq!(name("drv-0:03"), Some(c"Generic PHY"));
    // A bus found after the drivers registered is bound at once.
    drivers::THIS_MODULE.start().unwrap();
    let bus = fake::Bus::new(false);
    bus.attach(9, C22Phy::new(0x1234_5671));
    let _late = mdio::register("drv-1", bus).unwrap();
    assert_eq!(name("drv-1:09"), Some(c"Exact"));
    drivers::THIS_MODULE.exit();
}

#[test]
fn a_momentary_loss_of_link_is_seen_and_both_ends_decide_the_mode() {
    let _serial = serial();
    let bus = fake::Bus::new(false);
    let phy = C22Phy::new(0x0022_1622);
    bus.attach(6, phy.clone());
    let _registration = mdio::register("latch-0", bus).unwrap();
    let (adjust, seen) = watcher();
    let connection = connect("latch-0:06", adjust).unwrap();
    // A partner that offers only 10 Mb/s half duplex.
    phy.plug((LPA_LPACK | LPA_10HALF) as u16);
    connection.start().unwrap();
    let status = *seen.lock().unwrap().last().unwrap();
    assert_eq!(
        (status.link, status.speed, status.duplex),
        (true, SPEED_10 as i32, DuplexMode::Half)
    );
    // The link drops and comes back between two polls: BMSR latched the
    // loss, and the next poll reports it, then the link again.
    phy.unplug();
    phy.plug(LPA_100FULL_PARTNER);
    connection.poll();
    assert_eq!(
        seen.lock().unwrap().last().map(|status| status.link),
        Some(false)
    );
    connection.poll();
    let status = *seen.lock().unwrap().last().unwrap();
    assert_eq!((status.link, status.speed), (true, SPEED_100 as i32));
}
