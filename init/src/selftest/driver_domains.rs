// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests of drivers in domains of their own
//! ([`kernel::isolation::domains`]): the virtio drivers of QEMU's network
//! card and disk are made to fail in every way there is while programs use
//! their devices, and the programs must not notice. Without such a device
//! (the phone), or with `driver_domains=off`, they say so.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use core::time::Duration;

use kernel::isolation::domains;
use kestrel_blk::{BLOCK_SIZE, Disk, Operation, Request};
use kestrel_core::sync::SpinLock;
use kestrel_domain::inject::{self, Injected, Stale};
use kestrel_domain::{Domain, Policy};
use kestrel_linux::file::MemoryDevice;
use kestrel_linux::process::Exit;

use super::busybox;

/// A driver must be back after a fault within this time, the deadline that
/// ends a hang not included.
const PATIENCE: Duration = Duration::from_secs(5);

/// Restarts without a limit, and hangs that end soon.
const TEST_POLICY: Policy = Policy {
    deadline: Some(Duration::from_millis(300)),
    max_restarts: usize::MAX,
    window: Duration::from_secs(60),
};

/// Puts the usual policy back.
struct UsualPolicy;

impl Drop for UsualPolicy {
    fn drop(&mut self) {
        domains::set_policy(domains::POLICY);
    }
}

/// The driver domain of the first virtio device of PCI identifier
/// `device`.
fn domain_of(device: u16) -> Option<Arc<Domain>> {
    kernel::pci::BUS.devices().iter().find_map(|(name, _, _)| {
        let found = kernel::pci::BUS.device(name)?;
        (found.device_id() == device)
            .then(|| domains::domain(name.to_str().ok()?))
            .flatten()
    })
}

/// Make the driver in `domain` fail by `kind`, and wait until it is back.
fn fail(domain: &Arc<Domain>, kind: Injected, stale: &Stale) -> Result<(), String> {
    let (life, stale) = (domain.life(), stale.clone());
    let outcome = life.call(move || -> usize { inject::fire(kind, &stale) });
    check!(outcome.is_err(), "{:?} did not end the call", kind);
    let start = kestrel_core::time::now();
    while !life.has_ended() {
        check!(
            kestrel_core::time::now().saturating_sub(start) < PATIENCE,
            "after {:?} a call does not leave the domain",
            kind
        );
        kestrel_sched::sleep(Duration::from_millis(1));
    }
    check!(
        domains::settle(),
        "after {:?} the driver was given up",
        kind
    );
    Ok(())
}

pub fn a_network_driver_that_fails_comes_back() -> Result<(), String> {
    let Some(domain) = domain_of(0x1041) else {
        kestrel_core::kprintln!("        (no network driver in a domain; not exercised)");
        return Ok(());
    };
    let Some(server) = crate::option("selftest.http=") else {
        kestrel_core::kprintln!("        (no HTTP server; not exercised)");
        return Ok(());
    };
    if !busybox::present() {
        return Ok(());
    }
    let _usual = UsualPolicy;
    domains::set_policy(TEST_POLICY);
    let stale = Stale::new();
    let faults = domain.fault_count();
    for kind in Injected::ALL {
        fail(&domain, kind, &stale)?;
        let script = alloc::format!("wget -q -T 20 -O - http://{server}/hello; exit 3");
        let arguments: [&[u8]; 3] = [b"sh", b"-c", script.as_bytes()];
        let (exit, text) = busybox::shell(&arguments, Arc::new(MemoryDevice::null()))?;
        check!(
            exit == Exit::Code(3) && text == "hello from the host\n",
            "after {:?} the script ended with {:?} and {:?}",
            kind,
            exit,
            text
        );
    }
    check!(
        domain.fault_count() >= faults + 5,
        "only {} faults were counted",
        domain.fault_count() - faults
    );
    Ok(())
}

/// How much of the disk's test area (`xtask` leaves 1 MiB after the file
/// system) a round writes: in blocks.
const AREA: u64 = 256;
/// Where that starts.
const AREA_START: u64 = 67_108_864 / BLOCK_SIZE as u64;

/// What round `round` writes to block `block` of the area.
fn pattern(round: u32, block: u64) -> u8 {
    (round as u8).wrapping_mul(31).wrapping_add(block as u8) | 1
}

/// Write the area by `round`'s pattern, in requests of several sizes, and
/// read it back.
fn use_disk(disk: &Disk, round: u32) -> Result<(), String> {
    let error = |what: &'static str| move |error| alloc::format!("{what}: {error:?}");
    let mut pending = Vec::new();
    let mut at = 0;
    while at < AREA {
        let blocks = (1 + (at * 7) % 40).min(AREA - at);
        let data: Vec<u8> = (at..at + blocks)
            .flat_map(|block| core::iter::repeat_n(pattern(round, block), BLOCK_SIZE))
            .collect();
        let request = Request {
            operation: Operation::Write,
            block: AREA_START + at,
            data,
        };
        pending.push(disk.submit(request).map_err(error("a write"))?);
        at += blocks;
    }
    for done in pending {
        done.wait().map_err(error("a write"))?;
    }
    disk.flush().map_err(error("a flush"))?;
    let bytes = disk
        .read(AREA_START, AREA as usize)
        .map_err(error("a read"))?;
    for (block, bytes) in (0..AREA).zip(bytes.chunks(BLOCK_SIZE)) {
        let expected = pattern(round, block);
        check!(
            bytes.iter().all(|&byte| byte == expected),
            "round {}: block {} reads as {:#x}, not {:#x}",
            round,
            block,
            bytes[0],
            expected
        );
    }
    Ok(())
}

/// The disk's driver fails in every way there is while a task writes
/// and reads the disk. No request fails and no block is wrong.
pub fn a_disk_driver_that_fails_loses_nothing() -> Result<(), String> {
    let (Some(domain), Some(entry)) = (domain_of(0x1042), kestrel_blk::genhd::find("vda")) else {
        kestrel_core::kprintln!("        (no disk driver in a domain; not exercised)");
        return Ok(());
    };
    let _usual = UsualPolicy;
    domains::set_policy(TEST_POLICY);
    let stale = Stale::new();
    let disk = Arc::new(Disk::new(entry.device));
    let replayed = || -> u64 {
        kestrel_blk::shell::of(domain.id())
            .iter()
            .map(|shell| shell.replayed())
            .sum()
    };
    let before = replayed();
    let stop = Arc::new(AtomicBool::new(false));
    let rounds = Arc::new(AtomicU32::new(0));
    let failed: Arc<SpinLock<Option<String>>> = Arc::new(SpinLock::new(None));
    let user = {
        let (disk, stop, rounds, failed) =
            (disk.clone(), stop.clone(), rounds.clone(), failed.clone());
        kestrel_sched::spawn("disk user", move || {
            while !stop.load(Ordering::SeqCst) {
                let round = rounds.fetch_add(1, Ordering::SeqCst);
                if let Err(why) = use_disk(&disk, round) {
                    *failed.lock() = Some(why);
                    return;
                }
            }
        })
        .ok_or("out of memory")?
    };
    let result = (|| -> Result<(), String> {
        for turn in 0..4 {
            for kind in Injected::ALL {
                // At another moment of what the disk is doing each time.
                kestrel_sched::sleep(Duration::from_micros(1300 * (turn + 1)));
                fail(&domain, kind, &stale)?;
            }
        }
        Ok(())
    })();
    stop.store(true, Ordering::SeqCst);
    user.join();
    result?;
    if let Some(why) = failed.lock().take() {
        return Err(why);
    }
    // Whatever it was in the middle of, the driver works.
    use_disk(&disk, 1000)?;
    kestrel_core::kprintln!(
        "        (20 faults in {} rounds; {} requests done again)",
        rounds.load(Ordering::SeqCst),
        replayed() - before
    );
    Ok(())
}
