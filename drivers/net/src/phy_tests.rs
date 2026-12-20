// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of Linux's Rust PHY drivers, unchanged, on simulated PHYs
//! (`kernel::net::phy::fake`).

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Once};

use kernel::net::phy::fake::{self, Access, C22Phy, C45Phy, Model};
use kernel::net::phy::{self, DeviceState, DuplexMode, Status, mdio};
use kernel::uapi::*;

static SERIAL: Mutex<()> = Mutex::new(());

fn start() -> MutexGuard<'static, ()> {
    static START: Once = Once::new();
    START.call_once(|| {
        crate::phy::ax88796b_rust::THIS_MODULE.start().unwrap();
        crate::phy::qt2025::THIS_MODULE.start().unwrap();
    });
    SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn watcher() -> (phy::AdjustLink, Arc<Mutex<Vec<Status>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let kept = seen.clone();
    let adjust: phy::AdjustLink = Arc::new(move |status: &Status| {
        kept.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(*status)
    });
    (adjust, seen)
}

fn driver_of(name: &str) -> Option<&'static kernel::str::CStr> {
    phy::connect(name, watcher().0)
        .unwrap()
        .with(|dev| dev.driver_name())
}

const PARTNER: u16 = (LPA_LPACK | LPA_100FULL | LPA_100HALF | LPA_10FULL | LPA_10HALF) as u16;

/// Whether, among the writes to `BMCR` of `addr` in the log, a zero is
/// followed by one that sets `BMCR_RESET`: Asix's soft reset.
fn asix_reset_in(log: &[Access], addr: u8) -> bool {
    let bmcr = MII_BMCR as u8;
    let writes: Vec<u16> = log
        .iter()
        .filter_map(|access| match access {
            Access::Write {
                addr: a,
                regnum,
                val,
            } if *a == addr && *regnum == bmcr => Some(*val),
            _ => None,
        })
        .collect();
    writes
        .windows(2)
        .any(|pair| pair[0] == 0 && u32::from(pair[1]) & BMCR_RESET != 0)
}

#[test]
fn the_asix_phys_bind_by_their_identifiers() {
    let _serial = start();
    let bus = fake::Bus::new(false);
    bus.attach(1, C22Phy::new(0x003b_1861));
    bus.attach(2, C22Phy::new(0x003b_1881));
    // AX88796B's mask leaves the revision out; AX88772A's does not.
    bus.attach(3, C22Phy::new(0x003b_1843));
    bus.attach(4, C22Phy::new(0x003b_1862));
    let _registration = mdio::register("asix-0", bus).unwrap();
    assert_eq!(driver_of("asix-0:01"), Some(c"Asix Electronics AX88772A"));
    assert_eq!(driver_of("asix-0:02"), Some(c"Asix Electronics AX88772C"));
    assert_eq!(driver_of("asix-0:03"), Some(c"Asix Electronics AX88796B"));
    assert_eq!(driver_of("asix-0:04"), Some(c"Generic PHY"));
}

#[test]
fn ax88772a_takes_speed_and_duplex_from_bmcr_when_the_partner_says_nothing() {
    let _serial = start();
    let bus = fake::Bus::new(false);
    let a = C22Phy::new(0x003b_1861);
    let c = C22Phy::new(0x003b_1881);
    bus.attach(1, a.clone());
    bus.attach(2, c.clone());
    let _registration = mdio::register("asix-1", bus.clone()).unwrap();
    let (adjust_a, seen_a) = watcher();
    let (adjust_c, seen_c) = watcher();
    let ax88772a = phy::connect("asix-1:01", adjust_a).unwrap();
    let ax88772c = phy::connect("asix-1:02", adjust_c).unwrap();
    // Both reset the Asix way: BMCR cleared, then BMCR_RESET.
    let log = bus.take_log();
    assert!(asix_reset_in(&log, 1) && asix_reset_in(&log, 2));

    // A partner whose LPA reads zero (the old switches the driver
    // describes).
    a.plug(0);
    c.plug(0);
    ax88772a.start().unwrap();
    ax88772c.start().unwrap();
    assert_eq!(
        seen_a.lock().unwrap().last(),
        Some(&Status {
            link: true,
            speed: SPEED_100 as i32,
            duplex: DuplexMode::Full,
            pause: false,
            asym_pause: false,
        })
    );
    // The generic status read cannot resolve anything.
    let c_status = *seen_c.lock().unwrap().last().unwrap();
    assert!(c_status.link);
    assert_eq!(
        (c_status.speed, c_status.duplex),
        (SPEED_UNKNOWN, DuplexMode::Unknown)
    );

    // A partner that answers: AX88772A still reads BMCR, then resolves.
    a.unplug();
    ax88772a.poll();
    a.plug(PARTNER);
    ax88772a.poll();
    assert_eq!(
        seen_a.lock().unwrap().last().map(|s| (s.link, s.speed)),
        Some((true, SPEED_100 as i32))
    );
}

#[test]
fn ax88772a_resets_when_the_link_goes() {
    let _serial = start();
    let bus = fake::Bus::new(false);
    let a = C22Phy::new(0x003b_1861);
    bus.attach(5, a.clone());
    let _registration = mdio::register("asix-2", bus.clone()).unwrap();
    let (adjust, seen) = watcher();
    let connection = phy::connect("asix-2:05", adjust).unwrap();
    a.plug(PARTNER);
    connection.start().unwrap();
    bus.take_log();
    a.unplug();
    connection.poll();
    assert_eq!(seen.lock().unwrap().last().map(|s| s.link), Some(false));
    connection.with(|dev| assert_eq!(dev.state(), DeviceState::NoLink));
    // `link_change_notify`: `init_hw` (the Asix soft reset) and a new
    // autonegotiation.
    let log = bus.take_log();
    assert!(asix_reset_in(&log, 5));
    let bmcr = MII_BMCR as u8;
    let restarted = log.iter().any(|access| {
        matches!(access, Access::Write { addr: 5, regnum, val }
            if *regnum == bmcr && u32::from(*val) & BMCR_ANRESTART != 0)
    });
    assert!(restarted);
    // The partner comes back.
    a.plug(PARTNER);
    connection.poll();
    assert_eq!(seen.lock().unwrap().last().map(|s| s.link), Some(true));
    // Stopped, it powers down (genphy_suspend); AX88796B, which has no
    // suspend, would not.
    connection.stop();
    assert!(u32::from(a.get(MII_BMCR)) & BMCR_PDOWN != 0);
    connection.start().unwrap();
    assert!(u32::from(a.get(MII_BMCR)) & BMCR_PDOWN == 0);

    let b = C22Phy::new(0x003b_1841);
    let bus = fake::Bus::new(false);
    bus.attach(1, b.clone());
    let _registration = mdio::register("asix-3", bus).unwrap();
    let connection = phy::connect("asix-3:01", watcher().0).unwrap();
    connection.start().unwrap();
    connection.stop();
    assert!(u32::from(b.get(MII_BMCR)) & BMCR_PDOWN == 0);
}

const QT2025_ID: u32 = 0x0043_a400;
const FIRMWARE: &str = "qt2025-2.0.3.3.fw";
const PMAPMD: u32 = MDIO_MMD_PMAPMD;
const PCS: u32 = MDIO_MMD_PCS;
const PHYXS: u32 = MDIO_MMD_PHYXS;

/// A QT2025: Clause 45 registers, and its 8051 micro-controller, which
/// starts running from SRAM when told to (`PCS 0xe854 = 0x0040`) and
/// reports a heartbeat in `PCS 0xd7fd` (0x10 while it starts).
struct Qt2025 {
    regs: Arc<C45Phy>,
    started_reads: AtomicU32,
}

impl Qt2025 {
    fn new(revision: u16) -> Arc<Qt2025> {
        let regs = C45Phy::new(QT2025_ID, 1 << PMAPMD | 1 << PCS | 1 << PHYXS);
        regs.set(PMAPMD, 0xd001, revision << 8);
        // A 10GBASE-SR/LR PMA, link up, at 10 Gb/s.
        regs.set(
            PMAPMD,
            MDIO_STAT2,
            (MDIO_PMA_STAT2_10GBSR | MDIO_PMA_STAT2_10GBLR) as u16,
        );
        regs.set(PMAPMD, MDIO_STAT1, MDIO_STAT1_LSTATUS as u16);
        Arc::new(Qt2025 {
            regs,
            started_reads: AtomicU32::new(0),
        })
    }
}

impl Model for Qt2025 {
    fn read_c45(&self, devad: u8, regnum: u16) -> u16 {
        if u32::from(devad) == PCS && regnum == 0xd7fd {
            if self.regs.get(PCS, 0xe854) != 0x0040 {
                return 0;
            }
            return if self.started_reads.fetch_add(1, Ordering::Relaxed) < 2 {
                0x10
            } else {
                0x70
            };
        }
        self.regs.read_c45(devad, regnum)
    }

    fn write_c45(&self, devad: u8, regnum: u16, val: u16) {
        self.regs.write_c45(devad, regnum, val);
    }
}

fn qt2025_bus(id: &str, phy: Arc<Qt2025>) -> (Arc<fake::Bus>, mdio::Registration) {
    let bus = fake::Bus::new(true);
    bus.attach(0, phy);
    let registration = mdio::register(id, bus.clone()).unwrap();
    (bus, registration)
}

fn firmware(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 7 + i / 256) as u8).collect()
}

#[test]
fn qt2025_loads_its_firmware_and_reports_10g() {
    let _serial = start();
    let image = firmware(kernel::sizes::SZ_16K + kernel::sizes::SZ_8K);
    kernel::firmware::add_builtin(FIRMWARE, image.clone());
    let phy = Qt2025::new(0xb3);
    let (bus, _registration) = qt2025_bus("qt-0", phy.clone());
    kernel::firmware::remove_builtin(FIRMWARE);
    assert_eq!(driver_of("qt-0:00"), Some(c"QT2025 10Gpbs SFP+"));
    // The first 16 KiB at PCS 0x8000, the rest at PHY XS 0x8000.
    for i in [0, 1, 0x3fff] {
        assert_eq!(phy.regs.get(PCS, 0x8000 + i as u32), u16::from(image[i]));
    }
    for i in [0, 0x1fff] {
        let at = kernel::sizes::SZ_16K + i;
        assert_eq!(phy.regs.get(PHYXS, 0x8000 + i as u32), u16::from(image[at]));
    }
    // Released from reset, then started from SRAM, which it reported.
    assert_eq!(phy.regs.get(PMAPMD, 0xc300), 0x0002);
    assert_eq!(phy.regs.get(PCS, 0xe854), 0x0040);
    assert!(phy.started_reads.load(Ordering::Relaxed) >= 3);
    let writes = bus
        .take_log()
        .iter()
        .filter(|access| matches!(access, Access::WriteC45 { .. }))
        .count();
    assert!(writes >= image.len());

    // No autonegotiation: forced to the fastest it has; the status is
    // the PMA's (genphy_c45_read_status).
    let (adjust, seen) = watcher();
    let connection = phy::connect("qt-0:00", adjust).unwrap();
    connection.with(|dev| {
        assert!(!dev.is_autoneg_enabled());
        assert!(dev.supported() & 1 << phy::link_mode::SR10000_FULL != 0);
    });
    connection.start().unwrap();
    assert_eq!(
        u32::from(phy.regs.get(PMAPMD, MDIO_CTRL1)) & MDIO_CTRL1_SPEEDSEL,
        MDIO_CTRL1_SPEED10G
    );
    assert_eq!(
        seen.lock().unwrap().last(),
        Some(&Status {
            link: true,
            speed: SPEED_10000 as i32,
            duplex: DuplexMode::Full,
            pause: false,
            asym_pause: false,
        })
    );
    // The fibre goes dark.
    phy.regs.set(PMAPMD, MDIO_STAT1, 0);
    connection.poll();
    assert_eq!(seen.lock().unwrap().last().map(|s| s.link), Some(false));
}

#[test]
fn qt2025_refuses_what_it_cannot_drive() {
    let _serial = start();
    kernel::firmware::add_builtin(FIRMWARE, firmware(100));
    // Another hardware revision: not this driver's, before anything is
    // written.
    let phy = Qt2025::new(0xb2);
    let (bus, _registration) = qt2025_bus("qt-1", phy.clone());
    assert_eq!(driver_of("qt-1:00"), Some(c"Generic Clause 45 PHY"));
    assert!(
        !bus.take_log()
            .iter()
            .any(|access| matches!(access, Access::WriteC45 { .. }))
    );
    // Firmware too large for the program memory.
    kernel::firmware::add_builtin(
        FIRMWARE,
        firmware(kernel::sizes::SZ_16K + kernel::sizes::SZ_8K + 1),
    );
    let (_bus, _registration) = qt2025_bus("qt-2", Qt2025::new(0xb3));
    assert_eq!(driver_of("qt-2:00"), Some(c"Generic Clause 45 PHY"));
    // No firmware at all.
    kernel::firmware::remove_builtin(FIRMWARE);
    let phy = Qt2025::new(0xb3);
    let (_bus, _registration) = qt2025_bus("qt-3", phy.clone());
    assert_eq!(driver_of("qt-3:00"), Some(c"Generic Clause 45 PHY"));
    // A micro-controller that never starts: the probe times out.
    struct Dead(Arc<Qt2025>);
    impl Model for Dead {
        fn read_c45(&self, devad: u8, regnum: u16) -> u16 {
            if u32::from(devad) == PCS && regnum == 0xd7fd {
                return 0x10;
            }
            self.0.read_c45(devad, regnum)
        }
        fn write_c45(&self, devad: u8, regnum: u16, val: u16) {
            self.0.write_c45(devad, regnum, val);
        }
    }
    kernel::firmware::add_builtin(FIRMWARE, firmware(64));
    let bus = fake::Bus::new(true);
    bus.attach(0, Arc::new(Dead(Qt2025::new(0xb3))));
    let _registration = mdio::register("qt-4", bus).unwrap();
    assert_eq!(driver_of("qt-4:00"), Some(c"Generic Clause 45 PHY"));
    kernel::firmware::remove_builtin(FIRMWARE);
}
