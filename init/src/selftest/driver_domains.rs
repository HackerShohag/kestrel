// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests of drivers in domains of their own
//! ([`kernel::isolation::domains`]): the drivers of QEMU's network cards
//! and disks are made to fail in every way there is while programs use
//! their devices, and the programs must not notice. Without such a device
//! (the phone), or with `driver_domains=off`, they say so.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use core::time::Duration;

use kernel::isolation::domains;
use kestrel_blk::{BLOCK_SIZE, Disk, Operation, Request, Span};
use kestrel_core::mm::pinned::PinnedPages;
use kestrel_core::mm::vm::UFrame;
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

/// Puts back the policy that was there.
struct UsualPolicy(Policy);

impl UsualPolicy {
    /// Allow what `policy` does until this is dropped.
    fn replaced_by(policy: Policy) -> UsualPolicy {
        let usual = UsualPolicy(domains::policy());
        domains::set_policy(policy);
        usual
    }
}

impl Drop for UsualPolicy {
    fn drop(&mut self) {
        #[cfg(feature = "fault-injection")]
        inject::disarm();
        domains::set_stuck(None);
        domains::set_policy(self.0);
    }
}

/// A disk whose driver has a domain: its PCI device identifier and name.
type PciDisk = (u16, &'static str);
const VIRTIO_DISK: PciDisk = (0x1042, "vda");
const NVME_DISK: PciDisk = (0x0010, "nvme0n1");

/// The driver domain of the first function of PCI device identifier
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

/// The PCI device identifiers of the network cards.
const VIRTIO_CARD: u16 = 0x1041;
const E1000E_CARD: u16 = 0x10d3;

/// The driver domain of the network card `device` and the host's HTTP
/// server as it is reached through that card; `None` after saying what is
/// missing.
fn network(device: u16) -> Result<Option<(Arc<Domain>, String)>, String> {
    let Some(domain) = domain_of(device) else {
        kestrel_core::kprintln!("        (no network driver in a domain; not exercised)");
        return Ok(None);
    };
    if !busybox::present() {
        return Ok(None);
    }
    let server = if device == E1000E_CARD {
        super::e1000e::configure()?
    } else {
        crate::option("selftest.http=").map(String::from)
    };
    let Some(server) = server else {
        kestrel_core::kprintln!("        (no HTTP server; not exercised)");
        return Ok(None);
    };
    Ok(Some((domain, server)))
}

/// Fetch the test page of the host's HTTP server.
fn fetch(server: &str) -> Result<(), String> {
    let script = alloc::format!("wget -q -T 20 -O - http://{server}/hello; exit 3");
    let arguments: [&[u8]; 3] = [b"sh", b"-c", script.as_bytes()];
    let (exit, text) = busybox::shell(&arguments, Arc::new(MemoryDevice::null()))?;
    check!(
        exit == Exit::Code(3) && text == "hello from the host\n",
        "the script ended with {:?} and {:?}",
        exit,
        text
    );
    Ok(())
}

pub fn a_network_driver_that_fails_comes_back() -> Result<(), String> {
    network_failing_comes_back(VIRTIO_CARD)
}

/// The same for the Intel card's driver.
pub fn an_e1000e_driver_that_fails_comes_back() -> Result<(), String> {
    network_failing_comes_back(E1000E_CARD)
}

fn network_failing_comes_back(device: u16) -> Result<(), String> {
    let Some((domain, server)) = network(device)? else {
        return Ok(());
    };
    let _usual = UsualPolicy::replaced_by(TEST_POLICY);
    let stale = Stale::new();
    let faults = domain.fault_count();
    for kind in Injected::ALL {
        fail(&domain, kind, &stale)?;
        fetch(&server).map_err(|why| alloc::format!("after {kind:?}: {why}"))?;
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

/// Whether the blocks of `bytes` are what `round` wrote to the area.
fn check_blocks(bytes: &[u8], round: u32) -> Result<(), String> {
    for (block, bytes) in (0..).zip(bytes.chunks(BLOCK_SIZE)) {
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

/// Read the first `area` blocks of the area, which `round` wrote, into a
/// program's pages in place, and write another pattern from there.
fn use_disk_in_place(disk: &Disk, round: u32, area: u64) -> Result<(), String> {
    if disk.max_blocks_in_place() == 0 {
        return Ok(());
    }
    let error = |what: &'static str| move |error| alloc::format!("{what} in place: {error:?}");
    let len = area as usize * BLOCK_SIZE;
    // Not from the start of a page.
    let frames = (0..=area)
        .map(|_| UFrame::alloc_zeroed())
        .collect::<Option<Vec<_>>>()
        .ok_or("out of memory")?;
    let pages = PinnedPages::new(frames, true);
    let span = Span::new(pages, 512, len).map_err(error("a span"))?;
    disk.transfer(false, AREA_START, &span)
        .map_err(error("a read"))?;
    let mut bytes = alloc::vec![0; len];
    span.read(0, &mut bytes);
    check_blocks(&bytes, round)?;
    let other = round + 100;
    for (block, bytes) in (0..).zip(bytes.chunks_mut(BLOCK_SIZE)) {
        bytes.fill(pattern(other, block));
    }
    span.write(0, &bytes);
    disk.transfer(true, AREA_START, &span)
        .map_err(error("a write"))?;
    let bytes = disk
        .read(AREA_START, area as usize)
        .map_err(error("a read"))?;
    check_blocks(&bytes, other)
}

/// Write the first `area` blocks of the area by `round`'s pattern, in
/// requests of several sizes, and read them back; then in place.
fn use_disk(disk: &Disk, round: u32, area: u64) -> Result<(), String> {
    let error = |what: &'static str| move |error| alloc::format!("{what}: {error:?}");
    let mut pending = Vec::new();
    let mut at = 0;
    while at < area {
        let blocks = (1 + (at * 7) % 40).min(area - at);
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
        .read(AREA_START, area as usize)
        .map_err(error("a read"))?;
    check_blocks(&bytes, round)?;
    use_disk_in_place(disk, round, area)
}

/// The disk's driver fails in every way there is while a task writes
/// and reads the disk. No request fails and no block is wrong.
pub fn a_disk_driver_that_fails_loses_nothing() -> Result<(), String> {
    failing_loses_nothing(VIRTIO_DISK)
}

/// The same for the NVMe driver.
pub fn an_nvme_driver_that_fails_loses_nothing() -> Result<(), String> {
    failing_loses_nothing(NVME_DISK)
}

fn failing_loses_nothing((device, name): PciDisk) -> Result<(), String> {
    let (Some(domain), Some(entry)) = (domain_of(device), kestrel_blk::genhd::find(name)) else {
        kestrel_core::kprintln!("        (no disk driver in a domain; not exercised)");
        return Ok(());
    };
    let _usual = UsualPolicy::replaced_by(TEST_POLICY);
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
                if let Err(why) = use_disk(&disk, round, AREA) {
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
    use_disk(&disk, 1000, AREA)?;
    kestrel_core::kprintln!(
        "        (20 faults in {} rounds; {} requests done again)",
        rounds.load(Ordering::SeqCst),
        replayed() - before
    );
    Ok(())
}

/// The kinds of fault in the order a sweep uses them: those that a deadline
/// ends take long, and are rarer.
#[cfg(feature = "fault-injection")]
const SWEEP: [Injected; 8] = [
    Injected::Panic,
    Injected::WildPointer,
    Injected::OutOfMemory,
    Injected::Hang,
    Injected::Panic,
    Injected::WildPointer,
    Injected::OutOfMemory,
    Injected::Block,
];

/// Drivers that end at the same moment are restarted side by side. None may
/// be given the other's device, or its own before that was reset: each comes
/// back with one restart.
pub fn drivers_that_fail_together_come_back() -> Result<(), String> {
    let domains: Vec<_> = [VIRTIO_DISK.0, NVME_DISK.0, E1000E_CARD]
        .into_iter()
        .filter_map(domain_of)
        .collect();
    if domains.len() < 2 {
        kestrel_core::kprintln!("        (no two drivers in domains; not exercised)");
        return Ok(());
    }
    let _usual = UsualPolicy::replaced_by(TEST_POLICY);
    for round in 0..10 {
        let before: Vec<_> = domains.iter().map(|domain| domain.generation()).collect();
        for domain in &domains {
            domain.stop();
        }
        check!(domains::settle(), "round {}: a driver was given up", round);
        for (domain, before) in domains.iter().zip(before) {
            check!(
                domain.generation() == before + 1,
                "round {}: {} was restarted {} times",
                round,
                domain.name(),
                domain.generation() - before
            );
        }
    }
    Ok(())
}

/// Wait until the driver in `domain` is up and has nothing left to do for
/// its start. A network card is opened again after its driver's probe, from
/// the work queue: until then what the driver holds is not what it will hold.
#[cfg(feature = "fault-injection")]
fn at_rest(domain: &Arc<Domain>) -> Result<(), String> {
    use kernel::alloc::flags::GFP_KERNEL;
    loop {
        check!(domains::settle(), "the driver was given up");
        let generation = domain.generation();
        // The queue runs one item after the other.
        let passed = Arc::new(AtomicBool::new(false));
        let pass = passed.clone();
        kernel::workqueue::system()
            .try_spawn(GFP_KERNEL, move || pass.store(true, Ordering::SeqCst))
            .map_err(|_| "out of memory")?;
        check!(
            super::wait_until(Duration::from_secs(20), || passed.load(Ordering::SeqCst)),
            "the work queue is stuck"
        );
        // It may have failed in what it did meanwhile.
        check!(domains::settle(), "the driver was given up");
        if domain.generation() == generation {
            return Ok(());
        }
    }
}

/// Have the driver in `domain` fail at one point after the other of what it
/// does during `exercise`, which must work each time. `faults` of them,
/// evenly spread, or as many as `selftest.sweep=N` says, or all with
/// `selftest.sweep=all`.
#[cfg(feature = "fault-injection")]
fn sweep(
    domain: &Arc<Domain>,
    what: &str,
    faults: u64,
    exercise: &dyn Fn(u32) -> Result<(), String>,
) -> Result<(), String> {
    use kestrel_domain::Life;
    // Once with a fault before measuring: caches fill up.
    inject::arm(domain.id(), 0, Injected::Panic);
    exercise(0)?;
    at_rest(domain)?;
    inject::count(domain.id());
    exercise(1)?;
    at_rest(domain)?;
    let points = inject::seen();
    check!(points > 0, "{}: the driver passed no point", what);
    let faults = match crate::option("selftest.sweep=") {
        Some("all") => points,
        Some(number) => number.parse().unwrap_or(faults),
        None => faults,
    };
    let step = points.div_ceil(faults.max(1)).max(1);
    let usage = || (Life::records(), kestrel_core::mm::frame::stats().free);
    let (records, frames) = usage();
    let start = kestrel_core::time::now();
    let mut fired = 0;
    for (turn, at) in (0..points).step_by(step as usize).enumerate() {
        let kind = SWEEP[turn % SWEEP.len()];
        inject::arm(domain.id(), at, kind);
        exercise(turn as u32 + 2)
            .map_err(|why| alloc::format!("{what}, {kind:?} at point {at} of {points}: {why}"))?;
        at_rest(domain)
            .map_err(|why| alloc::format!("{what}, {kind:?} at point {at} of {points}: {why}"))?;
        fired += inject::fired();
    }
    inject::disarm();
    // A task of the driver may be at the last fault just now, and hoard
    // memory until it is stopped. What is lost does not come back.
    super::wait_until(Duration::from_secs(2), || usage().1 + 64 > frames);
    at_rest(domain)?;
    let (records_after, frames_after) = usage();
    kestrel_core::kprintln!(
        "        ({what}: {fired} faults at {points} points in {} ms; {} records, {} frames gone)",
        (kestrel_core::time::now() - start).as_millis(),
        records_after as i64 - records as i64,
        frames as i64 - frames_after as i64
    );
    check!(
        records_after <= records,
        "{}: {} lives left their record behind",
        what,
        records_after - records
    );
    // Caches come and go; a leak at every fault would be more.
    check!(
        frames_after + 512 > frames,
        "{}: {} frames did not come back",
        what,
        frames - frames_after
    );
    Ok(())
}

/// Have the driver in `domain` start afresh.
#[cfg(feature = "fault-injection")]
fn start_again(domain: &Arc<Domain>) -> Result<(), String> {
    domain.stop();
    at_rest(domain)
}

/// The disk's driver fails at any point of its probe, and of what it does
/// for a few requests.
pub fn a_disk_driver_may_fail_at_any_point() -> Result<(), String> {
    fails_at_any_point(VIRTIO_DISK)
}

/// The same for the NVMe driver.
pub fn an_nvme_driver_may_fail_at_any_point() -> Result<(), String> {
    fails_at_any_point(NVME_DISK)
}

#[cfg_attr(not(feature = "fault-injection"), allow(unused_variables))]
fn fails_at_any_point((device, name): PciDisk) -> Result<(), String> {
    #[cfg(feature = "fault-injection")]
    if let (Some(domain), Some(entry)) = (domain_of(device), kestrel_blk::genhd::find(name)) {
        let _usual = UsualPolicy::replaced_by(TEST_POLICY);
        let disk = Disk::new(entry.device);
        sweep(&domain, "probe", 16, &|round| {
            start_again(&domain)?;
            use_disk(&disk, round, 1)
        })?;
        return sweep(&domain, "requests", 16, &|round| use_disk(&disk, round, 30));
    }
    kestrel_core::kprintln!("        (no disk driver in a domain; not exercised)");
    Ok(())
}

/// The same for the network card's driver.
pub fn a_network_driver_may_fail_at_any_point() -> Result<(), String> {
    network_fails_at_any_point(VIRTIO_CARD)
}

/// The same for the Intel card's driver.
pub fn an_e1000e_driver_may_fail_at_any_point() -> Result<(), String> {
    network_fails_at_any_point(E1000E_CARD)
}

#[cfg_attr(not(feature = "fault-injection"), allow(unused_variables))]
fn network_fails_at_any_point(device: u16) -> Result<(), String> {
    #[cfg(feature = "fault-injection")]
    if let Some((domain, server)) = network(device)? {
        let _usual = UsualPolicy::replaced_by(TEST_POLICY);
        sweep(&domain, "probe", 16, &|_| start_again(&domain))?;
        return sweep(&domain, "a download", 8, &|_| fetch(&server));
    }
    Ok(())
}

/// The disk's driver gives its device addresses that are not its own, which
/// the IOMMU reports, and forgets requests, which nothing reports.
pub fn mistakes_that_only_the_device_sees() -> Result<(), String> {
    makes_mistakes(VIRTIO_DISK)
}

/// The same for the NVMe driver.
pub fn mistakes_that_only_an_nvme_disk_sees() -> Result<(), String> {
    makes_mistakes(NVME_DISK)
}

#[cfg_attr(not(feature = "fault-injection"), allow(unused_variables))]
fn makes_mistakes((device, name): PciDisk) -> Result<(), String> {
    #[cfg(feature = "fault-injection")]
    if let (Some(domain), Some(entry)) = (domain_of(device), kestrel_blk::genhd::find(name)) {
        use kestrel_domain::inject::Slip;
        let _usual = UsualPolicy::replaced_by(TEST_POLICY);
        domains::set_stuck(Some(Duration::from_millis(300)));
        let disk = Disk::new(entry.device);
        for (turn, slip) in [Slip::WildAddress, Slip::Forget].into_iter().enumerate() {
            // A write of one block and one of several pages. Not the flush
            // after them, for which an NVMe disk is given no address.
            for at in [0, 2] {
                let generation = domain.generation();
                inject::arm_slip(domain.id(), at, slip);
                let round = (turn * 4 + at as usize) as u32;
                let used = use_disk(&disk, round, 30);
                // QEMU's NVMe controller calls a transfer done that the IOMMU
                // blocked, so what the driver had it write is not there. It
                // is found out and restarted all the same.
                let unnoticed = slip == Slip::WildAddress && device == NVME_DISK.0;
                if unnoticed {
                    let restarted = || domain.generation() > generation;
                    super::wait_until(Duration::from_secs(5), restarted);
                } else {
                    used.map_err(|why| alloc::format!("{slip:?} with request {at}: {why}"))?;
                }
                check!(domains::settle(), "{:?}: the driver was given up", slip);
                check!(
                    inject::fired() == 1 && domain.generation() == generation + 1,
                    "{:?} with request {}: {} mistakes, {} restarts",
                    slip,
                    at,
                    inject::fired(),
                    domain.generation() - generation
                );
                use_disk(&disk, round + 50, 30)
                    .map_err(|why| alloc::format!("after {slip:?} with request {at}: {why}"))?;
            }
        }
        return Ok(());
    }
    kestrel_core::kprintln!("        (no disk driver in a domain; not exercised)");
    Ok(())
}

/// The controller of the USB devices QEMU has.
const XHCI: u16 = 0x000d;

/// The driver of the USB controller goes, and with it every device; both come
/// back, and the stick works. What was being done with it may fail, but
/// nothing is wrong that was read.
fn use_stick(round: u32) -> Result<(), String> {
    let mut last = String::new();
    // With a fault in the middle, the first try fails.
    for _ in 0..3 {
        let name = super::usb_host::stick()?.ok_or("no controller")?;
        let Some(entry) = kestrel_blk::genhd::find(&name) else {
            continue;
        };
        match use_disk(&Disk::new(entry.device), round, 4) {
            Ok(()) => return super::usb_host::keyboard().map(|_| ()),
            Err(why) => last = why,
        }
        domains::settle();
    }
    Err(last)
}

/// The stick's devices are looked at without a delay, until this is dropped.
struct AtOnce;

impl AtOnce {
    fn new() -> AtOnce {
        kestrel_usb_storage::set_delay_use(0);
        AtOnce
    }
}

impl Drop for AtOnce {
    fn drop(&mut self) {
        kestrel_usb_storage::set_delay_use(1000);
    }
}

/// The USB controller's driver fails in every way there is, and its devices
/// come back.
pub fn a_usb_driver_that_fails_brings_its_devices_back() -> Result<(), String> {
    let Some(domain) = domain_of(XHCI) else {
        kestrel_core::kprintln!("        (no USB driver in a domain; not exercised)");
        return Ok(());
    };
    let _usual = UsualPolicy::replaced_by(TEST_POLICY);
    let _at_once = AtOnce::new();
    let stale = Stale::new();
    use_stick(0)?;
    for (round, kind) in (1..).zip(Injected::ALL) {
        fail(&domain, kind, &stale)?;
        use_stick(round).map_err(|why| alloc::format!("after {kind:?}: {why}"))?;
    }
    Ok(())
}

/// The same at any point of its probe, of setting up its devices, and of a few
/// requests.
pub fn a_usb_driver_may_fail_at_any_point() -> Result<(), String> {
    #[cfg(feature = "fault-injection")]
    if let Some(domain) = domain_of(XHCI) {
        let _usual = UsualPolicy::replaced_by(TEST_POLICY);
        let _at_once = AtOnce::new();
        // Few: each has every device come back, which takes two seconds.
        // `selftest.sweep=N` tries more.
        sweep(&domain, "probe", 3, &|round| {
            start_again(&domain)?;
            use_stick(round)
        })?;
        return sweep(&domain, "requests", 3, &use_stick);
    }
    kestrel_core::kprintln!("        (no USB driver in a domain; not exercised)");
    Ok(())
}
