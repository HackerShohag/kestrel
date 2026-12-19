// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the PMIC arbiter against a simulated version 5 arbiter
//! with one PMIC behind it.

use core::sync::atomic::{AtomicU32, Ordering};
use std::boxed::Box;
use std::collections::BTreeMap;
use std::sync::Mutex;

use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::device::Core;
use kernel::io::fake;
use kernel::irq::{self, IrqReturn};
use kernel::of;
use kernel::platform::{self, Adapter, Bus};
use kernel::prelude::*;
use kernel::spmi;
use kernel::testing::FdtBuilder;

const CORE: usize = 0x0c44_0000;
const CHNLS: usize = 0x0c60_0000;
const OBSRVR: usize = 0x0e60_0000;
const INTR: usize = 0x0e70_0000;
const CNFG: usize = 0x0c40_a000;

/// The channels: their peripheral (PPID), owner EE, and whether that EE
/// gets the peripheral's interrupts.
const CHANNELS: [(u16, u32, bool); 3] = [
    // Slave 0's revision ID.
    (0x001, 0, true),
    // Its power-on peripheral.
    (0x008, 0, true),
    // A peripheral the modem owns.
    (0x050, 1, true),
];

/// The PMICs' registers, by slave and address.
type Pmic = Arc<Mutex<BTreeMap<(u8, u16), u8>>>;

/// The transactions the PMICs saw: write or not, slave, address, bytes.
type Log = Arc<Mutex<Vec<(bool, u8, u16, Vec<u8>)>>>;

/// Simulate the arbiter: the version, the channel tables, and a
/// transaction on each command write to a channel.
fn arbiter(pmic: &Pmic, log: &Log) -> Arc<fake::Region> {
    let core = fake::add(CORE, 0x1100);
    core.set(0x0, 4, 0x5000_0000);
    core.set(0x4, 4, CHANNELS.len() as u64);
    let cnfg = fake::add(CNFG, 0x1000);
    for (apid, (ppid, owner, irq_owner)) in CHANNELS.iter().enumerate() {
        let irq = if *irq_owner { 1 << 24 } else { 0 };
        core.set(0x900 + 4 * apid, 4, u64::from(*ppid) << 8 | irq);
        cnfg.set(0x700 + 4 * apid, 4, u64::from(*owner));
    }
    fake::add(INTR, 0x1000);

    let chnls = fake::add(CHNLS, 0x10000 * CHANNELS.len());
    let (memory, record) = (pmic.clone(), log.clone());
    chnls.set_model(Box::new(move |region, offset, _width, write| {
        let value = write?;
        if offset % 0x10000 != 0 {
            return None;
        }
        // A write: opcode 0 (EXT_WRITEL), the address's low byte, the
        // byte count minus one; the peripheral is the channel's.
        let base = offset;
        let ppid = CHANNELS[offset / 0x10000].0;
        assert_eq!(value >> 27, 0, "only long writes");
        let (sid, addr) = ((ppid >> 8) as u8, ppid << 8 | (value as u16 >> 4) & 0xff);
        let len = (value & 7) as usize + 1;
        let data = (region.get(base + 0x10, 4) | region.get(base + 0x14, 4) << 32).to_le_bytes();
        let mut memory = memory.lock().unwrap();
        for (at, byte) in data[..len].iter().enumerate() {
            memory.insert((sid, addr + at as u16), *byte);
        }
        record
            .lock()
            .unwrap()
            .push((true, sid, addr, data[..len].to_vec()));
        region.set(base + 0x8, 4, 1);
        Some(0)
    }));

    let obsrvr = fake::add(OBSRVR, 0x1000);
    let (memory, record) = (pmic.clone(), log.clone());
    obsrvr.set_model(Box::new(move |region, offset, _width, write| {
        let value = write?;
        if offset % 0x80 != 0 {
            return None;
        }
        let base = offset;
        let ppid = CHANNELS[offset / 0x80].0;
        assert_eq!(value >> 27, 1, "only long reads");
        let (sid, addr) = ((ppid >> 8) as u8, ppid << 8 | (value as u16 >> 4) & 0xff);
        let len = (value & 7) as usize + 1;
        let memory = memory.lock().unwrap();
        let mut data = [0u8; 8];
        for (at, byte) in data[..len].iter_mut().enumerate() {
            *byte = *memory.get(&(sid, addr + at as u16)).unwrap_or(&0);
        }
        record
            .lock()
            .unwrap()
            .push((false, sid, addr, data[..len].to_vec()));
        let data = u64::from_le_bytes(data);
        region.set(base + 0x18, 4, data & 0xffff_ffff);
        region.set(base + 0x1c, 4, data >> 32);
        region.set(base + 0x8, 4, 1);
        Some(0)
    }));
    chnls
}

static REVISION: AtomicU32 = AtomicU32::new(0);
static DENIED: AtomicU32 = AtomicU32::new(0);

/// The SPMI driver of the PMIC: its revision, a write it may not make,
/// then its functions.
struct TestPmic;

kernel::of_device_table!(PMIC_TABLE, (), [(of::DeviceId::new(c"test,pmic"), ())]);

impl spmi::Driver for TestPmic {
    type IdInfo = ();
    type Data<'bound> = ();
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&PMIC_TABLE);

    fn probe<'bound>(
        sdev: &'bound spmi::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<(), Error> + 'bound {
        let map = spmi::regmap_init_ext(sdev);
        let mut revid = [0; 4];
        map.bulk_read(0x100, &mut revid)?;
        REVISION.store(u32::from_le_bytes(revid), Ordering::Release);
        if map.write(0x5040, 1) == Err(EPERM) {
            DENIED.fetch_add(1, Ordering::AcqRel);
        }
        map.register(sdev.as_ref());
        sdev.populate_children()?;
        Ok(())
    }
}

static PMIC: spmi::Adapter<TestPmic> = spmi::Adapter::new("test-pmic");

static PRESSED: AtomicU32 = AtomicU32::new(0);

struct Press;

impl irq::Handler for Press {
    fn handle(&self) -> IrqReturn {
        PRESSED.fetch_add(1, Ordering::AcqRel);
        IrqReturn::Handled
    }
}

/// A PMIC function that takes its interrupt.
struct Key;

kernel::of_device_table!(KEY_TABLE, (), [(of::DeviceId::new(c"test,key"), ())]);

impl platform::Driver for Key {
    type IdInfo = ();
    type Data<'bound> = irq::Registration<'bound, Press>;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&KEY_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<irq::Registration<'bound, Press>, Error> + 'bound {
        pdev.request_irq_by_index(irq::Flags::TRIGGER_NONE, 0, c"key", Press)
    }
}

static KEY: Adapter<Key> = Adapter::new("test-key");

fn tree() -> kestrel_core::fdt::Fdt<'static> {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[1]);
    tree.cells("interrupt-parent", &[1]);
    tree.begin("interrupt-controller@17a00000");
    tree.strings("compatible", &["arm,gic-v3"]);
    tree.flag("interrupt-controller");
    tree.cells("#interrupt-cells", &[3]);
    tree.cells("phandle", &[1]);
    tree.end();
    tree.begin("spmi@c440000");
    tree.strings("compatible", &["qcom,spmi-pmic-arb"]);
    #[rustfmt::skip]
    tree.cells("reg", &[
        CORE as u32, 0x1100,
        CHNLS as u32, 0x10000 * CHANNELS.len() as u32,
        OBSRVR as u32, 0x1000,
        INTR as u32, 0x1000,
        CNFG as u32, 0x1000,
    ]);
    tree.strings("reg-names", &["core", "chnls", "obsrvr", "intr", "cnfg"]);
    tree.strings("interrupt-names", &["periph_irq"]);
    // GIC_SPI 481 IRQ_TYPE_LEVEL_HIGH
    tree.cells("interrupts", &[0, 481, 4]);
    tree.cells("qcom,ee", &[0]);
    tree.cells("qcom,channel", &[0]);
    tree.cells("#address-cells", &[2]);
    tree.cells("#size-cells", &[0]);
    tree.flag("interrupt-controller");
    tree.cells("#interrupt-cells", &[4]);
    tree.begin("pmic@0");
    tree.strings("compatible", &["test,pmic"]);
    tree.cells("reg", &[0, 0]);
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[0]);
    tree.begin("pon@800");
    tree.strings("compatible", &["test,key"]);
    tree.cells("reg", &[0x800]);
    // Interrupt 0 of peripheral 0x08, both edges.
    tree.cells("interrupts", &[0, 0x08, 0, 3]);
    tree.end();
    tree.begin("modem@5000");
    tree.strings("compatible", &["test,key"]);
    tree.cells("reg", &[0x5000]);
    tree.cells("interrupts", &[0, 0x50, 0, 1]);
    tree.end();
    tree.end();
    tree.end();
    tree.end();
    tree.finish()
}

#[test]
fn the_arbiter_reaches_its_pmics_registers_and_interrupts() {
    let pmic: Pmic = Arc::new(Mutex::new(BTreeMap::new()));
    let log: Log = Arc::new(Mutex::new(Vec::new()));
    pmic.lock()
        .unwrap()
        .extend([((0, 0x102), 0x20), ((0, 0x103), 0x02)]);
    let chnls = arbiter(&pmic, &log);
    let intr = fake::add(INTR, 0x1000);

    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    spmi::BUS.register(&PMIC);
    bus.register(&KEY);
    bus.populate(tree());
    crate::spmi_pmic_arb::THIS_MODULE.init_on(bus);
    let bound = |name: &str| {
        bus.devices()
            .iter()
            .find(|(device, _, _)| device.to_str() == Ok(name))
            .and_then(|(_, _, driver)| *driver)
    };
    assert_eq!(bound("c440000.spmi"), Some("spmi_pmic_arb"));

    // The PMIC read its revision through its observer channel, and was
    // refused the modem's peripheral before any transaction.
    assert_eq!(REVISION.load(Ordering::Acquire), 0x0220_0000);
    assert_eq!(DENIED.load(Ordering::Acquire), 1);
    assert!(
        log.lock()
            .unwrap()
            .iter()
            .all(|(_, _, addr, _)| addr >> 8 != 0x50)
    );

    // The key took its interrupt: disabled and cleared first, then both
    // edges set (type, polarity high and low), then enabled at the
    // arbiter and in the peripheral.
    assert_eq!(bound("pon"), Some("test-key"));
    let writes: Vec<_> = log
        .lock()
        .unwrap()
        .iter()
        .filter(|(write, _, addr, _)| *write && addr >> 8 == 0x08)
        .map(|(_, _, addr, data)| (*addr, data.clone()))
        .collect();
    assert_eq!(
        writes,
        [
            (0x816, vec![1]),
            (0x814, vec![1]),
            (0x811, vec![1, 1, 1]),
            (0x814, vec![1, 1]),
        ]
    );
    assert_eq!(chnls.get(0x10000 + 0x100, 4), 1, "enabled at the arbiter");
    // The modem's interrupt is not this EE's to take.
    assert_eq!(bound("modem"), None);

    // The peripheral fires: the arbiter says channel 1 is pending, and its
    // status says interrupt 0. The key's handler runs; the interrupt is
    // cleared at the arbiter and in the peripheral (edge: no masking).
    log.lock().unwrap().clear();
    chnls.set(0x10000 + 0x104, 4, 1);
    intr.set(0, 4, 1 << 1);
    assert!(irq::fake::raise(481 + 32));
    assert_eq!(PRESSED.load(Ordering::Acquire), 1);
    assert_eq!(chnls.get(0x10000 + 0x108, 4), 1);
    assert_eq!(
        *log.lock().unwrap(),
        [(true, 0, 0x814, vec![1])],
        "latched status cleared"
    );

    // An interrupt nobody mapped is cleared at the arbiter and not
    // handled.
    chnls.set(0x10000 + 0x104, 4, 1 << 3);
    assert!(irq::fake::raise(481 + 32));
    assert_eq!(PRESSED.load(Ordering::Acquire), 1);
    assert_eq!(chnls.get(0x10000 + 0x108, 4), 1 << 3);

    // Unbinding the arbiter removes the PMIC and its functions, whose
    // interrupt is disabled on the way.
    log.lock().unwrap().clear();
    assert!(bus.unbind(c"c440000.spmi"));
    assert!(spmi::BUS.devices().is_empty());
    assert_eq!(bound("pon"), None);
    assert_eq!(*log.lock().unwrap(), [(true, 0, 0x816, vec![1])]);
    assert!(!chnls.is_claimed());
}
