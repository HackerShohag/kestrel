// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for PCI: enumeration, function handles and what they refuse.
//! They use QEMU's `edu` device, a PCI test device that `xtask` adds to the
//! machine; without one they say so and pass.

use alloc::string::String;
use alloc::vec::Vec;
use core::time::Duration;

use kestrel_core::dma::{self, DmaSpace};
use kestrel_core::io::{IoError, IoMem};
use kestrel_core::irq::{IrqError, IrqLine};
use kestrel_core::pci::{self, COMMAND, COMMAND_BUS_MASTER, FunctionInfo, PciFunction};
use kestrel_domain::Domain;

use super::wait_until;

/// The command register's bit that silences the legacy pin.
const INTX_DISABLE: u16 = 1 << 10;

/// QEMU's `edu` device and its registers.
pub(super) mod edu {
    pub const VENDOR: u16 = 0x1234;
    pub const DEVICE: u16 = 0x11E8;
    pub const IDENTIFICATION: usize = 0x00;
    pub const LIVENESS: usize = 0x04;
    pub const FACTORIAL: usize = 0x08;
    pub const STATUS: usize = 0x20;
    pub const STATUS_COMPUTING: u32 = 1;
    pub const INTERRUPT_STATUS: usize = 0x24;
    pub const INTERRUPT_RAISE: usize = 0x60;
    pub const INTERRUPT_ACKNOWLEDGE: usize = 0x64;
    pub const DMA_SOURCE: usize = 0x80;
    pub const DMA_DESTINATION: usize = 0x88;
    pub const DMA_COUNT: usize = 0x90;
    pub const DMA_COMMAND: usize = 0x98;
    pub const DMA_START: u64 = 1;
    pub const DMA_TO_MEMORY: u64 = 2;
    /// Where the device's own buffer is, in its DMA commands.
    pub const BUFFER: u64 = 0x4_0000;
}

pub(super) fn find_edu() -> Option<&'static FunctionInfo> {
    let found = pci::find(edu::VENDOR, edu::DEVICE);
    if found.is_none() {
        kestrel_core::kprintln!("        (no edu device on this machine; not exercised)");
    }
    found
}

pub fn functions_are_found_and_guarded() -> Result<(), String> {
    let Some(info) = find_edu() else {
        return Ok(());
    };
    let bar = info.bars[0].ok_or("the edu device has no BAR 0")?;
    let function = PciFunction::claim(info.address)
        .map_err(|error| alloc::format!("claiming {}: {error:?}", info.address))?;
    check!(
        PciFunction::claim(info.address).err() == Some(IoError::Busy),
        "a function could be claimed twice"
    );
    check!(
        function.read16(0) == edu::VENDOR && function.read16(2) == edu::DEVICE,
        "configuration space does not identify the device"
    );

    // What a driver may not do: move a BAR, reach the registers past the
    // function, or let the device master the bus.
    check!(
        function.write32(0x10, 0).err() == Some(IoError::Reserved),
        "a BAR could be moved"
    );
    check!(
        IoMem::claim(bar.address as usize, 0x1000).err() == Some(IoError::Reserved),
        "the device's registers could be claimed without its function"
    );
    let command = function.read16(COMMAND);
    check!(
        function
            .write16(COMMAND, command | COMMAND_BUS_MASTER)
            .is_ok()
            && function.read16(COMMAND) & COMMAND_BUS_MASTER == 0,
        "the device could be made to master the bus"
    );

    // What it may: talk to the device.
    let registers = function
        .bar(0)
        .map_err(|error| alloc::format!("claiming BAR 0: {error:?}"))?;
    check!(
        registers.read32(edu::IDENTIFICATION) & 0xFFFF == 0x00ED,
        "the device identifies as {:#x}",
        registers.read32(edu::IDENTIFICATION)
    );
    registers.write32(edu::LIVENESS, 0x1234_5678);
    check!(
        registers.read32(edu::LIVENESS) == !0x1234_5678,
        "the device is not alive"
    );
    registers.write32(edu::FACTORIAL, 5);
    check!(
        wait_until(Duration::from_secs(1), || registers.read32(edu::STATUS)
            & edu::STATUS_COMPUTING
            == 0),
        "the device never finished computing"
    );
    check!(
        registers.read32(edu::FACTORIAL) == 120,
        "5! is {}",
        registers.read32(edu::FACTORIAL)
    );
    Ok(())
}

pub fn functions_end_with_their_domain() -> Result<(), String> {
    let Some(info) = find_edu() else {
        return Ok(());
    };
    let address = info.address;
    let domain = Domain::new("edu driver");
    let claimed = domain.call(move || {
        let Ok(function) = PciFunction::claim(address) else {
            return false;
        };
        let Ok(registers) = function.bar(0) else {
            return false;
        };
        core::mem::forget(registers);
        core::mem::forget(function);
        true
    });
    check!(
        matches!(claimed, Ok(true)),
        "the driver could not claim its device"
    );
    check!(
        PciFunction::claim(address).err() == Some(IoError::Busy),
        "the driver's claim is not held"
    );
    let _ = domain.call(|| panic!("the driver fails"));
    let again = PciFunction::claim(address);
    check!(
        again.is_ok(),
        "the function stayed claimed after its driver ended: {:?}",
        again.as_ref().err()
    );
    let registers = again.map_err(|_| String::new())?.bar(0);
    check!(
        registers.is_ok(),
        "the registers stayed claimed after the driver ended: {:?}",
        registers.as_ref().err()
    );
    Ok(())
}

/// A driver that starts again and again claims the same registers each
/// time. That must not cost anything, such as page tables for ever new
/// addresses.
pub fn registers_are_mapped_once() -> Result<(), String> {
    let Some(info) = find_edu() else {
        return Ok(());
    };
    const TIMES: usize = 64;
    let bar = info.bars[0].ok_or("the edu device has no BAR 0")?;
    // Tables of 512 pages that as many mappings of the BAR would take.
    let tables = bar.size as usize / 4096 * TIMES / 512;
    let claim = || -> Result<(), String> {
        let function = PciFunction::claim(info.address)
            .map_err(|error| alloc::format!("claiming {}: {error:?}", info.address))?;
        let registers = function
            .bar(0)
            .map_err(|error| alloc::format!("claiming BAR 0: {error:?}"))?;
        check!(
            registers.read32(edu::IDENTIFICATION) & 0xFFFF == 0x00ED,
            "the device does not answer"
        );
        Ok(())
    };
    claim()?;
    let before = kestrel_mem::report().uncommitted_frames();
    for _ in 0..TIMES {
        claim()?;
    }
    let gone = before.saturating_sub(kestrel_mem::report().uncommitted_frames());
    check!(
        gone < tables / 2,
        "{} claims of the same registers took {} frames",
        TIMES,
        gone
    );
    Ok(())
}

/// Have the device copy `count` bytes from `source` to `destination` (one
/// of them its own buffer) and wait until it is done.
pub(super) fn copy(
    registers: &IoMem,
    source: u64,
    destination: u64,
    count: u64,
    to_memory: bool,
) -> bool {
    registers.write64(edu::DMA_SOURCE, source);
    registers.write64(edu::DMA_DESTINATION, destination);
    registers.write64(edu::DMA_COUNT, count);
    let direction = if to_memory { edu::DMA_TO_MEMORY } else { 0 };
    registers.write64(edu::DMA_COMMAND, edu::DMA_START | direction);
    wait_until(Duration::from_secs(2), || {
        registers.read64(edu::DMA_COMMAND) & edu::DMA_START == 0
    })
}

pub(super) fn no_iommu() -> Result<(), String> {
    kestrel_core::kprintln!("        (no IOMMU on this machine; not exercised)");
    Ok(())
}

/// The CPU's copies in and out of a DMA buffer (`arch::copy_bytes`, wide
/// where it can be) arrive whole at every offset and length, across a
/// page boundary too, and touch nothing around them.
pub fn dma_copies_arrive_whole() -> Result<(), String> {
    if !dma::available() {
        return no_iommu();
    }
    let error = |what: &'static str| move |error: IoError| alloc::format!("{what}: {error:?}");
    let space = DmaSpace::new().map_err(error("a DMA space"))?;
    let buffer = space.allocate(8192, true).map_err(error("a buffer"))?;
    let pattern: Vec<u8> = (0..8192)
        .map(|index| (index * 13 % 251) as u8 + 1)
        .collect();
    let mut back = alloc::vec![0u8; 8192];
    for base in [0, 4096 - 40] {
        for offset in 0..17 {
            for len in (0..70).chain([4096 - 17]) {
                let at = base + offset;
                buffer.write(0, &[0; 8192]);
                buffer.write(at, &pattern[at..at + len]);
                buffer.read(0, &mut back);
                check!(
                    back[at..at + len] == pattern[at..at + len],
                    "{len} bytes written at {at} came back changed"
                );
                check!(
                    back[..at]
                        .iter()
                        .chain(&back[at + len..])
                        .all(|&byte| byte == 0),
                    "writing {len} bytes at {at} changed bytes around them"
                );
                let mut part = alloc::vec![0u8; len];
                buffer.read(at, &mut part);
                check!(
                    part == pattern[at..at + len],
                    "{len} bytes read at {at} differ"
                );
            }
        }
    }
    Ok(())
}

pub fn dma_reaches_only_its_buffers() -> Result<(), String> {
    let Some(info) = find_edu() else {
        return Ok(());
    };
    if !dma::available() {
        return no_iommu();
    }
    let error = |what: &'static str| move |error: IoError| alloc::format!("{what}: {error:?}");
    let function = PciFunction::claim(info.address).map_err(error("claiming the device"))?;
    check!(
        function.set_bus_master(true).err() == Some(IoError::NoIommu),
        "the device could master the bus outside a DMA space"
    );
    let space = DmaSpace::new().map_err(error("a DMA space"))?;
    let source = space.allocate(4096, false).map_err(error("a buffer"))?;
    let target = space.allocate(4096, true).map_err(error("a buffer"))?;
    // Read-only and never used by the device: an IOMMU may apply a cached
    // translation's permissions without recording a fault (QEMU's VT-d
    // does), so the write test needs a page it has to look up.
    let untouched = space.allocate(4096, false).map_err(error("a buffer"))?;
    // Another space with a buffer at the same IO address as `source`.
    let other = DmaSpace::new().map_err(error("a second DMA space"))?;
    let elsewhere = other.allocate(4096, true).map_err(error("a buffer"))?;
    let pattern: Vec<u8> = (0..4096).map(|index| (index * 7 % 251) as u8).collect();
    source.write(0, &pattern);
    untouched.write(0, &pattern);
    elsewhere.write(0, &[0xAA; 4096]);

    space
        .attach(&function)
        .map_err(error("attaching the device"))?;
    function
        .set_bus_master(true)
        .map_err(error("bus mastering"))?;
    let registers = function.bar(0).map_err(error("BAR 0"))?;
    let _ = dma::faults();

    // Through the device and back.
    check!(
        copy(&registers, source.io_address(), edu::BUFFER, 4096, false)
            && copy(&registers, edu::BUFFER, target.io_address(), 4096, true),
        "the device did not finish copying"
    );
    let mut back = alloc::vec![0; 4096];
    target.read(0, &mut back);
    check!(
        back == pattern,
        "the data did not come back through the device"
    );

    // Past the end of a buffer, and into a buffer it may only read.
    let requester = info.address.requester_id();
    for (what, address) in [
        ("past a buffer", target.io_address() + 4096),
        ("into a read-only buffer", untouched.io_address()),
    ] {
        check!(
            copy(&registers, edu::BUFFER, address, 4096, true),
            "the device did not finish a write {what}"
        );
        let reported = wait_until(Duration::from_secs(1), || {
            dma::faults()
                .iter()
                .any(|fault| fault.requester == requester && fault.write)
        });
        check!(reported, "a write {what} was not reported");
    }
    let mut unchanged = alloc::vec![0; 4096];
    untouched.read(0, &mut unchanged);
    check!(unchanged == pattern, "the read-only buffer was written");
    // A cached read-only translation refuses writes as well.
    check!(
        copy(&registers, edu::BUFFER, source.io_address(), 4096, true),
        "the device did not finish a write into the buffer it read"
    );
    source.read(0, &mut unchanged);
    check!(
        unchanged == pattern,
        "the buffer the device read was written"
    );
    elsewhere.read(0, &mut unchanged);
    check!(
        unchanged.iter().all(|&byte| byte == 0xAA),
        "a buffer of another space was written"
    );

    // Without its space the device stops.
    drop(space);
    check!(
        function.read16(COMMAND) & COMMAND_BUS_MASTER == 0,
        "the device still masters the bus after its space went"
    );
    check!(
        function.set_bus_master(true).err() == Some(IoError::NoIommu),
        "the device could master the bus after its space went"
    );
    drop(target);
    Ok(())
}

/// A device write to the interrupt window (`0xFEE00000` up) is not
/// translated like other DMA: it is an interrupt, with the vector the write
/// names. Interrupt remapping blocks it and reports it. QEMU's VT-d lets
/// compatibility-format interrupts through even so; there the interrupt
/// arrives, and has to be harmless: vector 17 is an exception that would
/// push an error code, and is taken as an unexpected interrupt instead.
/// (On AArch64 the SMMU translates every write, the MSI doorbell too,
/// which `dma_reaches_only_its_buffers` covers.)
#[cfg(target_arch = "x86_64")]
pub fn dma_cannot_raise_interrupts() -> Result<(), String> {
    let Some(info) = find_edu() else {
        return Ok(());
    };
    if !dma::available() {
        return no_iommu();
    }
    let error = |what: &'static str| move |error: IoError| alloc::format!("{what}: {error:?}");
    let function = PciFunction::claim(info.address).map_err(error("claiming the device"))?;
    let space = DmaSpace::new().map_err(error("a DMA space"))?;
    space
        .attach(&function)
        .map_err(error("attaching the device"))?;
    function
        .set_bus_master(true)
        .map_err(error("bus mastering"))?;
    let registers = function.bar(0).map_err(error("BAR 0"))?;
    // Vector 0x11, alignment check, in the message's data: an exception
    // handler that expects an error code.
    let source = space.allocate(4096, false).map_err(error("a buffer"))?;
    source.write(0, &0x11u32.to_le_bytes());
    check!(
        copy(&registers, source.io_address(), edu::BUFFER, 4, false),
        "the device did not read the message"
    );
    let _ = dma::faults();
    let unexpected = kestrel_core::irq::unexpected_count();
    check!(
        copy(&registers, edu::BUFFER, 0xFEE0_0000, 4, true),
        "the device did not finish the write"
    );
    let requester = info.address.requester_id();
    let blocked = core::cell::Cell::new(false);
    let handled = wait_until(Duration::from_secs(1), || {
        let found = dma::faults()
            .iter()
            .any(|fault| fault.requester == requester);
        blocked.set(blocked.get() || found);
        blocked.get() || kestrel_core::irq::unexpected_count() > unexpected
    });
    check!(
        handled,
        "a write to the interrupt window was neither blocked nor taken as an interrupt"
    );
    if !blocked.get() {
        kestrel_core::kprintln!("        (the IOMMU let the interrupt through; it was dropped)");
    }
    Ok(())
}

/// The device's MSI, through the core: it arrives on the line, the device
/// cannot be given a second one, and after the line is dropped nothing
/// arrives anywhere.
pub fn msi_arrives() -> Result<(), String> {
    let Some(info) = find_edu() else {
        return Ok(());
    };
    let error = |what: &'static str| move |error: IoError| alloc::format!("{what}: {error:?}");
    let function = PciFunction::claim(info.address).map_err(error("claiming the device"))?;
    let line = match IrqLine::msi(&function) {
        Ok(line) => line,
        Err(IrqError::NoController) => {
            kestrel_core::kprintln!(
                "        (no safe MSI delivery on this machine; not exercised)"
            );
            return Ok(());
        }
        Err(other) => return Err(alloc::format!("MSI: {other:?}")),
    };
    // Messages are writes the device makes, so it has to master the bus.
    let space = DmaSpace::new().map_err(error("a DMA space"))?;
    space
        .attach(&function)
        .map_err(error("attaching the device"))?;
    function
        .set_bus_master(true)
        .map_err(error("bus mastering"))?;
    let registers = function.bar(0).map_err(error("BAR 0"))?;
    check!(
        IrqLine::msi(&function).err() == Some(IrqError::Busy),
        "the device's MSI was handed out twice"
    );
    for round in 0..3 {
        registers.write32(edu::INTERRUPT_RAISE, 1);
        let arrived = wait_until(Duration::from_secs(2), || line.take() > 0);
        check!(arrived, "interrupt {round} did not arrive");
        check!(
            registers.read32(edu::INTERRUPT_STATUS) & 1 != 0,
            "the device does not say it raised the interrupt"
        );
        registers.write32(edu::INTERRUPT_ACKNOWLEDGE, 1);
    }
    let unexpected = kestrel_core::irq::unexpected_count();
    drop(line);
    registers.write32(edu::INTERRUPT_RAISE, 1);
    // Neither as MSI (off, and its remapping entry gone) nor anywhere
    // else.
    let stray = wait_until(Duration::from_millis(200), || {
        kestrel_core::irq::unexpected_count() > unexpected
    });
    registers.write32(edu::INTERRUPT_ACKNOWLEDGE, 1);
    check!(!stray, "an interrupt arrived after its line was dropped");
    // The next holder of the device gets its MSI again.
    drop(registers);
    drop(function);
    let function = PciFunction::claim(info.address).map_err(error("claiming the device again"))?;
    check!(
        IrqLine::msi(&function).is_ok(),
        "the device's MSI stayed taken after its holder let go"
    );
    Ok(())
}

/// The device's legacy interrupt pin, routed as the firmware says: it
/// arrives, the line stays masked until the driver waits again (it is
/// level-triggered), and it arrives again after the device was told to
/// lower it and raise it anew.
pub fn intx_arrives() -> Result<(), String> {
    let Some(info) = find_edu() else {
        return Ok(());
    };
    let error = |what: &'static str| move |error: IoError| alloc::format!("{what}: {error:?}");
    let function = PciFunction::claim(info.address).map_err(error("claiming the device"))?;
    let line = match IrqLine::intx(&function) {
        Ok(line) => line,
        Err(IrqError::NoController) => {
            kestrel_core::kprintln!(
                "        (legacy interrupt routing unknown here; not exercised)"
            );
            return Ok(());
        }
        Err(other) => return Err(alloc::format!("INTx: {other:?}")),
    };
    let registers = function.bar(0).map_err(error("BAR 0"))?;
    for round in 0..3 {
        registers.write32(edu::INTERRUPT_RAISE, 1);
        // Blocks until the interrupt comes: the test's time limit catches
        // one that never does.
        let count = line.wait();
        check!(count > 0, "round {round} woke without an interrupt");
        check!(
            registers.read32(edu::INTERRUPT_STATUS) & 1 != 0,
            "the device does not say it raised the interrupt"
        );
        registers.write32(edu::INTERRUPT_ACKNOWLEDGE, 1);
    }
    check!(
        IrqLine::intx(&function).err() == Some(IrqError::Busy),
        "the pin was handed out twice"
    );
    Ok(())
}

/// A function-level reset, of the NVMe disk's controller without its driver:
/// it is away for a moment, comes back with its addresses, and its driver can
/// have it again. Nobody takes the driver's leave for a failure.
pub fn a_function_is_reset() -> Result<(), String> {
    let Some(info) = pci::functions().find(|info| info.class == 0x01_0802) else {
        kestrel_core::kprintln!("        (no NVMe disk on this machine; not exercised)");
        return Ok(());
    };
    let name = kernel::str::CString::try_from_str(&alloc::format!("{}", info.address))
        .map_err(|error| alloc::format!("its name: {error:?}"))?;
    let restarts = || kernel::isolation::domains::stats().restarts;
    let before = restarts();
    check!(kernel::pci::BUS.unbind(&name), "{name:?} has no driver");
    // The supervisor's time to get it wrong.
    kestrel_sched::sleep(Duration::from_millis(300));
    let bound = kestrel_blk::genhd::find("nvme0n1").is_some();
    let result = if bound {
        Err(String::from("the driver came back uncalled"))
    } else {
        reset_unbound(info)
    };
    kernel::pci::BUS.reprobe();
    result?;
    check!(
        kestrel_blk::genhd::find("nvme0n1").is_some(),
        "its disk did not come back"
    );
    check!(restarts() == before, "unbinding counted as a failure");
    Ok(())
}

fn reset_unbound(info: &'static FunctionInfo) -> Result<(), String> {
    let error = |what: &'static str| move |error: IoError| alloc::format!("{what}: {error:?}");
    let mut function = PciFunction::claim(info.address).map_err(error("claiming it"))?;
    let registers = function.bar(0).map_err(error("BAR 0"))?;
    let header = |function: &PciFunction| [0x04, 0x10, 0x14, 0x3c].map(|at| function.read32(at));
    let before = header(&function);
    let space = DmaSpace::new().map_err(error("a DMA space"))?;
    space.attach(&function).map_err(error("attaching it"))?;
    check!(
        function.reset(kestrel_sched::sleep) == Err(IoError::Busy),
        "reset while it could reach memory"
    );
    drop(space);
    let capabilities = registers.read32(0);
    check!(
        capabilities != 0 && capabilities != !0,
        "its registers do not answer"
    );
    // Without its addresses it does not decode them: what is read there then
    // depends on the machine.
    let away = core::cell::Cell::new(false);
    function
        .reset(|time| {
            kestrel_sched::sleep(time);
            away.set(away.get() || registers.read32(0) != capabilities);
        })
        .map_err(error("the reset"))?;
    check!(away.get(), "it was there all the time");
    check!(
        registers.read32(0) == capabilities,
        "its registers did not come back"
    );
    check!(header(&function) == before, "it cost its configuration");
    Ok(())
}

/// Functions share a legacy pin: here the test device and the NVMe disk,
/// four slots apart. The disk's interrupts wait while the test device's
/// holder has not dealt with one, and come once it has, or once it is gone
/// and left its device interrupting.
pub fn intx_is_shared() -> Result<(), String> {
    let (Some(info), Some(entry)) = (find_edu(), kestrel_blk::genhd::find("nvme0n1")) else {
        kestrel_core::kprintln!("        (needs the test device and an NVMe disk; not exercised)");
        return Ok(());
    };
    let error = |what: &'static str| move |error: IoError| alloc::format!("{what}: {error:?}");
    let shared = pci::functions().any(|other| {
        (other.class >> 8) & 0xFFFF == 0x01_08
            && other.address.bus == info.address.bus
            && other.address.device % 4 == info.address.device % 4
    });
    let function = PciFunction::claim(info.address).map_err(error("claiming the device"))?;
    let line = match IrqLine::intx(&function) {
        Ok(line) if shared => line,
        Err(IrqError::NoController) | Ok(_) => {
            kestrel_core::kprintln!("        (no shared interrupt pins here; not exercised)");
            return Ok(());
        }
        Err(other) => return Err(alloc::format!("INTx: {other:?}")),
    };
    let registers = function.bar(0).map_err(error("BAR 0"))?;
    let disk = kestrel_blk::Disk::new(entry.device);
    let read = || {
        disk.submit(kestrel_blk::Request {
            operation: kestrel_blk::Operation::Read,
            block: 0,
            data: alloc::vec![0; kestrel_blk::BLOCK_SIZE],
        })
        .map_err(|error| alloc::format!("a read: {error:?}"))
    };
    // The line gets the disk's interrupts, too: deal with those first, or
    // the pin stays masked.
    let interrupted = |line: &IrqLine| {
        let mut context = core::task::Context::from_waker(core::task::Waker::noop());
        line.poll_wait(&mut context).is_ready()
    };
    let raise = |line: &IrqLine| {
        while interrupted(line) {}
        registers.write32(edu::INTERRUPT_RAISE, 1);
        wait_until(Duration::from_secs(2), || interrupted(line))
    };

    // The device's interrupt wakes the disk's handler, too. If that runs
    // only after the read is done it rightly finds it, so there is time for
    // it before the read, and more than one try.
    let mut waiting = None;
    for _ in 0..5 {
        check!(raise(&line), "the device's interrupt did not arrive");
        kestrel_sched::sleep(Duration::from_millis(20));
        let pending = read()?;
        if !wait_until(Duration::from_millis(100), || pending.is_done()) {
            waiting = Some(pending);
            break;
        }
        registers.write32(edu::INTERRUPT_ACKNOWLEDGE, 1);
    }
    let waiting =
        waiting.ok_or("the pin was unmasked before every holder had dealt with the interrupt")?;
    registers.write32(edu::INTERRUPT_ACKNOWLEDGE, 1);
    check!(
        wait_until(Duration::from_secs(2), || {
            interrupted(&line);
            waiting.is_done()
        }),
        "the disk's interrupt did not come once the pin was free"
    );

    check!(raise(&line), "the device's second interrupt did not arrive");
    let waiting = read()?;
    drop(line);
    check!(
        wait_until(Duration::from_secs(2), || waiting.is_done()),
        "a holder that left kept the pin"
    );
    check!(
        function.read16(COMMAND) & INTX_DISABLE != 0,
        "the device still drives a pin nobody handles for it"
    );
    let _ = function.write16(COMMAND, function.read16(COMMAND) & !INTX_DISABLE);
    check!(
        function.read16(COMMAND) & INTX_DISABLE != 0,
        "a pin nobody took could be switched on"
    );
    registers.write32(edu::INTERRUPT_ACKNOWLEDGE, 1);
    Ok(())
}

/// A holder of a shared pin leaves while another took it after them: the
/// others keep their lines. The test device and the NVMe disk again, this
/// time without its driver.
pub fn intx_sharer_leaves() -> Result<(), String> {
    let disk = pci::functions().find(|info| info.class == 0x01_0802);
    let (Some(info), Some(disk)) = (find_edu(), disk) else {
        kestrel_core::kprintln!("        (needs the test device and an NVMe disk; not exercised)");
        return Ok(());
    };
    if disk.address.bus != info.address.bus || disk.address.device % 4 != info.address.device % 4 {
        kestrel_core::kprintln!("        (no shared interrupt pins here; not exercised)");
        return Ok(());
    }
    let name = kernel::str::CString::try_from_str(&alloc::format!("{}", disk.address))
        .map_err(|error| alloc::format!("its name: {error:?}"))?;
    check!(kernel::pci::BUS.unbind(&name), "{name:?} has no driver");
    let result = leave_shared(info, disk);
    kernel::pci::BUS.reprobe();
    result?;
    check!(
        kestrel_blk::genhd::find("nvme0n1").is_some(),
        "the disk did not come back"
    );
    Ok(())
}

fn leave_shared(info: &'static FunctionInfo, disk: &'static FunctionInfo) -> Result<(), String> {
    let error = |what: &'static str| move |error: IoError| alloc::format!("{what}: {error:?}");
    let pin = |function: &PciFunction| {
        IrqLine::intx(function).map_err(|error| alloc::format!("INTx: {error:?}"))
    };
    let function = PciFunction::claim(info.address).map_err(error("claiming the device"))?;
    let disk = PciFunction::claim(disk.address).map_err(error("claiming the disk"))?;
    let registers = function.bar(0).map_err(error("BAR 0"))?;
    let first = match IrqLine::intx(&function) {
        Err(IrqError::NoController) => {
            kestrel_core::kprintln!("        (legacy interrupt routing unknown; not exercised)");
            return Ok(());
        }
        line => line.map_err(|error| alloc::format!("INTx: {error:?}"))?,
    };
    let second = pin(&disk)?;
    let interrupted = |line: &IrqLine| {
        let mut context = core::task::Context::from_waker(core::task::Waker::noop());
        line.poll_wait(&mut context).is_ready()
    };

    // The older line goes, then comes back as the newer one.
    drop(first);
    let first = pin(&function)?;
    registers.write32(edu::INTERRUPT_RAISE, 1);
    check!(
        wait_until(Duration::from_secs(2), || interrupted(&first)),
        "the interrupt did not reach the holder that came back"
    );
    check!(
        wait_until(Duration::from_secs(2), || interrupted(&second)),
        "the holder that stayed lost its line"
    );
    registers.write32(edu::INTERRUPT_ACKNOWLEDGE, 1);

    // The other one is the older now.
    drop(second);
    while interrupted(&first) {}
    registers.write32(edu::INTERRUPT_RAISE, 1);
    check!(
        wait_until(Duration::from_secs(2), || interrupted(&first)),
        "the pin did not outlast the holder that left"
    );
    registers.write32(edu::INTERRUPT_ACKNOWLEDGE, 1);
    Ok(())
}

pub fn dma_ends_with_its_domain() -> Result<(), String> {
    let Some(info) = find_edu() else {
        return Ok(());
    };
    if !dma::available() {
        return no_iommu();
    }
    let address = info.address;
    let frames = kestrel_core::mm::frame::stats().free;
    for _ in 0..5 {
        let domain = Domain::new("edu driver");
        let started = domain.call(move || {
            let (Ok(function), Ok(space)) = (PciFunction::claim(address), DmaSpace::new()) else {
                return false;
            };
            let Ok(buffer) = space.allocate(64 << 10, true) else {
                return false;
            };
            if space.attach(&function).is_err() || function.set_bus_master(true).is_err() {
                return false;
            }
            core::mem::forget((function, space, buffer));
            true
        });
        check!(
            matches!(started, Ok(true)),
            "the driver could not set up DMA"
        );
        let _ = domain.call(|| panic!("the driver fails"));
        let function = PciFunction::claim(address);
        check!(function.is_ok(), "the device stayed claimed");
        let function = function.map_err(|_| String::new())?;
        check!(
            function.read16(COMMAND) & COMMAND_BUS_MASTER == 0
                && function.set_bus_master(true).err() == Some(IoError::NoIommu),
            "the device kept its DMA after its driver ended"
        );
    }
    let now = kestrel_core::mm::frame::stats().free;
    check!(
        now + 16 >= frames,
        "the drivers' DMA memory was not freed: {} frames fewer",
        frames.saturating_sub(now)
    );
    Ok(())
}
