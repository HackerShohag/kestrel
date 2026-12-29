// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the I2C core: a controller's chips become clients,
//! numbered by the device tree's aliases; drivers match them by
//! `compatible` or by type; transfers and SMBus emulation put the right
//! messages on the wire; removing the controller removes its clients.

use core::sync::atomic::{AtomicU32, Ordering};

use rust_alloc::collections::BTreeMap;
use rust_alloc::string::String;
use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use super::*;
use crate::device::Core;
use crate::error::{ENXIO, Error};
use crate::init::PinInit;
use crate::platform;
use crate::sync::SpinLock;
use crate::testing::FdtBuilder;

/// A chip with 256 byte registers and a register pointer, as most I2C
/// chips (EEPROMs, sensors): a write sets the pointer from its first
/// byte and writes the rest from there; a read reads on from the
/// pointer.
#[derive(Default)]
struct Chip {
    registers: BTreeMap<u8, u8>,
    pointer: u8,
}

/// A controller with chips at some addresses, recording the messages.
struct FakeBus {
    chips: SpinLock<BTreeMap<u16, Chip>>,
    log: SpinLock<Vec<String>>,
    functionality: u32,
}

impl FakeBus {
    fn new(functionality: u32) -> FakeBus {
        FakeBus {
            chips: SpinLock::__new(BTreeMap::new()),
            log: SpinLock::__new(Vec::new()),
            functionality,
        }
    }
}

impl Algorithm for FakeBus {
    fn xfer(&self, msgs: &mut [I2cMsg<'_>]) -> Result<usize> {
        let mut chips = self.chips.lock();
        for (done, msg) in msgs.iter_mut().enumerate() {
            let Some(chip) = chips.get_mut(&msg.addr) else {
                self.log.lock().push(format!("{msg:?}"));
                // Nobody acknowledged: as a controller reports it.
                return if done == 0 { Err(ENXIO) } else { Ok(done) };
            };
            if msg.flags & I2C_M_RD != 0 {
                for byte in msg.data_mut() {
                    *byte = *chip.registers.get(&chip.pointer).unwrap_or(&0);
                    chip.pointer = chip.pointer.wrapping_add(1);
                }
            } else if let [pointer, data @ ..] = msg.data() {
                chip.pointer = *pointer;
                for &byte in data {
                    chip.registers.insert(chip.pointer, byte);
                    chip.pointer = chip.pointer.wrapping_add(1);
                }
            }
            self.log.lock().push(format!("{msg:?}"));
        }
        Ok(msgs.len())
    }

    fn functionality(&self) -> u32 {
        self.functionality
    }
}

/// The buses the controllers get, by their `reg`.
/// Held by the tests that look at the numbers adapters get, which are the
/// same for all: another's adapter could have the one the aliases name.
static NUMBERS: std::sync::Mutex<()> = std::sync::Mutex::new(());

static FAKES: SpinLock<BTreeMap<u32, Arc<FakeBus>>> = SpinLock::__new(BTreeMap::new());

/// The controller's platform driver.
struct Controller;

crate::of_device_table!(CTRL_TABLE, (), [(of::DeviceId::new(c"test,i2c-ctrl"), ())]);

impl platform::Driver for Controller {
    type IdInfo = ();
    type Data<'bound> = AdapterRegistration;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&CTRL_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<AdapterRegistration, Error> + 'bound {
        let at = pdev.resource_by_index(0).ok_or(ENODEV)?.start() as u32;
        let algo = FAKES.lock().get(&at).cloned().ok_or(ENODEV)?;
        AdapterRegistration::add(pdev.as_ref(), c"Fake I2C", algo)
    }
}

static CONTROLLER: platform::Adapter<Controller> = platform::Adapter::new("test-i2c-ctrl");

/// What the EEPROM driver read at probe, plus one.
static EEPROM_ID: AtomicU32 = AtomicU32::new(0);
/// Its interrupt, as the GIC numbers it.
static EEPROM_IRQ: AtomicU32 = AtomicU32::new(0);
/// The information the type-matched driver was probed with.
static TOUCH_INFO: AtomicU32 = AtomicU32::new(0);

/// A driver matched by `compatible`: reads a register at probe.
struct Eeprom;

crate::of_device_table!(EEPROM_OF, u32, [(of::DeviceId::new(c"test,eeprom"), 1)]);

impl Driver for Eeprom {
    type IdInfo = u32;
    type Data<'bound> = ();
    const OF_ID_TABLE: Option<of::IdTable<u32>> = Some(&EEPROM_OF);

    fn probe<'bound>(
        client: &'bound I2cClient<Core<'_>>,
        info: Option<&'bound u32>,
    ) -> impl PinInit<(), Error> + 'bound {
        assert_eq!(info, Some(&1));
        let id = client.smbus_read_byte_data(0x00)?;
        EEPROM_ID.store(u32::from(id) + 1, Ordering::Release);
        EEPROM_IRQ.store(client.irq()?.irq(), Ordering::Release);
        Ok(())
    }
}

static EEPROM: Adapter<Eeprom> = Adapter::new("test-eeprom");

/// A driver with only an I2C table: matched by the client's type, the
/// part of `compatible` after the vendor.
struct Touch;

crate::i2c_device_table!(TOUCH_I2C, u32, [(DeviceId::new(c"chipx"), 42)]);

impl Driver for Touch {
    type IdInfo = u32;
    type Data<'bound> = ();
    const I2C_ID_TABLE: Option<IdTable<u32>> = Some(&TOUCH_I2C);

    fn probe<'bound>(
        client: &'bound I2cClient<Core<'_>>,
        info: Option<&'bound u32>,
    ) -> impl PinInit<(), Error> + 'bound {
        assert_eq!(client.kind(), c"chipx");
        // Its controller has no driver yet: the probe would be deferred.
        assert_eq!(client.irq().err(), Some(EPROBE_DEFER));
        TOUCH_INFO.store(*info.ok_or(EINVAL)?, Ordering::Release);
        Ok(())
    }
}

static TOUCH: Adapter<Touch> = Adapter::new("test-touch");

/// Two controllers: one named by the alias `i2c7`, one without an alias.
fn tree() -> kestrel_core::fdt::Fdt<'static> {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[1]);
    tree.begin("aliases");
    tree.strings("i2c7", &["/i2c@71000"]);
    tree.strings("serial0", &["/i2c@72000"]);
    tree.end();
    tree.begin("intc@17a00000");
    tree.strings("compatible", &["arm,gic-v3"]);
    tree.cells("#interrupt-cells", &[3]);
    tree.flag("interrupt-controller");
    tree.cells("phandle", &[1]);
    tree.end();
    tree.begin("gpio@3400000");
    tree.strings("compatible", &["test,no-driver"]);
    tree.cells("#interrupt-cells", &[2]);
    tree.flag("interrupt-controller");
    tree.cells("phandle", &[2]);
    tree.end();
    tree.begin("i2c@71000");
    tree.strings("compatible", &["test,i2c-ctrl"]);
    tree.cells("reg", &[0x71000, 0x1000]);
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[0]);
    tree.begin("eeprom@50");
    tree.strings("compatible", &["test,eeprom"]);
    tree.cells("reg", &[0x50]);
    // The one called "irq" is the chip's, wherever it stands.
    tree.cells("interrupts-extended", &[1, 0, 70, 1, 1, 0, 71, 1]);
    tree.strings("interrupt-names", &["alert", "irq"]);
    tree.end();
    tree.begin("touch@20");
    tree.strings("compatible", &["vendor,chipx", "vendor,chip"]);
    tree.cells("reg", &[0x20]);
    tree.cells("interrupts-extended", &[2, 125, 2]);
    tree.end();
    // No compatible: Linux's "modalias failure", no client.
    tree.begin("dai@5");
    tree.cells("reg", &[5]);
    tree.end();
    tree.begin("off@30");
    tree.strings("compatible", &["test,eeprom"]);
    tree.cells("reg", &[0x30]);
    tree.strings("status", &["disabled"]);
    tree.end();
    tree.begin("wide@123");
    tree.strings("compatible", &["test,wide"]);
    tree.cells("reg", &[0x8000_0123]);
    tree.end();
    tree.begin("bad@80");
    tree.strings("compatible", &["test,bad"]);
    tree.cells("reg", &[0x80]);
    tree.end();
    tree.end();
    tree.begin("i2c@72000");
    tree.strings("compatible", &["test,i2c-ctrl"]);
    tree.cells("reg", &[0x72000, 0x1000]);
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[0]);
    tree.end();
    tree.end();
    tree.finish()
}

fn client_names() -> Vec<(String, Option<&'static str>)> {
    BUS.devices()
        .into_iter()
        .map(|(name, _, driver)| (String::from(name.to_str().unwrap()), driver))
        .filter(|(name, _)| name.starts_with("7-") || name.starts_with("8-"))
        .collect()
}

#[test]
fn chips_become_clients_and_talk_through_the_adapter() {
    let _numbers = NUMBERS.lock().unwrap_or_else(|broken| broken.into_inner());
    let eeprom = FakeBus::new(I2C_FUNC_I2C | I2C_FUNC_SMBUS_EMUL);
    {
        let mut chips = eeprom.chips.lock();
        let mut chip = Chip::default();
        chip.registers.insert(0x00, 0x5a);
        chips.insert(0x50, chip);
        chips.insert(0x20, Chip::default());
    }
    let eeprom = Arc::new(eeprom);
    FAKES.lock().insert(0x71000, eeprom.clone());
    FAKES
        .lock()
        .insert(0x72000, Arc::new(FakeBus::new(I2C_FUNC_I2C)));

    BUS.register(&EEPROM);
    BUS.register(&TOUCH);
    let platform: &'static platform::Bus = Box::leak(Box::new(platform::Bus::new()));
    platform.register(&CONTROLLER);
    platform.populate(tree());

    // Numbered 7 by its alias, and 8: the first above every alias.
    let first = I2cAdapter::get(7).unwrap();
    assert_eq!(first.name(), c"Fake I2C");
    assert_eq!(I2cAdapter::get(8).unwrap().index(), 8);

    // The enabled chips with a compatible and a valid address; the ten
    // bit one named as Linux names it.
    assert_eq!(
        client_names(),
        [
            (String::from("7-0050"), Some("test-eeprom")),
            (String::from("7-0020"), Some("test-touch")),
            (String::from("7-a123"), None),
        ]
    );
    assert_eq!(EEPROM_ID.load(Ordering::Acquire), 0x5a + 1);
    assert_eq!(EEPROM_IRQ.load(Ordering::Acquire), 71 + 32);
    assert_eq!(TOUCH_INFO.load(Ordering::Acquire), 42);
    // What /dev/i2c-N leaves alone: chips with a driver bound, not those
    // without one or with none there.
    assert!(first.client_busy(0x50) && first.client_busy(0x20));
    assert!(!first.client_busy(0x123) && !first.client_busy(0x51));
    assert!(!I2cAdapter::get(8).unwrap().client_busy(0x50));
    let log = crate::print::take_log();
    assert!(
        log.iter()
            .any(|line| line.contains("i2c-7: of_i2c: modalias failure on /i2c@71000/dai@5"))
    );
    assert!(
        log.iter()
            .any(|line| line.contains("of_i2c: failure registering (EINVAL) on /i2c@71000/bad@80"))
    );

    // The register read at probe: the pointer written, then one byte
    // read, in one transaction.
    assert_eq!(
        &eeprom.log.lock()[..2],
        [
            "I2cMsg { addr: 0x50, flags: 0x0, data: [00] }",
            "I2cMsg { addr: 0x50, flags: 0x1, data: [5a] }",
        ]
    );
    eeprom.log.lock().clear();

    // SMBus transactions through the emulation.
    let client = ClientFamily::make::<Normal>(BUS.base(c"7-0050").unwrap());
    client.smbus_write_word_data(0x10, 0xbeef).unwrap();
    assert_eq!(client.smbus_read_word_data(0x10), Ok(0xbeef));
    client.smbus_write_i2c_block_data(0x20, &[1, 2, 3]).unwrap();
    let mut block = [0; 3];
    assert_eq!(client.smbus_read_i2c_block_data(0x20, &mut block), Ok(3));
    assert_eq!(block, [1, 2, 3]);
    client.smbus_write_block_data(0x30, &[9, 8]).unwrap();
    assert_eq!(client.smbus_read_byte_data(0x30), Ok(2), "the length first");
    assert_eq!(client.smbus_write_byte(0x31), Ok(()));
    assert_eq!(client.smbus_read_byte(), Ok(9));
    assert_eq!(
        &eeprom.log.lock()[..3],
        [
            "I2cMsg { addr: 0x50, flags: 0x0, data: [10, ef, be] }",
            "I2cMsg { addr: 0x50, flags: 0x0, data: [10] }",
            "I2cMsg { addr: 0x50, flags: 0x1, data: [ef, be] }",
        ]
    );
    assert_eq!(
        client.smbus_read_i2c_block_data(0, &mut [0; 33]),
        Err(EINVAL)
    );
    assert_eq!(client.smbus_write_block_data(0, &[]), Err(EINVAL));

    // Plain I2C, and a chip that does not answer.
    assert_eq!(client.master_send(&[0x40, 0x11, 0x22]), Ok(3));
    let mut two = [0; 2];
    assert_eq!(client.master_send(&[0x40]), Ok(1));
    assert_eq!(client.master_recv(&mut two), Ok(2));
    assert_eq!(two, [0x11, 0x22]);
    assert_eq!(first.master_send(0x51, 0, &[0]), Err(ENXIO));
    assert_eq!(first.transfer(&mut []), Err(EINVAL));
    let mut short = [0; 1];
    let mut lying = [I2cMsg {
        addr: 0x50,
        flags: I2C_M_RD,
        len: 4,
        buf: &mut short,
    }];
    assert_eq!(first.transfer(&mut lying), Err(EINVAL));

    // Unbinding the controller removes its clients; a reference to the
    // adapter that outlives it fails.
    assert!(platform.unbind(c"71000.i2c"));
    assert_eq!(
        client_names()
            .iter()
            .filter(|(name, _)| name.starts_with("7-"))
            .count(),
        0
    );
    assert_eq!(I2cAdapter::get(7).err(), Some(ENODEV));
    assert_eq!(first.master_send(0x50, 0, &[0]), Err(ENODEV));
    assert!(platform.unbind(c"72000.i2c"));
}

#[test]
fn packet_error_codes() {
    // CRC-8/SMBUS's check value.
    assert_eq!(smbus_pec(0, b"123456789"), 0xf4);
    assert_eq!(smbus_pec(smbus_pec(0, b"1234"), b"56789"), 0xf4);
}

#[test]
fn smbus_with_pec_appends_and_checks_it() {
    /// A chip that answers reads of register 0x01 with 0x34 0x12 and a
    /// PEC, correct or not.
    struct PecChip {
        good: bool,
        sent: SpinLock<Vec<Vec<u8>>>,
    }
    impl Algorithm for PecChip {
        fn xfer(&self, msgs: &mut [I2cMsg<'_>]) -> Result<usize> {
            for msg in msgs.iter_mut() {
                if msg.flags & I2C_M_RD != 0 {
                    let wire = [0x22 << 1, 0x01, (0x22 << 1) | 1, 0x34, 0x12];
                    let pec = smbus_pec(0, &wire) ^ u8::from(!self.good);
                    msg.data_mut().copy_from_slice(&[0x34, 0x12, pec]);
                } else {
                    self.sent.lock().push(msg.data().to_vec());
                }
            }
            Ok(msgs.len())
        }
        fn functionality(&self) -> u32 {
            I2C_FUNC_I2C | I2C_FUNC_SMBUS_EMUL
        }
    }
    for good in [true, false] {
        let chip = Arc::new(PecChip {
            good,
            sent: SpinLock::__new(Vec::new()),
        });
        let adapter = I2cAdapter::from_inner(Arc::new(AdapterInner {
            nr: -1,
            name: c"pec".to_cstring().unwrap(),
            algo: chip.clone(),
            dev: DeviceInner::new(c"i2c-pec".to_cstring().unwrap(), None),
            bus_lock: crate::sync::Mutex::__new(()),
            removed: AtomicBool::new(false),
        }));
        let mut data = I2cSmbusData::default();
        let result = adapter.smbus_xfer(
            0x22,
            I2C_CLIENT_PEC,
            I2C_SMBUS_READ,
            0x01,
            I2C_SMBUS_WORD_DATA,
            &mut data,
        );
        if good {
            assert_eq!(result, Ok(()));
            assert_eq!(data.word(), 0x1234);
        } else {
            assert_eq!(result, Err(EBADMSG));
        }
        // A write gets its PEC appended.
        data.set_byte(0x77);
        adapter
            .smbus_xfer(
                0x22,
                I2C_CLIENT_PEC,
                I2C_SMBUS_WRITE,
                0x02,
                I2C_SMBUS_BYTE_DATA,
                &mut data,
            )
            .unwrap();
        let sent = chip.sent.lock();
        let last = sent.last().unwrap();
        assert_eq!(last[..2], [0x02, 0x77]);
        assert_eq!(last[2], smbus_pec(0, &[0x22 << 1, 0x02, 0x77]));
    }
}

#[test]
fn an_adapter_may_do_smbus_itself_and_belong_to_no_device() {
    let _numbers = NUMBERS.lock().unwrap_or_else(|broken| broken.into_inner());
    /// An adapter whose SMBus reads bytes (0x5a) but not words, with or
    /// without I2C transfers.
    struct Native {
        i2c: bool,
        xfers: AtomicU32,
    }
    impl Algorithm for Native {
        fn xfer(&self, msgs: &mut [I2cMsg<'_>]) -> Result<usize> {
            assert!(self.i2c, "xfer called on an SMBus-only adapter");
            self.xfers.fetch_add(1, Ordering::Relaxed);
            Ok(msgs.len())
        }
        fn has_xfer(&self) -> bool {
            self.i2c
        }
        fn smbus_xfer(
            &self,
            _addr: u16,
            _flags: u16,
            _read_write: u8,
            _command: u8,
            size: u32,
            data: &mut I2cSmbusData,
        ) -> Option<Result> {
            Some(match size {
                I2C_SMBUS_BYTE_DATA => {
                    data.set_byte(0x5a);
                    Ok(())
                }
                _ => Err(EOPNOTSUPP),
            })
        }
        fn functionality(&self) -> u32 {
            I2C_FUNC_SMBUS_BYTE_DATA
        }
    }
    for i2c in [false, true] {
        let algo = Arc::new(Native {
            i2c,
            xfers: AtomicU32::new(0),
        });
        let registration =
            AdapterRegistration::add_without_parent(c"native", algo.clone()).unwrap();
        let adapter = registration.adapter();
        let nr = adapter.index();
        assert!(I2cAdapter::indices().contains(&nr));
        let read = |size| {
            let mut data = I2cSmbusData::default();
            adapter
                .smbus_xfer(0x50, 0, I2C_SMBUS_READ, 0x10, size, &mut data)
                .map(|()| data)
        };
        // The adapter's own SMBus, not messages.
        assert_eq!(read(I2C_SMBUS_BYTE_DATA).unwrap().byte(), 0x5a);
        assert_eq!(algo.xfers.load(Ordering::Relaxed), 0);
        // What it cannot do is emulated if it does I2C, else refused.
        if i2c {
            assert!(read(I2C_SMBUS_WORD_DATA).is_ok());
            assert_eq!(algo.xfers.load(Ordering::Relaxed), 1);
        } else {
            assert_eq!(read(I2C_SMBUS_WORD_DATA), Err(EOPNOTSUPP));
            let mut byte = [0u8; 1];
            assert_eq!(adapter.master_recv(0x50, 0, &mut byte), Err(EOPNOTSUPP));
            assert_eq!(algo.xfers.load(Ordering::Relaxed), 0);
        }
        drop(registration);
        // Gone: its number may be another test's adapter by now.
        assert_eq!(read(I2C_SMBUS_BYTE_DATA), Err(ENODEV));
    }
}

#[test]
fn adapters_registered_at_once_get_numbers_of_their_own() {
    let _numbers = NUMBERS.lock().unwrap_or_else(|broken| broken.into_inner());
    let threads: Vec<_> = (0..8)
        .map(|_| {
            std::thread::spawn(|| {
                let mut numbers = Vec::new();
                for _ in 0..25 {
                    let algo = Arc::new(FakeBus::new(I2C_FUNC_I2C));
                    let registration =
                        AdapterRegistration::add_without_parent(c"racer", algo).unwrap();
                    let nr = registration.adapter().index();
                    assert_eq!(I2cAdapter::get(nr).unwrap().name(), c"racer");
                    numbers.push(nr);
                    drop(registration);
                }
                numbers
            })
        })
        .collect();
    for thread in threads {
        assert_eq!(thread.join().unwrap().len(), 25);
    }
}
