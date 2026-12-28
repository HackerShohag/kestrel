// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the RMI4 driver, on a simulated chip behind a simulated
//! I2C controller. As in a real one, a register takes one address however
//! many bytes it has, reading goes on into the next register, reading the
//! interrupt status clears it, and a reset forgets the settings.

use std::collections::BTreeMap;
use std::sync::Mutex;

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use core::time::Duration;

use kernel::device::Core;
use kernel::i2c::{
    self, AdapterRegistration, Algorithm, I2C_FUNC_I2C, I2C_FUNC_SMBUS_EMUL, I2C_M_RD, I2cMsg,
};
use kernel::input::{
    self, ABS_MT_ORIENTATION, ABS_MT_POSITION_X, ABS_MT_POSITION_Y, ABS_MT_PRESSURE, ABS_MT_SLOT,
    ABS_MT_TOOL_TYPE, ABS_MT_TOUCH_MAJOR, ABS_MT_TOUCH_MINOR, ABS_MT_TRACKING_ID, ABS_PRESSURE,
    ABS_X, ABS_Y, BTN_TOUCH, BUS_RMI, EV_ABS, EV_KEY, EV_SYN, INPUT_PROP_DIRECT, InputDevice,
    InputValue, SYN_REPORT,
};
use kernel::irq;
use kernel::of;
use kernel::platform::{self, Adapter, Bus};
use kernel::prelude::*;
use kernel::sync::SpinLock;
use kernel::sysfs;
use kernel::testing::FdtBuilder;

/// The chip's interrupt, as the GIC numbers it.
const IRQ: u32 = 90 + 32;

const F01_DATA: u16 = 0x13;
const F01_CONTROL: u16 = 0x20;
const F01_COMMAND: u16 = 0x30;
const F01_QUERY: u16 = 0x40;
const F12_DATA: u16 = 0x206;
const F12_CONTROL: u16 = 0x215;
const F12_QUERY: u16 = 0x240;
/// Sources: F34 has 0, F01 has 1, F12 has 2 and 3.
const F01_IRQ: u8 = 1 << 1;
const TOUCH_IRQ: u8 = 1 << 2;

struct Chip {
    registers: BTreeMap<u16, Vec<u8>>,
    page: u8,
    offset: u8,
    resets: usize,
    /// What was written, but for page changes.
    writes: Vec<(u16, Vec<u8>)>,
    /// What is on the sensor when touches are first enabled.
    touching: Option<[[u8; 8]; 3]>,
    /// The chip does not acknowledge its address.
    gone: bool,
    /// It is not an RMI4 chip, but one that takes its place.
    replacement: Option<Replacement>,
}

/// What a controller of a replacement screen has instead of registers, as
/// recorded from one in a phone.
struct Replacement {
    /// What it goes on with, whatever address is read.
    stream: Vec<u8>,
    /// The addresses it knows, with what is there.
    known: BTreeMap<u16, Vec<u8>>,
    /// The packet of the last interrupt.
    packet: Vec<u8>,
    /// Packets that each take the place of the one before while that is
    /// being read, last one first: the read goes on with the new one.
    next: Vec<Vec<u8>>,
    /// Reads of addresses it does not know.
    strays: Vec<u16>,
}

impl Replacement {
    fn new() -> Replacement {
        let known: [(u16, &[u8]); 7] = [
            (0xe9, &[0x08, 0x2b, 0x22, 0x0d, 0x06, 0x23]),
            (0xe3, &[0x2b, 0x22, 0x0d, 0x06, 0x23, 0x00]),
            (0xdd, &[0x4a, 0x00, 0x13, 0x08, 0x2b, 0x22]),
            (0x13, &[0x37, 0x04, 0xe7, 0x08, 0x81, 0xbd]),
            (0x36, b"S3706B\0\0\0\0\xa9\x03"),
            (0x0d, &[0x20]),
            (0x0e, &[0x7f]),
        ];
        Replacement {
            stream: Vec::new(),
            known: known
                .into_iter()
                .map(|(address, bytes)| (address, bytes.to_vec()))
                .collect(),
            packet: alloc::vec![0x81, 0xbd, 0x09, 0x10, 0x29, 0x01, 0x01, 0x26, 0x26, 0x80],
            next: Vec::new(),
            strays: Vec::new(),
        }
    }

    fn read(&mut self, address: u16, out: &mut [u8]) {
        if address == 0x0b
            && let Some(packet) = self.next.pop()
        {
            self.packet = packet;
            self.stream = self.packet.clone();
        } else if address == 0x06 {
            self.stream = self.packet.clone();
        } else if let Some(bytes) = self.known.get(&address) {
            self.stream = bytes.clone();
        } else if !matches!(address, 0x0b | 0x08) {
            self.strays.push(address);
        }
        for byte in out {
            *byte = if self.stream.is_empty() {
                0
            } else {
                self.stream.remove(0)
            };
        }
    }

    /// Have a packet with `objects`, of which `there` are there.
    fn touch(&mut self, there: u16, objects: &[[u8; 8]]) {
        let [low, high] = there.to_le_bytes();
        self.packet = alloc::vec![0, TOUCH_IRQ, low, high];
        self.packet.extend(objects.concat());
    }
}

impl Chip {
    fn new() -> Chip {
        let mut chip = Chip {
            registers: BTreeMap::new(),
            page: 9,
            offset: 0,
            resets: 0,
            writes: Vec::new(),
            touching: None,
            gone: false,
            replacement: None,
        };
        // The table: F34 first, then F01; nothing on page 1; F12 on 2.
        chip.entry(0xe9, [0x60, 0x70, 0x78, 0x10, 0x41, 0x34]);
        chip.entry(0xe3, [0x40, 0x30, 0x20, 0x13, 0x01, 0x01]);
        chip.entry(0xdd, [0; 6]);
        chip.entry(0x2e9, [0x40, 0x00, 0x15, 0x06, 0x02, 0x12]);
        chip.set(0x10, &[0]);

        // F01: Synaptics, adjustable doze, query 42.
        for (at, byte) in [1, 0xa0, 0, 0, 0, 18, 5, 7, 0, 0, 0]
            .into_iter()
            .enumerate()
        {
            chip.set(F01_QUERY + at as u16, &[byte]);
        }
        // The product's name is one register of ten bytes.
        chip.set(F01_QUERY + 11, b"S3706B\0\0\0\0");
        // Queries 17 and 18 have the package and the build here.
        chip.set(F01_QUERY + 17, &[0x34, 0x12, 0x78, 0x56, 0, 0, 0, 0]);
        chip.set(F01_QUERY + 18, &[0x44, 0x33, 0x22]);
        chip.set(F01_QUERY + 21, &[1]);
        chip.set(F01_QUERY + 22, &[1]);
        chip.set(F01_QUERY + 23, &[3]);

        // F12 describes its registers: control 8 and 20, data 1 and 15.
        chip.set(F12_QUERY, &[1]);
        chip.describe(F12_QUERY + 1, &[(0, &[1, 1])]);
        chip.describe(F12_QUERY + 4, &[(8, &[14, 0x0f]), (20, &[1, 1])]);
        // Data 1 has 3 objects; its size is in the two-byte field.
        chip.describe(F12_QUERY + 7, &[(1, &[0, 24, 0, 0x07]), (15, &[2, 1])]);
        let mut tuning = [0; 14];
        tuning[..4].copy_from_slice(&[0x37, 0x04, 0xe7, 0x08]);
        chip.set(F12_CONTROL, &tuning);
        chip.set(F12_CONTROL + 1, &[0]);
        chip.set(F12_DATA, &[0; 24]);
        chip.set(F12_DATA + 1, &[0; 2]);
        chip.reset();
        chip
    }

    fn set(&mut self, address: u16, bytes: &[u8]) {
        self.registers.insert(address, bytes.to_vec());
    }

    fn entry(&mut self, address: u16, bytes: [u8; 6]) {
        for (at, byte) in bytes.into_iter().enumerate() {
            self.set(address + at as u16, &[byte]);
        }
    }

    /// The three registers that describe `items`, by register number.
    fn describe(&mut self, address: u16, items: &[(usize, &[u8])]) {
        let mut presence = alloc::vec![0u8; 4];
        let mut structure = Vec::new();
        for (register, description) in items {
            presence[1 + register / 8] |= 1 << (register % 8);
            structure.extend_from_slice(description);
        }
        presence[0] = structure.len() as u8;
        self.set(address, &[presence.len() as u8]);
        self.set(address + 1, &presence);
        self.set(address + 2, &structure);
    }

    /// What it starts with: asleep, unconfigured, all sources on but
    /// those of F12.
    fn reset(&mut self) {
        self.set(F01_CONTROL, &[0x05]);
        self.set(F01_CONTROL + 1, &[0x03]);
        self.set(F01_CONTROL + 2, &[3]);
        self.set(F01_CONTROL + 3, &[30]);
        self.set(F01_DATA, &[0x81]);
        self.set(F01_DATA + 1, &[F01_IRQ]);
    }

    fn get(&self, address: u16) -> &[u8] {
        self.registers.get(&address).map_or(&[], |bytes| bytes)
    }

    fn read(&mut self, out: &mut [u8]) {
        let mut address = u16::from_be_bytes([self.page, self.offset]);
        if let Some(chip) = &mut self.replacement {
            // It has one page, whatever is written to the page register.
            return chip.read(address & 0xff, out);
        }
        let mut at = 0;
        while at < out.len() {
            let bytes = self.registers.get(&address).cloned();
            for byte in bytes.unwrap_or(alloc::vec![0]) {
                if at < out.len() {
                    out[at] = byte;
                    at += 1;
                }
            }
            if address == F01_DATA + 1 {
                self.set(address, &[0]);
            }
            address = address.wrapping_add(1);
        }
    }

    fn write(&mut self, data: &[u8]) {
        let [offset, data @ ..] = data else { return };
        self.offset = *offset;
        if data.is_empty() {
            return;
        }
        if *offset == 0xff {
            self.page = data[0];
            return;
        }
        let address = u16::from_be_bytes([self.page, *offset]);
        self.writes.push((address, data.to_vec()));
        if address == F01_COMMAND && data == [1] {
            self.resets += 1;
            self.reset();
            return;
        }
        self.set(address, data);
        if address == F01_CONTROL + 1
            && data[0] & TOUCH_IRQ != 0
            && let Some(objects) = self.touching.take()
        {
            self.touch(objects);
        }
        if address == F01_CONTROL && data[0] & 0x80 != 0 {
            self.set(F01_DATA, &[0]);
        }
    }

    /// Put `objects` on the sensor.
    fn touch(&mut self, objects: [[u8; 8]; 3]) {
        self.set(F12_DATA, &objects.concat());
        self.set(F01_DATA + 1, &[TOUCH_IRQ]);
    }
}

struct FakeBus(Mutex<Chip>);

impl Algorithm for FakeBus {
    fn xfer(&self, msgs: &mut [I2cMsg<'_>]) -> Result<usize> {
        let mut chip = self.0.lock().unwrap();
        if chip.gone {
            return Err(ENXIO);
        }
        for msg in msgs.iter_mut() {
            assert_eq!(msg.addr, 0x20);
            if msg.flags & I2C_M_RD != 0 {
                chip.read(msg.data_mut());
            } else {
                chip.write(msg.data());
            }
        }
        Ok(msgs.len())
    }

    fn functionality(&self) -> u32 {
        I2C_FUNC_I2C | I2C_FUNC_SMBUS_EMUL
    }
}

static BUS: Mutex<Option<Arc<FakeBus>>> = Mutex::new(None);

struct Controller;

kernel::of_device_table!(
    CONTROLLER_TABLE,
    (),
    [(of::DeviceId::new(c"test,rmi4-bus"), ())]
);

impl platform::Driver for Controller {
    type IdInfo = ();
    type Data<'bound> = AdapterRegistration;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&CONTROLLER_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<AdapterRegistration, Error> + 'bound {
        let bus = BUS.lock().unwrap().clone().ok_or(ENODEV)?;
        AdapterRegistration::add(pdev.as_ref(), c"RMI4 test bus", bus)
    }
}

static CONTROLLER: Adapter<Controller> = Adapter::new("test-rmi4-bus");

/// The phone's nodes, but for the supplies, which are dummies here.
/// `sensor` adds properties to F12's.
fn tree(sensor: impl FnOnce(&mut FdtBuilder)) -> kestrel_core::fdt::Fdt<'static> {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[1]);
    tree.begin("intc@17a00000");
    tree.strings("compatible", &["arm,gic-v3"]);
    tree.cells("#interrupt-cells", &[3]);
    tree.flag("interrupt-controller");
    tree.cells("phandle", &[1]);
    tree.end();
    tree.begin("i2c@a90000");
    tree.strings("compatible", &["test,rmi4-bus"]);
    tree.cells("reg", &[0xa90000, 0x4000]);
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[0]);
    tree.begin("synaptics-rmi4-i2c@20");
    tree.strings("compatible", &["syna,rmi4-s3706b", "syna,rmi4-i2c"]);
    tree.cells("reg", &[0x20]);
    tree.cells("interrupts-extended", &[1, 0, 90, 2]);
    tree.cells("syna,reset-delay-ms", &[200]);
    tree.cells("syna,startup-delay-ms", &[200]);
    tree.begin("rmi4-f01@1");
    tree.cells("reg", &[1]);
    tree.cells("syna,nosleep-mode", &[1]);
    tree.cells("syna,doze-interval-ms", &[50]);
    tree.end();
    tree.begin("rmi4-f12@12");
    tree.cells("reg", &[0x12]);
    tree.cells("touchscreen-x-mm", &[68]);
    tree.cells("touchscreen-y-mm", &[144]);
    tree.cells("syna,sensor-type", &[1]);
    sensor(&mut tree);
    tree.end();
    tree.end();
    tree.end();
    tree.end();
    tree.finish()
}

/// Records the frames of RMI4 devices.
struct Recorder(SpinLock<Vec<Vec<InputValue>>>);

impl input::Handler for Recorder {
    fn connect(&self, _device: &Arc<InputDevice>) {}
    fn disconnect(&self, _device: &Arc<InputDevice>) {}
    fn events(&self, device: &InputDevice, frame: &[InputValue], _time: Duration) {
        if device.id().bustype == BUS_RMI {
            self.0.lock().push(frame.to_vec());
        }
    }
}

static RECORDER: Recorder = Recorder(SpinLock::__new(Vec::new()));

/// The next frame, which must be the only one.
fn frame() -> Vec<(u16, u16, i32)> {
    let mut frames = core::mem::take(&mut *RECORDER.0.lock());
    assert_eq!(frames.len(), 1, "{frames:?}");
    frames
        .remove(0)
        .iter()
        .map(|value| (value.r#type, value.code, value.value))
        .collect()
}

const SYN: (u16, u16, i32) = (EV_SYN, SYN_REPORT, 0);

fn abs(code: u16, value: i32) -> (u16, u16, i32) {
    (EV_ABS, code, value)
}

/// A machine with `chip` on its bus and the drivers loaded.
struct Machine {
    platform: &'static Bus,
    bus: Arc<FakeBus>,
}

impl Machine {
    fn new(chip: Chip, sensor: impl FnOnce(&mut FdtBuilder)) -> Machine {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            input::register_handler(&RECORDER);
            kernel::module::init(&[&super::THIS_MODULE]);
        });
        RECORDER.0.lock().clear();
        let bus = Arc::new(FakeBus(Mutex::new(chip)));
        *BUS.lock().unwrap() = Some(bus.clone());
        let platform: &'static Bus = std::boxed::Box::leak(std::boxed::Box::new(Bus::new()));
        platform.register(&CONTROLLER);
        platform.populate(tree(sensor));
        Machine { platform, bus }
    }

    fn chip(&self) -> std::sync::MutexGuard<'_, Chip> {
        self.bus.0.lock().unwrap()
    }

    /// The driver of the chip, if one is bound.
    fn driver(&self) -> Option<&'static str> {
        i2c::BUS
            .devices()
            .into_iter()
            .find(|(name, _, _)| name.to_bytes().ends_with(b"-0020"))
            .and_then(|(_, _, driver)| driver)
    }

    fn unplug(self) {
        assert!(self.platform.unbind(c"a90000.i2c"));
        assert!(rmi_input().is_none());
        assert!(!irq::fake::raise(IRQ), "nobody has the interrupt");
    }
}

fn rmi_input() -> Option<Arc<InputDevice>> {
    input::devices()
        .into_iter()
        .find(|device| device.id().bustype == BUS_RMI)
}

/// What attribute `name` of the only chip reads.
fn attribute(name: &str) -> String {
    let directory = sysfs::create_dir_all("bus/rmi4/devices").unwrap();
    let mut index = 0;
    while let Some(entry) = directory.read_dir(index).unwrap() {
        if entry.name.starts_with("rmi4-") {
            return sysfs::read(&format!("bus/rmi4/devices/{}/{name}", entry.name)).unwrap();
        }
        index += 1;
    }
    panic!("no chip in sysfs");
}

fn serial() -> std::sync::MutexGuard<'static, ()> {
    crate::SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[test]
fn fingers_become_slots() {
    let _serial = serial();
    let machine = Machine::new(Chip::new(), |_| {});
    assert_eq!(machine.driver(), Some("rmi4_i2c"));

    // Reset once, then told: no sleep mode, sleeping allowed, configured;
    // a check each 50 ms; the sources of touches on and of motion off.
    {
        let chip = machine.chip();
        assert_eq!(chip.resets, 1);
        assert_eq!(chip.writes[0], (F01_COMMAND, alloc::vec![1]));
        assert_eq!(chip.get(F01_CONTROL), [0x80]);
        assert_eq!(chip.get(F01_CONTROL + 1), [0x03 | TOUCH_IRQ]);
        assert_eq!(chip.get(F01_CONTROL + 2), [5]);
        assert_eq!(chip.get(F01_CONTROL + 3), [30]);
        // Nothing else was written, F34 (the firmware) least of all.
        for (address, _) in &chip.writes {
            assert!(
                *address == F01_COMMAND || (F01_CONTROL..=F01_CONTROL + 3).contains(address),
                "{address:#x} was written"
            );
        }
    }

    let input = rmi_input().unwrap();
    assert_eq!(input.name(), c"Synaptics S3706B");
    assert_eq!(input.id().vendor, 0x06cb);
    assert!(input.phys().unwrap().to_bytes().ends_with(b"/input0"));
    assert!(input.properties().test(INPUT_PROP_DIRECT));
    assert!(input.capabilities(EV_KEY).unwrap().test(BTN_TOUCH));
    let x = input.abs_info(ABS_MT_POSITION_X).unwrap();
    assert_eq!((x.minimum, x.maximum, x.resolution), (0, 1079, 15));
    let y = input.abs_info(ABS_Y).unwrap();
    assert_eq!((y.minimum, y.maximum, y.resolution), (0, 2279, 15));
    assert_eq!(input.abs_info(ABS_MT_SLOT).unwrap().maximum, 2);

    assert_eq!(attribute("manufacturer_id"), "1\n");
    assert_eq!(attribute("date_of_manufacture"), "2018/05/07\n");
    assert_eq!(attribute("product_id"), "S3706B\n");
    assert_eq!(attribute("firmware_id"), format!("{}\n", 0x223344));
    assert_eq!(attribute("package_id"), "1234.5678\n");

    // Two fingers, one in the last slot.
    let nothing = [0; 8];
    let first = [1, 0x2c, 0x01, 0xd0, 0x07, 60, 5, 4];
    let second = [1, 10, 0, 20, 0, 50, 3, 6];
    machine.chip().touch([first, nothing, second]);
    assert!(irq::fake::raise(IRQ));
    let got = frame();
    let id = got[0].2;
    assert_eq!(
        got,
        [
            abs(ABS_MT_TRACKING_ID, id),
            abs(ABS_MT_POSITION_X, 300),
            abs(ABS_MT_POSITION_Y, 2000),
            abs(ABS_MT_ORIENTATION, 1),
            abs(ABS_MT_PRESSURE, 60),
            abs(ABS_MT_TOUCH_MAJOR, 5),
            abs(ABS_MT_TOUCH_MINOR, 4),
            abs(ABS_MT_SLOT, 2),
            abs(ABS_MT_TRACKING_ID, id + 1),
            abs(ABS_MT_POSITION_X, 10),
            abs(ABS_MT_POSITION_Y, 20),
            abs(ABS_MT_PRESSURE, 50),
            abs(ABS_MT_TOUCH_MAJOR, 6),
            abs(ABS_MT_TOUCH_MINOR, 3),
            (EV_KEY, BTN_TOUCH, 1),
            abs(ABS_X, 300),
            abs(ABS_Y, 2000),
            abs(ABS_PRESSURE, 60),
            SYN,
        ]
    );

    // The first becomes a palm where it is, the second goes.
    let mut palm = first;
    palm[0] = 3;
    machine.chip().touch([palm, nothing, nothing]);
    assert!(irq::fake::raise(IRQ));
    assert_eq!(
        frame(),
        [
            abs(ABS_MT_SLOT, 0),
            abs(ABS_MT_TOOL_TYPE, input::mt::MT_TOOL_PALM),
            abs(ABS_MT_SLOT, 2),
            abs(ABS_MT_TRACKING_ID, -1),
            SYN,
        ]
    );
    // A kind nobody knows is nothing.
    palm[0] = 9;
    machine.chip().touch([palm, nothing, nothing]);
    assert!(irq::fake::raise(IRQ));
    assert_eq!(
        frame(),
        [
            abs(ABS_MT_SLOT, 0),
            abs(ABS_MT_TRACKING_ID, -1),
            (EV_KEY, BTN_TOUCH, 0),
            abs(ABS_PRESSURE, 0),
            SYN,
        ]
    );
    // The source of motion is off: what else changed is not looked at.
    machine.chip().touch([first, nothing, nothing]);
    machine.chip().set(F01_DATA + 1, &[1 << 3]);
    assert!(irq::fake::raise(IRQ));
    assert!(RECORDER.0.lock().is_empty());
    // An interrupt without a source says nothing.
    assert!(irq::fake::raise(IRQ));
    assert!(RECORDER.0.lock().is_empty());

    machine.unplug();
    let directory = sysfs::create_dir_all("bus/rmi4/devices").unwrap();
    let mut index = 0;
    while let Some(entry) = directory.read_dir(index).unwrap() {
        assert!(!entry.name.starts_with("rmi4-"), "{}", entry.name);
        index += 1;
    }
}

#[test]
fn a_chip_that_reset_itself_is_configured_again() {
    let _serial = serial();
    let machine = Machine::new(Chip::new(), |_| {});
    {
        let mut chip = machine.chip();
        chip.reset();
        // With F34's source off this time, which is its own business.
        chip.set(F01_CONTROL + 1, &[F01_IRQ]);
    }
    assert!(irq::fake::raise(IRQ));
    {
        let chip = machine.chip();
        assert_eq!(chip.resets, 1, "the driver did not reset it");
        assert_eq!(chip.get(F01_CONTROL), [0x80]);
        assert_eq!(chip.get(F01_CONTROL + 1), [F01_IRQ | TOUCH_IRQ]);
        assert_eq!(chip.get(F01_CONTROL + 2), [5]);
    }
    // It works as before.
    machine
        .chip()
        .touch([[1, 1, 0, 2, 0, 3, 4, 5], [0; 8], [0; 8]]);
    assert!(irq::fake::raise(IRQ));
    assert!(frame().contains(&abs(ABS_MT_POSITION_X, 1)));
    machine.unplug();
}

#[test]
fn a_touch_during_the_probe_is_not_lost() {
    let _serial = serial();
    let mut chip = Chip::new();
    // A finger is there as soon as touches are reported, and the line
    // falls before anyone may listen to it.
    chip.touching = Some([[1, 7, 0, 8, 0, 9, 1, 1], [0; 8], [0; 8]]);
    let machine = Machine::new(chip, |_| {});
    assert!(frame().contains(&abs(ABS_MT_POSITION_X, 7)));
    machine.unplug();
}

#[test]
fn a_sensor_can_be_mounted_any_way() {
    let _serial = serial();
    let machine = Machine::new(Chip::new(), |node| {
        node.flag("touchscreen-inverted-x");
        node.flag("touchscreen-swapped-x-y");
        node.cells("syna,clip-y-low", &[100]);
    });
    let input = rmi_input().unwrap();
    // The axes change places, with their resolutions.
    assert_eq!(input.abs_info(ABS_MT_POSITION_X).unwrap().maximum, 2279);
    assert_eq!(input.abs_info(ABS_MT_POSITION_Y).unwrap().maximum, 1079);
    // (1000, 2000) is (79, 2000) from the other side, then swapped, then
    // y is raised to 100.
    machine
        .chip()
        .touch([[1, 0xe8, 3, 0xd0, 7, 9, 1, 2], [0; 8], [0; 8]]);
    assert!(irq::fake::raise(IRQ));
    let got = frame();
    assert!(got.contains(&abs(ABS_MT_POSITION_X, 2000)));
    assert!(got.contains(&abs(ABS_MT_POSITION_Y, 100)));
    assert!(got.contains(&abs(ABS_MT_ORIENTATION, 1)));
    // Beyond the end is the end: 0 from the other side, so 100 again.
    machine
        .chip()
        .touch([[1, 0xff, 0xff, 0xd1, 7, 9, 1, 2], [0; 8], [0; 8]]);
    assert!(irq::fake::raise(IRQ));
    assert_eq!(
        frame(),
        [abs(ABS_MT_POSITION_X, 2001), abs(ABS_X, 2001), SYN]
    );
    machine.unplug();
}

#[test]
fn a_chip_that_lies_or_is_gone_does_no_harm() {
    let _serial = serial();
    // Nobody answers.
    let mut chip = Chip::new();
    chip.gone = true;
    let machine = Machine::new(chip, |_| {});
    assert_eq!(machine.driver(), None);
    machine.unplug();

    // Descriptors that end too early, or claim too much: no touches, but
    // the chip itself runs.
    let broken: [&dyn Fn(&mut Chip); 5] = [
        &|chip| chip.set(F12_QUERY, &[0]),
        &|chip| chip.set(F12_QUERY + 4, &[200]),
        &|chip| chip.set(F12_QUERY + 5, &[0, 0]),
        // Sensor tuning of 200 bytes.
        &|chip| chip.describe(F12_QUERY + 4, &[(8, &[200, 0x0f])]),
        // Data 1 with 4 GiB.
        &|chip| chip.describe(F12_QUERY + 7, &[(1, &[0, 0, 0, 0xff, 0xff, 0xff, 0xff, 1])]),
    ];
    for (index, spoil) in broken.iter().enumerate() {
        let mut chip = Chip::new();
        spoil(&mut chip);
        let machine = Machine::new(chip, |_| {});
        assert_eq!(machine.driver(), Some("rmi4_i2c"), "case {index}");
        let input = rmi_input().unwrap();
        assert!(input.abs_info(ABS_MT_SLOT).is_none(), "case {index}");
        machine.chip().set(F01_DATA + 1, &[0xff]);
        assert!(irq::fake::raise(IRQ));
        machine.unplug();
    }

    // More fingers than the packet has bytes for: the rest are ignored.
    let mut chip = Chip::new();
    chip.describe(F12_QUERY + 7, &[(1, &[12, 0x7f])]);
    let machine = Machine::new(chip, |_| {});
    machine
        .chip()
        .touch([[1, 1, 0, 2, 0, 3, 4, 5], [1; 8], [1; 8]]);
    assert!(irq::fake::raise(IRQ));
    let got = frame();
    assert_eq!(
        got.iter()
            .filter(|value| value.1 == ABS_MT_TRACKING_ID)
            .count(),
        1
    );
    // It goes while it runs: the interrupt changes nothing.
    machine.chip().gone = true;
    assert!(irq::fake::raise(IRQ));
    assert!(RECORDER.0.lock().is_empty());
    machine.unplug();
}

#[test]
fn register_descriptions_have_sizes_and_maps_of_any_length() {
    use super::driver::parse_item;
    // Parts 0, 7 and 13, then the next register's first byte.
    let mut bytes: &[u8] = &[14, 0x81, 0x41, 0xee];
    let item = parse_item(8, &mut bytes).unwrap();
    assert_eq!((item.register, item.size, item.subpackets()), (8, 14, 3));
    let parts: Vec<u16> = (0..20).filter(|&part| item.has_subpacket(part)).collect();
    assert_eq!(parts, [0, 7, 13]);
    assert_eq!(bytes, [0xee]);
    // A size of two bytes, and of four.
    let size = |mut bytes: &[u8]| parse_item(0, &mut bytes).map(|item| item.size);
    assert_eq!(size(&[0, 0x34, 0x12, 1]), Ok(0x1234));
    assert_eq!(size(&[0, 0, 0, 4, 3, 2, 1, 1]), Ok(0x0102_0304));
    // Ends early, or has a map without end.
    for short in [&[][..], &[0, 1], &[0, 0, 0, 1], &[5], &[5, 0x80]] {
        assert_eq!(size(short), Err(EIO), "{short:?}");
    }
    let mut endless = [0xff; 60];
    endless[0] = 1;
    assert_eq!(size(&endless), Err(EIO));
}

/// A machine whose chip is a replacement.
fn replaced(spoil: impl FnOnce(&mut Replacement)) -> Machine {
    let mut chip = Chip::new();
    let mut replacement = Replacement::new();
    spoil(&mut replacement);
    chip.replacement = Some(replacement);
    Machine::new(chip, |_| {})
}

#[test]
fn a_replacement_chip_is_read_as_the_phones_driver_reads_it() {
    let _serial = serial();
    let machine = replaced(|_| {});
    assert_eq!(machine.driver(), Some("rmi4_i2c"));
    let input = rmi_input().unwrap();
    assert_eq!(input.name(), c"Synaptics S3706B");
    assert_eq!(attribute("product_id"), "S3706B\n");
    let x = input.abs_info(ABS_MT_POSITION_X).unwrap();
    assert_eq!((x.minimum, x.maximum, x.resolution), (0, 1079, 15));
    let y = input.abs_info(ABS_MT_POSITION_Y).unwrap();
    assert_eq!((y.minimum, y.maximum, y.resolution), (0, 2279, 15));
    assert_eq!(input.abs_info(ABS_MT_SLOT).unwrap().maximum, 9);
    // What is there before the first touch is no touch. No reset, no
    // write but to the two registers, no address the chip does not know.
    assert!(RECORDER.0.lock().is_empty());
    let settled = |machine: &Machine| {
        let mut chip = machine.chip();
        assert_eq!(chip.resets, 0);
        for (address, bytes) in core::mem::take(&mut chip.writes) {
            assert!(
                matches!((address, &bytes[..]), (0x0d, [0x80]) | (0x0e, [0x7f])),
                "{bytes:x?} written to {address:#x}"
            );
        }
        assert_eq!(chip.replacement.as_ref().unwrap().strays, [] as [u16; 0]);
    };
    assert!(machine.chip().writes.len() >= 2);
    settled(&machine);

    let touch = |there: u16, objects: &[[u8; 8]]| {
        let mut chip = machine.chip();
        chip.replacement.as_mut().unwrap().touch(there, objects);
        drop(chip);
        assert!(irq::fake::raise(IRQ));
    };
    // The first packet of the recording.
    let first = [0x01, 0xd3, 0x02, 0xd8, 0x06, 0x13, 0x02, 0x03];
    touch(1, &[first]);
    let got = frame();
    let id = got[0].2;
    assert_eq!(
        got,
        [
            abs(ABS_MT_TRACKING_ID, id),
            abs(ABS_MT_POSITION_X, 0x2d3),
            abs(ABS_MT_POSITION_Y, 0x6d8),
            abs(ABS_MT_PRESSURE, 0x13),
            abs(ABS_MT_TOUCH_MAJOR, 3),
            abs(ABS_MT_TOUCH_MINOR, 2),
            (EV_KEY, BTN_TOUCH, 1),
            abs(ABS_X, 0x2d3),
            abs(ABS_Y, 0x6d8),
            abs(ABS_PRESSURE, 0x13),
            SYN,
        ]
    );
    // A second finger in the third place; then the first goes, whatever
    // its bytes still say; then all.
    let third = [1, 10, 0, 20, 0, 50, 3, 6];
    touch(0b101, &[first, [0; 8], third]);
    let got = frame();
    assert_eq!(got[0], abs(ABS_MT_SLOT, 2));
    assert_eq!(got[1], abs(ABS_MT_TRACKING_ID, id + 1));
    assert!(got.contains(&abs(ABS_MT_POSITION_Y, 20)));
    touch(0b100, &[first, [0; 8], third]);
    let got = frame();
    assert_eq!(got[..2], [abs(ABS_MT_SLOT, 0), abs(ABS_MT_TRACKING_ID, -1)]);
    touch(0, &[]);
    let got = frame();
    assert_eq!(
        got[..3],
        [
            abs(ABS_MT_SLOT, 2),
            abs(ABS_MT_TRACKING_ID, -1),
            (EV_KEY, BTN_TOUCH, 0),
        ]
    );
    // More fingers than there can be, or another source: nothing.
    touch(1 << 10, &[first; 11]);
    assert!(RECORDER.0.lock().is_empty());
    // New packets come while one is being read, as on a busy phone: the
    // last one counts. A chip that never lets one be read is given up.
    let late = |packets: usize| {
        let mut chip = machine.chip();
        let replacement = chip.replacement.as_mut().unwrap();
        replacement.touch(1, &[first]);
        replacement.next = alloc::vec![replacement.packet.clone(); packets];
        replacement.touch(0, &[]);
        drop(chip);
        assert!(irq::fake::raise(IRQ));
        machine.chip().replacement.as_mut().unwrap().next.clear();
    };
    late(3);
    assert!(RECORDER.0.lock().is_empty());
    late(2);
    assert!(frame().contains(&(EV_KEY, BTN_TOUCH, 1)));
    touch(0, &[]);
    frame();
    let source = |status: u8, irqs: u8| {
        let mut chip = machine.chip();
        let replacement = chip.replacement.as_mut().unwrap();
        replacement.touch(1, &[first]);
        replacement.packet[..2].copy_from_slice(&[status, irqs]);
        drop(chip);
        assert!(irq::fake::raise(IRQ));
        assert!(RECORDER.0.lock().is_empty());
    };
    source(0, 0x40);
    settled(&machine);
    // It has started again: it is set up again.
    machine.chip().writes.clear();
    source(0x80, TOUCH_IRQ);
    assert_eq!(machine.chip().writes.len(), 2);
    settled(&machine);
    machine.unplug();
}

#[test]
fn a_replacement_for_something_else_is_left_alone() {
    let _serial = serial();
    let broken: [&dyn Fn(&mut Replacement); 2] = [
        &|chip| drop(chip.known.insert(0x36, b"S3508\0".to_vec())),
        &|chip| drop(chip.known.insert(0x13, alloc::vec![0; 6])),
    ];
    for (index, spoil) in broken.iter().enumerate() {
        let machine = replaced(|chip| spoil(chip));
        assert_eq!(machine.driver(), None, "case {index}");
        machine.unplug();
    }
}
