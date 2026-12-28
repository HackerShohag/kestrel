// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the fuel gauge and charger drivers, on simulated chips.
//! They record what is written: nothing to the gauge, and to the charger
//! only what charging needs.

use std::boxed::Box;
use std::collections::BTreeMap;
use std::sync::Mutex;

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::device::Core;
use kernel::i2c::{
    AdapterRegistration, Algorithm, I2C_FUNC_I2C, I2C_FUNC_SMBUS_EMUL, I2C_M_RD, I2cMsg,
};
use kernel::of;
use kernel::platform::{self, Adapter, Bus};
use kernel::prelude::*;
use kernel::reboot::{SYS_RESTART, call_reboot_notifiers};
use kernel::spmi::{self, ControllerOps};
use kernel::sysfs;
use kernel::testing::FdtBuilder;
use kernel::time::{Delta, delay};
use kernel::workqueue::run_due_work;

/// Held by each test: the buses and the supplies are global.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A gauge: 16-bit registers by address, and the flag register's reads.
#[derive(Default)]
struct GaugeChip {
    registers: BTreeMap<u8, u16>,
    flag_reads: usize,
    writes: usize,
    /// How often it is busy before it answers.
    busy: usize,
    gone: bool,
}

struct GaugeBus(Mutex<GaugeChip>);

impl Algorithm for GaugeBus {
    fn xfer(&self, msgs: &mut [I2cMsg<'_>]) -> Result<usize> {
        let mut chip = self.0.lock().unwrap();
        if chip.gone {
            return Err(ENXIO);
        }
        if chip.busy > 0 {
            chip.busy -= 1;
            return Err(EBUSY);
        }
        let mut register = None;
        for msg in msgs.iter_mut() {
            assert_eq!(msg.addr, 0x55);
            if msg.flags & I2C_M_RD == 0 {
                // One byte says which register is read next; more would
                // change the register.
                chip.writes += usize::from(msg.data().len() != 1);
                register = msg.data().first().copied();
                continue;
            }
            let at = register.expect("a read without an address");
            chip.flag_reads += usize::from(at == 0x06);
            let word = chip.registers.get(&at).copied().expect("unknown register");
            assert_eq!(msg.data().len(), 2);
            msg.data_mut().copy_from_slice(&word.to_le_bytes());
        }
        // An address alone, without a read, is a write too.
        chip.writes += usize::from(msgs.last().is_none_or(|msg| msg.flags & I2C_M_RD == 0));
        Ok(msgs.len())
    }

    fn functionality(&self) -> u32 {
        I2C_FUNC_I2C | I2C_FUNC_SMBUS_EMUL
    }
}

/// The charger's registers that are written.
const CURRENT: u16 = 0x61;
const INPUT: u16 = 0x370;
const PET: u16 = 0x643;
const WD_CFG: u16 = 0x651;
const WD_TIMES: u16 = 0x653;

/// PMICs whose registers are memory.
#[derive(Default)]
struct Pmic {
    registers: Mutex<BTreeMap<(u8, u16), u8>>,
    /// What was written, by the register's offset in the charger.
    writes: Mutex<Vec<(u16, u8)>>,
    /// A register that does not take what is written.
    stuck: Mutex<Option<u16>>,
}

impl Pmic {
    fn set(&self, register: u16, value: u8) {
        self.registers
            .lock()
            .unwrap()
            .insert((2, 0x1000 + register), value);
    }
}

impl ControllerOps for Pmic {
    fn read_cmd(&self, _opcode: u8, sid: u8, addr: u16, buf: &mut [u8]) -> Result {
        let registers = self.registers.lock().unwrap();
        for (at, byte) in buf.iter_mut().enumerate() {
            *byte = *registers.get(&(sid, addr + at as u16)).unwrap_or(&0);
        }
        Ok(())
    }

    fn write_cmd(&self, _opcode: u8, sid: u8, addr: u16, buf: &[u8]) -> Result {
        assert_eq!((sid, buf.len()), (2, 1));
        let register = addr - 0x1000;
        assert!(
            [CURRENT, INPUT, PET, WD_CFG, WD_TIMES].contains(&register),
            "register {register:#x} is not to be written"
        );
        self.writes.lock().unwrap().push((register, buf[0]));
        if register != PET && *self.stuck.lock().unwrap() != Some(register) {
            self.set(register, buf[0]);
        }
        Ok(())
    }
}

static GAUGE: Mutex<Option<Arc<GaugeBus>>> = Mutex::new(None);
static PMIC: Mutex<Option<Arc<Pmic>>> = Mutex::new(None);

struct I2cController;
struct SpmiController;

kernel::of_device_table!(I2C_TABLE, (), [(of::DeviceId::new(c"test,gauge-bus"), ())]);
kernel::of_device_table!(
    SPMI_TABLE,
    (),
    [(of::DeviceId::new(c"test,charger-spmi"), ())]
);

impl platform::Driver for I2cController {
    type IdInfo = ();
    type Data<'bound> = AdapterRegistration;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&I2C_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<AdapterRegistration, Error> + 'bound {
        let bus = GAUGE.lock().unwrap().clone().ok_or(ENODEV)?;
        AdapterRegistration::add(pdev.as_ref(), c"gauge test bus", bus)
    }
}

impl platform::Driver for SpmiController {
    type IdInfo = ();
    type Data<'bound> = spmi::Registration;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&SPMI_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<spmi::Registration, Error> + 'bound {
        let pmic = PMIC.lock().unwrap().clone().ok_or(ENODEV)?;
        spmi::Registration::add(pdev, pmic)
    }
}

static I2C_CONTROLLER: Adapter<I2cController> = Adapter::new("test-gauge-bus");
static SPMI_CONTROLLER: Adapter<SpmiController> = Adapter::new("test-charger-spmi");

fn begin() -> FdtBuilder {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[1]);
    tree
}

fn new_bus() -> &'static Bus {
    Box::leak(Box::new(Bus::new()))
}

/// A machine with `chip` on its bus, and the gauge's driver.
fn with_gauge(chip: GaugeChip) -> (&'static Bus, Arc<GaugeBus>) {
    machine(chip, None, 1_800_000)
}

/// The same, with the charger too if there is a `pmic`, and a battery that
/// takes `current_max` µA.
fn machine(
    chip: GaugeChip,
    pmic: Option<Arc<Pmic>>,
    current_max: u32,
) -> (&'static Bus, Arc<GaugeBus>) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| crate::bq27xxx_battery::THIS_MODULE.init());
    let gauge = Arc::new(GaugeBus(Mutex::new(chip)));
    *GAUGE.lock().unwrap() = Some(gauge.clone());
    let mut tree = begin();
    // The phone's nodes: the battery's lowest voltage is what makes Linux
    // write to the gauge.
    tree.begin("battery");
    tree.strings("compatible", &["simple-battery"]);
    tree.cells("charge-full-design-microamp-hours", &[3_300_000]);
    tree.cells("voltage-min-design-microvolt", &[3_400_000]);
    tree.cells("voltage-max-design-microvolt", &[4_400_000]);
    tree.cells("constant-charge-current-max-microamp", &[current_max]);
    tree.cells("phandle", &[1]);
    tree.end();
    tree.begin("i2c@a88000");
    tree.strings("compatible", &["test,gauge-bus"]);
    tree.cells("reg", &[0xa88000, 0x4000]);
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[0]);
    tree.begin("bq27441-battery@55");
    tree.strings("compatible", &["ti,bq27411"]);
    tree.cells("reg", &[0x55]);
    tree.cells("monitored-battery", &[1]);
    tree.end();
    tree.end();
    let has_charger = pmic.is_some();
    if has_charger {
        *PMIC.lock().unwrap() = pmic;
        charger_node(&mut tree, true);
    }
    tree.end();
    let platform = new_bus();
    platform.register(&I2C_CONTROLLER);
    platform.register(&SPMI_CONTROLLER);
    platform.populate(tree.finish());
    if has_charger {
        kestrel_mfd::qcom_spmi_pmic::THIS_MODULE.init();
        crate::qcom_smbx::THIS_MODULE.init_on(platform);
    }
    (platform, gauge)
}

/// The PMIC with the charger, whose battery is known if `battery`.
fn charger_node(tree: &mut FdtBuilder, battery: bool) {
    tree.begin("spmi@c440000");
    tree.strings("compatible", &["test,charger-spmi"]);
    tree.cells("reg", &[0xc440000, 0x1100]);
    tree.cells("#address-cells", &[2]);
    tree.cells("#size-cells", &[0]);
    tree.begin("pmic@2");
    tree.strings("compatible", &["qcom,pmi8998", "qcom,spmi-pmic"]);
    tree.cells("reg", &[2, 0]);
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[0]);
    tree.begin("charger@1000");
    tree.strings("compatible", &["qcom,pmi8998-charger"]);
    tree.cells("reg", &[0x1000]);
    if battery {
        tree.cells("monitored-battery", &[1]);
    }
    tree.end();
    tree.end();
    tree.end();
}

fn battery(name: &str) -> Result<String> {
    sysfs::read(&format!("class/power_supply/bq27411-0/{name}"))
}

fn charger(name: &str) -> String {
    sysfs::read(&format!("class/power_supply/pmi8998-charger/{name}")).unwrap()
}

/// A battery that empties: 3.85 V, 24.5 degrees, 71 %, 350 mA out.
fn discharging() -> GaugeChip {
    GaugeChip {
        registers: BTreeMap::from([
            (0x02, 2976),
            (0x04, 3850),
            (0x06, 0),
            (0x08, 1700),
            (0x0e, 2440),
            (0x10, -350i16 as u16),
            (0x1c, 71),
            (0x3c, 3240),
        ]),
        ..GaugeChip::default()
    }
}

#[test]
fn the_gauge_reads_as_in_linux_and_is_never_written() {
    let _serial = serial();
    let (platform, gauge) = with_gauge(discharging());
    for (name, text) in [
        ("type", "Battery\n"),
        ("status", "Discharging\n"),
        ("present", "1\n"),
        ("voltage_now", "3850000\n"),
        ("current_now", "-350000\n"),
        ("capacity", "71\n"),
        ("capacity_level", "Normal\n"),
        ("temp", "245\n"),
        ("technology", "Li-ion\n"),
        ("charge_now", "1700000\n"),
        ("charge_full", "2440000\n"),
        ("charge_full_design", "3240000\n"),
        ("health", "Good\n"),
        ("manufacturer", "Texas Instruments\n"),
    ] {
        assert_eq!(battery(name).unwrap(), text, "{name}");
    }

    // The current's sign says which way the charge goes.
    for (current, status) in [(120, "Charging\n"), (0, "Not charging\n")] {
        gauge.0.lock().unwrap().registers.insert(0x10, current);
        assert_eq!(battery("status").unwrap(), status);
    }
    gauge.0.lock().unwrap().registers.insert(0x06, 1 << 9);
    assert_eq!(battery("status").unwrap(), "Full\n");

    // A busy bus is asked three times.
    gauge.0.lock().unwrap().busy = 2;
    assert_eq!(battery("voltage_now").unwrap(), "3850000\n");
    gauge.0.lock().unwrap().busy = 3;
    assert_eq!(battery("voltage_now"), Err(EBUSY));

    assert_eq!(gauge.0.lock().unwrap().writes, 0);
    assert!(platform.unbind(c"a88000.i2c"));
    assert!(battery("type").is_err());
}

#[test]
fn the_gauges_flags_are_cached_and_say_how_the_battery_is() {
    let _serial = serial();
    for (flags, health, level) in [
        (1 << 1, "Dead\n", "Critical\n"),
        (1 << 2, "Dead\n", "Low\n"),
        (1 << 9, "Good\n", "Full\n"),
        (1 << 14, "Cold\n", "Normal\n"),
        (1 << 15, "Overheat\n", "Normal\n"),
    ] {
        let mut chip = discharging();
        chip.registers.insert(0x06, flags);
        let (platform, gauge) = with_gauge(chip);
        assert_eq!(battery("health").unwrap(), health);
        assert_eq!(battery("capacity_level").unwrap(), level);
        assert_eq!(battery("capacity").unwrap(), "71\n");
        // Once, when the driver started.
        assert_eq!(gauge.0.lock().unwrap().flag_reads, 1);
        assert!(platform.unbind(c"a88000.i2c"));
    }
}

#[test]
fn a_gauge_that_does_not_answer_is_not_present() {
    let _serial = serial();
    let (platform, _gauge) = with_gauge(GaugeChip {
        gone: true,
        ..GaugeChip::default()
    });
    assert_eq!(battery("present").unwrap(), "0\n");
    assert_eq!(battery("capacity"), Err(ENXIO));
    assert!(platform.unbind(c"a88000.i2c"));
}

#[test]
fn the_charger_is_watched() {
    let _serial = serial();
    let pmic = Arc::new(Pmic::default());
    *PMIC.lock().unwrap() = Some(pmic.clone());
    let mut tree = begin();
    charger_node(&mut tree, false);
    tree.end();
    let bus = new_bus();
    bus.register(&SPMI_CONTROLLER);
    bus.populate(tree.finish());
    kestrel_mfd::qcom_spmi_pmic::THIS_MODULE.init();
    crate::qcom_smbx::THIS_MODULE.init_on(bus);

    // No cable.
    assert_eq!(charger("online"), "0\n");
    assert_eq!(charger("status"), "Discharging\n");
    assert_eq!(charger("usb_type"), "[Unknown] SDP DCP CDP\n");
    assert_eq!(charger("model_name"), "pmi8998\n");
    assert_eq!(charger("manufacturer"), "Qualcomm\n");

    // Either bit alone is no supply: USB chosen but dead, or another
    // source.
    for path in [1 << 4, 1 << 0] {
        pmic.set(0x60b, path);
        assert_eq!(charger("online"), "0\n");
    }
    pmic.set(0x60b, 1 << 4 | 1 << 0);
    assert_eq!(charger("online"), "1\n");
    pmic.set(0x607, 20);
    assert_eq!(charger("current_max"), "500000\n");

    // The kind of port, once it is known.
    let path = "class/power_supply/pmi8998-charger/usb_type";
    assert_eq!(sysfs::read(path), Err(EAGAIN));
    pmic.set(0x307, 1);
    for (result, kind) in [
        (1 << 0, "Unknown [SDP] DCP CDP\n"),
        (1 << 1, "Unknown SDP [DCP] CDP\n"),
        (1 << 2, "Unknown SDP DCP [CDP]\n"),
        (1 << 3, "Unknown SDP [DCP] CDP\n"),
        (1 << 4, "Unknown SDP [DCP] CDP\n"),
    ] {
        pmic.set(0x308, result);
        assert_eq!(charger("usb_type"), kind);
    }

    // It says that it charges with a current of nothing too.
    pmic.set(0x06, 3);
    assert_eq!(charger("status"), "Not charging\n");
    pmic.set(CURRENT, 20);
    for (state, status) in [
        (0, "Charging\n"),
        (4, "Charging\n"),
        (5, "Full\n"),
        (6, "Full\n"),
        (7, "Not charging\n"),
        // The other bits are not the state.
        (0xf8 | 2, "Charging\n"),
    ] {
        pmic.set(0x06, state);
        assert_eq!(charger("status"), status, "state {state:#x}");
    }
    for (bits, health) in [
        (0, "Good\n"),
        (1 << 0, "Cold\n"),
        (1 << 1, "Overheat\n"),
        (1 << 2, "Cool\n"),
        (1 << 3, "Warm\n"),
        (1 << 5 | 1 << 1, "Over voltage\n"),
    ] {
        pmic.set(0x07, bits);
        assert_eq!(charger("health"), health);
    }
    // Overvoltage stops the charging whatever the state.
    assert_eq!(charger("status"), "Not charging\n");

    // The device tree names no battery, so nothing charges it, and the
    // current set above goes.
    pass(30);
    assert_eq!(pmic.take_writes(), [(CURRENT, 0)]);
    assert!(bus.unbind(c"c440000.spmi"));
}

/// Let `seconds` pass, with what is due in them.
fn pass(seconds: i64) {
    for _ in 0..seconds {
        delay::fsleep(Delta::from_secs(1));
        run_due_work();
    }
}

impl Pmic {
    fn get(&self, register: u16) -> u8 {
        *self
            .registers
            .lock()
            .unwrap()
            .get(&(2, 0x1000 + register))
            .unwrap_or(&0)
    }

    fn take_writes(&self) -> Vec<(u16, u8)> {
        core::mem::take(&mut *self.writes.lock().unwrap())
    }

    /// The phone's charger as its boot loader leaves it, on a cable.
    fn as_booted() -> Arc<Pmic> {
        let pmic = Pmic::default();
        for (register, value) in [
            (0x06, 0x43),
            (0x60, 10),
            (0x70, 0x73),
            (0x370, 20),
            (0x60b, 0x95),
            (WD_TIMES, 0x7f),
            (WD_CFG, 0x20),
        ] {
            pmic.set(register, value);
        }
        Arc::new(pmic)
    }
}

const START: [(u16, u8); 4] = [(WD_TIMES, 0xf3), (PET, 1), (WD_CFG, 0x21), (CURRENT, 20)];
const STOP: [(u16, u8); 3] = [(CURRENT, 0), (WD_CFG, 0x20), (WD_TIMES, 0x7f)];

/// [`START`] with, and [`STOP`] from, a wall charger.
const START_WALL: [(u16, u8); 5] = [START[0], START[1], START[2], START[3], (INPUT, 60)];
const STOP_WALL: [(u16, u8); 4] = [STOP[0], STOP[1], STOP[2], (INPUT, 20)];

fn unplug(platform: &'static Bus) {
    assert!(platform.unbind(c"c440000.spmi"));
    assert!(platform.unbind(c"a88000.i2c"));
}

#[test]
fn the_battery_is_charged_with_the_watchdog_on() {
    let _serial = serial();
    let pmic = Pmic::as_booted();
    let (platform, gauge) = machine(discharging(), Some(pmic.clone()), 1_800_000);
    assert_eq!(charger("status"), "Not charging\n");
    pass(4);
    assert_eq!(pmic.take_writes(), []);
    // The watchdog first, then the current; then a pet for each look.
    pass(1);
    assert_eq!(pmic.take_writes(), START);
    assert_eq!(charger("status"), "Charging\n");
    pass(15);
    assert_eq!(pmic.take_writes(), [(PET, 1); 3]);

    // Going down, all is as the boot loader left it, and stays so.
    call_reboot_notifiers(SYS_RESTART, None);
    assert_eq!(pmic.take_writes(), STOP);
    pass(20);
    assert_eq!(pmic.take_writes(), []);
    assert_eq!(gauge.0.lock().unwrap().writes, 0);
    unplug(platform);
    assert_eq!(pmic.take_writes(), []);

    // So it is when the driver goes.
    let pmic = Pmic::as_booted();
    let (platform, _gauge) = machine(discharging(), Some(pmic.clone()), 1_800_000);
    pass(5);
    assert_eq!(pmic.take_writes(), START);
    unplug(platform);
    assert_eq!(pmic.take_writes(), STOP);
    pass(20);
    assert_eq!(pmic.take_writes(), []);
}

#[test]
fn charging_stops_when_anything_is_wrong() {
    let _serial = serial();
    let pmic = Pmic::as_booted();
    let (platform, gauge) = machine(discharging(), Some(pmic.clone()), 1_800_000);
    let set = |register, value| {
        gauge.0.lock().unwrap().registers.insert(register, value);
    };
    let kelvin = |tenths: u16| tenths + 2731;
    pass(5);
    assert_eq!(pmic.take_writes(), START);

    // The temperature, and how far it has to come back.
    for (edge, out, back) in [(100, 99, [119, 120]), (450, 451, [431, 430])] {
        set(0x02, kelvin(edge));
        pass(5);
        assert_eq!(pmic.take_writes(), [(PET, 1)]);
        set(0x02, kelvin(out));
        pass(5);
        assert_eq!(pmic.take_writes(), STOP);
        for (temperature, writes) in back.into_iter().zip([&[][..], &START[..]]) {
            set(0x02, kelvin(temperature));
            pass(5);
            assert_eq!(pmic.take_writes(), writes, "at {temperature}");
        }
    }
    set(0x02, kelvin(245));

    for millivolts in [2999, 4401] {
        set(0x04, millivolts);
        pass(5);
        assert_eq!(pmic.take_writes(), STOP, "at {millivolts} mV");
        set(0x04, 3850);
        pass(5);
        assert_eq!(pmic.take_writes(), START);
    }

    // The gauge does not answer: found at once, not when its flags are
    // read again.
    gauge.0.lock().unwrap().gone = true;
    pass(5);
    assert_eq!(pmic.take_writes(), STOP);
    gauge.0.lock().unwrap().gone = false;
    pass(10);
    assert_eq!(pmic.take_writes()[..4], START);

    // The charger complains, is off, or would charge too high.
    for (register, bad, good) in [
        (0x07, 1 << 5, 0),
        (0x07, 1 << 1, 0),
        (0x06, 7, 3),
        (0x70, 0x7a, 0x73),
    ] {
        pmic.set(register, bad);
        pass(5);
        assert_eq!(pmic.take_writes(), STOP, "register {register:#x}");
        pmic.set(register, good);
        pass(5);
        assert_eq!(pmic.take_writes(), START);
    }
    unplug(platform);
    pmic.take_writes();
}

#[test]
fn a_battery_that_takes_less_is_not_charged() {
    let _serial = serial();
    for (current_max, charged) in [(499_999, false), (500_000, true)] {
        let pmic = Pmic::as_booted();
        let (platform, _gauge) = machine(discharging(), Some(pmic.clone()), current_max);
        pass(5);
        assert_eq!(!pmic.take_writes().is_empty(), charged);
        unplug(platform);
    }
}

#[test]
fn no_current_without_a_watchdog_and_none_left_behind() {
    let _serial = serial();
    // The watchdog cannot be set up: no current is ever allowed.
    for stuck in [WD_TIMES, WD_CFG] {
        let pmic = Pmic::as_booted();
        *pmic.stuck.lock().unwrap() = Some(stuck);
        let (platform, _gauge) = machine(discharging(), Some(pmic.clone()), 1_800_000);
        pass(20);
        assert!(
            pmic.take_writes()
                .iter()
                .all(|(register, _)| *register != CURRENT)
        );
        assert_eq!((pmic.get(WD_TIMES), pmic.get(WD_CFG)), (0x7f, 0x20));
        unplug(platform);
    }

    // Nor one from the boot loader, for a battery that is too hot.
    let pmic = Pmic::as_booted();
    pmic.set(CURRENT, 4);
    let (platform, gauge) = machine(discharging(), Some(pmic.clone()), 1_800_000);
    gauge.0.lock().unwrap().registers.insert(0x02, 500 + 2731);
    pass(10);
    assert_eq!(pmic.take_writes(), [(CURRENT, 0)]);
    unplug(platform);

    // The current does not stop: it is tried again, and the watchdog is
    // left to bite.
    let pmic = Pmic::as_booted();
    let (platform, gauge) = machine(discharging(), Some(pmic.clone()), 1_800_000);
    pass(5);
    assert_eq!(pmic.take_writes(), START);
    *pmic.stuck.lock().unwrap() = Some(CURRENT);
    gauge.0.lock().unwrap().registers.insert(0x02, 2731 + 600);
    pass(10);
    assert_eq!(pmic.take_writes(), [(CURRENT, 0); 2]);
    assert_eq!(pmic.get(WD_CFG), 0x21);
    *pmic.stuck.lock().unwrap() = None;
    pass(5);
    assert_eq!(pmic.take_writes(), STOP);
    unplug(platform);
}

#[test]
fn only_a_wall_charger_gives_more() {
    let _serial = serial();
    let pmic = Pmic::as_booted();
    let (platform, gauge) = machine(discharging(), Some(pmic.clone()), 1_800_000);
    let plug = |done, kind, adapts| {
        pmic.set(0x307, done);
        pmic.set(0x308, kind);
        pmic.set(0x380, adapts);
        pass(5);
        let mut writes = pmic.take_writes();
        writes.retain(|(register, _)| *register == INPUT);
        writes
    };
    // Not found out yet; a computer; its charging port; an unknown one; a
    // wall charger that the charger would not adapt to.
    for (done, kind) in [(0, 1 << 3), (1, 1 << 0), (1, 1 << 2), (1, 1 << 4)] {
        assert_eq!(plug(done, kind, 1 << 2), [], "{done} {kind:#x}");
    }
    assert_eq!(plug(1, 1 << 3, 0xff & !(1 << 2)), []);
    for kind in [1 << 3, 1 << 1] {
        assert_eq!(plug(1, 0x80 | kind, 1 << 2), [(INPUT, 60)]);
        assert_eq!(plug(1, kind, 1 << 2), []);
        // It is a computer now.
        assert_eq!(plug(1, 1 << 0, 1 << 2), [(INPUT, 20)]);
    }

    // The cable goes.
    assert_eq!(plug(1, 1 << 3, 1 << 2), [(INPUT, 60)]);
    pmic.set(0x60b, 0);
    assert_eq!(plug(1, 1 << 3, 1 << 2), [(INPUT, 20)]);
    pmic.set(0x60b, 0x95);
    assert_eq!(plug(1, 1 << 3, 1 << 2), [(INPUT, 60)]);

    // Too hot: neither charged nor fed with more.
    let temperature = |tenths: u16| {
        let mut gauge = gauge.0.lock().unwrap();
        gauge.registers.insert(0x02, tenths + 2731);
    };
    temperature(460);
    pass(5);
    assert_eq!(pmic.take_writes(), STOP_WALL);
    temperature(245);
    pass(5);
    assert_eq!(pmic.take_writes(), START_WALL);

    // The machine goes down.
    unplug(platform);
    assert_eq!(pmic.get(INPUT), 20);

    // A higher limit is left alone; one that does not take stays.
    for (limit, stuck, writes) in [
        (60, None, &[][..]),
        (20, Some(INPUT), &[(INPUT, 60), (INPUT, 20)][..]),
    ] {
        let pmic = Pmic::as_booted();
        pmic.set(INPUT, limit);
        pmic.set(0x307, 1);
        pmic.set(0x308, 1 << 3);
        pmic.set(0x380, 1 << 2);
        *pmic.stuck.lock().unwrap() = stuck;
        let (platform, _gauge) = machine(discharging(), Some(pmic.clone()), 1_800_000);
        pass(5);
        assert_eq!(pmic.take_writes()[4..], *writes);
        unplug(platform);
        assert_eq!(pmic.get(INPUT), limit);
    }
}
