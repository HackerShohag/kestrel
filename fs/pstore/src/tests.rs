// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the persistent log, in simulated memory that stays while
//! the driver comes and goes, as it does over a restart.

use std::string::String;
use std::sync::{Arc, Mutex};
use std::vec::Vec;

use kernel::device::Core;
use kernel::io::fake::{self, Region};
use kernel::io::mem::DevresIoMem;
use kernel::of;
use kernel::platform::{self, Adapter, Bus};
use kernel::prelude::*;
use kernel::testing::FdtBuilder;

use crate::ram::{CONSOLE, Ramoops, old_console};
use crate::ram_core::{OldLog, PersistentRamZone};

/// Held by each test: the simulated memory is global.
static SERIAL: Mutex<()> = Mutex::new(());
static MAPPED: Mutex<Option<Arc<DevresIoMem>>> = Mutex::new(None);

/// A driver that does nothing but map its memory.
struct Mapper;

kernel::of_device_table!(MAPPER, (), [(of::DeviceId::new(c"test,ram"), ())]);

impl platform::Driver for Mapper {
    type IdInfo = ();
    type Data<'bound> = ();
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&MAPPER);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<(), Error> + 'bound {
        let memory = pdev.io_request_by_index(0).ok_or(EINVAL)?.iomap_wc()?;
        *MAPPED.lock().unwrap() = Some(Arc::new(memory.into_devres()?));
        Ok(())
    }
}

static MAPPER_DRIVER: Adapter<Mapper> = Adapter::new("test-ram");

fn node(compatible: &str, start: u32, len: u32, sizes: &[(&str, u32)]) -> FdtBuilder {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[1]);
    tree.begin("reserved-memory");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[1]);
    tree.flag("ranges");
    tree.begin(&std::format!("ramoops@{start:x}"));
    tree.strings("compatible", &[compatible]);
    tree.cells("reg", &[start, len]);
    for (name, size) in sizes {
        tree.cells(name, &[*size]);
    }
    tree.end();
    tree.end();
    tree.end();
    tree
}

/// Run `each` boot after boot on the same memory: it gets the zone and what
/// it held.
struct Machine {
    region: Arc<Region>,
    start: u32,
}

impl Machine {
    fn new(start: u32) -> Machine {
        Machine {
            region: fake::add(start as usize, 0x2000),
            start,
        }
    }

    fn boot<R>(&self, len: usize, run: impl FnOnce(PersistentRamZone, Option<OldLog>) -> R) -> R {
        let bus: &'static Bus = std::boxed::Box::leak(std::boxed::Box::new(Bus::new()));
        bus.register(&MAPPER_DRIVER);
        assert_eq!(
            bus.populate(node("test,ram", self.start, 0x2000, &[]).finish()),
            1
        );
        let memory = MAPPED.lock().unwrap().take().expect("the driver bound");
        let (zone, old) = PersistentRamZone::new(memory, 0x800, len, 0, 16).unwrap();
        let result = run(zone, old);
        let name = std::format!("{:x}.ramoops", self.start);
        let name = std::ffi::CString::new(name).unwrap();
        assert!(bus.unbind(&name));
        result
    }
}

fn text(old: &Option<OldLog>) -> &str {
    core::str::from_utf8(&old.as_ref().expect("a log").text).unwrap()
}

#[test]
fn a_boot_reads_what_the_one_before_wrote() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let machine = Machine::new(0x10_0000);
    // Whatever the memory held at power on is no log.
    for at in 0..0x2000 {
        machine.region.set(at, 1, (at * 31 % 251) as u64);
    }
    machine.boot(0x1000, |zone, old| {
        assert!(old.is_none());
        zone.write(b"hello, ");
        zone.write(b"");
        zone.write(b"world\n");
    });
    machine.boot(0x1000, |_, old| {
        assert_eq!(text(&old), "hello, world\n");
        let old = old.unwrap();
        assert_eq!((old.corrected_bytes, old.bad_blocks), (0, 0));
    });
    // Linux's layout: the signature, where the next byte goes, the size.
    machine.boot(0x1000, |zone, old| {
        assert!(old.is_none(), "a log is read once");
        zone.write(b"abc");
        assert_eq!(machine.region.get(0x800, 4), 0x4347_4244);
        assert_eq!(machine.region.get(0x804, 4), 3);
        assert_eq!(machine.region.get(0x808, 4), 3);
        assert_eq!(
            machine.region.get(0x80c, 3),
            u64::from(u32::from_le_bytes(*b"abc\0"))
        );
        // 4096 - 12 bytes hold 28 blocks and the header's parity:
        // DIV_ROUND_UP(4084 - 16, 144) = 29 of them, (29 + 1) * 16 = 480.
        assert_eq!(zone.buffer_size(), 4084 - 480);
    });
    // Nothing outside the zone was touched.
    for at in Iterator::chain(0..0x800, 0x1800..0x2000) {
        assert_eq!(machine.region.get(at, 1), (at * 31 % 251) as u64);
    }
}

#[test]
fn a_full_log_keeps_its_end() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let machine = Machine::new(0x20_0000);
    let mut all = String::new();
    machine.boot(0x1000, |zone, _| {
        for line in 0..1000 {
            let line = std::format!("line {line}\n");
            zone.write(line.as_bytes());
            all.push_str(&line);
        }
    });
    let size = machine.boot(0x1000, |zone, old| {
        let old = old.unwrap();
        assert_eq!((old.corrected_bytes, old.bad_blocks), (0, 0));
        assert_eq!(old.text, all.as_bytes()[all.len() - zone.buffer_size()..]);
        // One write longer than the zone.
        zone.write(all.as_bytes());
        zone.buffer_size()
    });
    machine.boot(0x1000, |_, old| {
        assert_eq!(old.unwrap().text, all.as_bytes()[all.len() - size..]);
    });
}

#[test]
fn bits_that_fell_over_are_repaired_or_counted() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let machine = Machine::new(0x30_0000);
    let line = "The quick brown fox jumps over the lazy dog. ".repeat(10);
    let flip = |at: usize| {
        let byte = machine.region.get(0x800 + at, 1);
        machine.region.set(0x800 + at, 1, byte ^ 0x10);
    };
    machine.boot(0x1000, |zone, _| zone.write(line.as_bytes()));
    // Two in the header, five in the first block, eight in the second.
    for at in [1, 9, 12, 40, 41, 42, 139] {
        flip(at);
    }
    (0..8).for_each(|n| flip(12 + 128 + n * 16));
    machine.boot(0x1000, |zone, old| {
        let old = old.unwrap();
        assert_eq!(old.text, line.as_bytes());
        assert_eq!((old.corrected_bytes, old.bad_blocks), (15, 0));
        zone.write(line.as_bytes());
    });
    // Too many: the rest of the log is still there.
    (0..20).for_each(|n| flip(12 + 128 + n * 6));
    machine.boot(0x1000, |_, old| {
        let old = old.unwrap();
        assert_eq!((old.text.len(), old.bad_blocks), (line.len(), 1));
        assert_eq!(old.text[..128], line.as_bytes()[..128]);
        assert_eq!(old.text[256..], line.as_bytes()[256..]);
    });
}

/// The driver on the OnePlus 6's node, with smaller zones: the console's
/// follows the dumps, and the log appears in `/sys/fs/pstore`.
#[test]
fn the_driver_finds_the_consoles_zone() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let region = fake::add(0x40_0000, 0x10000);
    // Of 64 KiB the console, the trace and the messages take 28, so 9
    // dumps of 4 fit: the console is at 36 KiB. Its log, without parity.
    let log: Vec<u8> = b"panicked at the disco".to_vec();
    region.set(0x9000, 4, 0x4347_4244);
    region.set(0x9004, 4, log.len() as u64);
    region.set(0x9008, 4, log.len() as u64);
    for (at, &byte) in log.iter().enumerate() {
        region.set(0x900c + at, 1, u64::from(byte));
    }
    let sizes = [
        ("record-size", 0x1000),
        ("console-size", 0x1000),
        // Rounded down to 8 KiB.
        ("ftrace-size", 0x2800),
        ("pmsg-size", 0x4000),
    ];
    let bus: &'static Bus = std::boxed::Box::leak(std::boxed::Box::new(Bus::new()));
    static RAMOOPS: Adapter<Ramoops> = Adapter::new("ramoops");
    bus.register(&RAMOOPS);
    assert_eq!(
        bus.populate(node("ramoops", 0x40_0000, 0x10000, &sizes).finish()),
        1
    );
    assert_eq!(old_console().expect("the log").text, log);
    assert_eq!(
        kernel::sysfs::read("fs/pstore/console-ramoops-0").unwrap(),
        "panicked at the disco\nECC: No errors detected\n"
    );
    let console = CONSOLE.get().expect("the console's zone");
    console.0.write(b"next");
    assert_eq!(
        region.get(0x900c, 4),
        u64::from(u32::from_le_bytes(*b"next"))
    );
    assert_eq!(region.get(0x9008, 4), 4);
}
