// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for device access from safe code on a PC: port and memory
//! handles and interrupt lines, with the interval timer and the HPET as
//! the devices.

use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;

use kestrel_async::{block_on, interrupt, spawn};
use kestrel_core::io::{IoError, IoMem, IoPort};
use kestrel_core::irq::{IrqError, IrqLine};
use kestrel_core::{acpi, boot, kprintln, time};

use super::wait_until;

/// Ports of the programmable interval timer: counters 0 to 2 and command.
const PIT_BASE: u16 = 0x40;
const PIT_COMMAND: u16 = 3;
/// Input clock of the timer in Hz.
const PIT_HZ: u32 = 1_193_182;

pub fn port_claims() -> Result<(), String> {
    for (base, len, why) in [
        (0x20, 2, "interrupt controller"),
        (0x3F8, 1, "console"),
        (0xCF8, 4, "PCI configuration"),
        (0x1F, 2, "range that overlaps a reserved one by one port"),
        (0x64, 1, "keyboard controller"),
    ] {
        let result = IoPort::claim(base, len).err();
        check!(
            result == Some(IoError::Reserved),
            "claiming the {} gave {:?}",
            why,
            result
        );
    }
    check!(
        IoPort::claim(0xFFFF, 2).err() == Some(IoError::BadRange),
        "a wrapping range was accepted"
    );
    check!(
        IoPort::claim(PIT_BASE, 0).err() == Some(IoError::BadRange),
        "an empty range was accepted"
    );

    let timer =
        IoPort::claim(PIT_BASE, 4).map_err(|e| alloc::format!("claiming the timer: {e:?}"))?;
    check!(
        IoPort::claim(PIT_BASE + 3, 1).err() == Some(IoError::Busy),
        "a port inside a held range was handed out"
    );
    drop(timer);
    check!(
        IoPort::claim(PIT_BASE + 3, 1).is_ok(),
        "a released range stayed busy"
    );
    Ok(())
}

pub fn interrupt_line_wakes_a_task() -> Result<(), String> {
    // A driver for the legacy interval timer, entirely in safe code: program
    // it for 1000 interrupts per second and count them in a task that
    // sleeps on the interrupt line.
    const RATE: u32 = 1000;
    const WANTED: u64 = 50;

    let ports =
        IoPort::claim(PIT_BASE, 4).map_err(|e| alloc::format!("claiming the timer: {e:?}"))?;
    let line = IrqLine::isa(0).map_err(|e| alloc::format!("taking interrupt line 0: {e:?}"))?;
    check!(
        IrqLine::isa(0).err() == Some(IrqError::Busy),
        "the same line was handed out twice"
    );

    let divisor = (PIT_HZ / RATE) as u16;
    // Counter 0, low then high byte, mode 2 (rate generator).
    ports.write8(PIT_COMMAND, 0x34);
    ports.write8(0, divisor as u8);
    ports.write8(0, (divisor >> 8) as u8);

    let count = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let start = time::now();
    let driver = {
        let (count, stop) = (count.clone(), stop.clone());
        kestrel_sched::spawn("timer driver", move || {
            while !stop.load(Ordering::Relaxed) {
                count.fetch_add(line.wait(), Ordering::Relaxed);
            }
            // Dropping the line masks it and frees its vector.
        })
        .ok_or_else(|| String::from("out of memory"))?
    };

    let arrived = wait_until(Duration::from_secs(10), || {
        count.load(Ordering::Relaxed) >= WANTED
    });
    let elapsed = time::now() - start;
    stop.store(true, Ordering::Relaxed);
    check!(
        arrived,
        "only {} interrupts arrived in 10 s",
        count.load(Ordering::Relaxed)
    );
    driver.join();

    // 50 interrupts at 1000 Hz take 50 ms. Emulated time is loose.
    check!(
        elapsed >= Duration::from_millis(20) && elapsed <= Duration::from_secs(5),
        "{} interrupts took {:?}",
        WANTED,
        elapsed
    );
    // The driver task has dropped the line; it can be taken again.
    let again = IrqLine::isa(0);
    check!(again.is_ok(), "the released line gave {:?}", again.err());
    Ok(())
}

pub fn device_memory() -> Result<(), String> {
    // Memory the kernel must never hand out as device registers.
    let kernel = boot::boot_info().kernel_phys_base as usize;
    for (paddr, why) in [
        (kernel, "kernel image"),
        (0x20_0000, "ordinary RAM"),
        (acpi::madt().local_apic as usize, "local APIC"),
    ] {
        let result = IoMem::claim(paddr, 0x1000).err();
        check!(
            result == Some(IoError::Reserved),
            "claiming the {} gave {:?}",
            why,
            result
        );
    }
    check!(
        IoMem::claim(usize::MAX - 8, 64).err() == Some(IoError::BadRange),
        "a wrapping range was accepted"
    );
    check!(
        IoMem::claim(0xFED0_0000, 0).err() == Some(IoError::BadRange),
        "an empty range was accepted"
    );

    // The high-precision event timer is a convenient real device: find it
    // through ACPI and read its counter.
    let Some(table) = acpi::table(b"HPET") else {
        kprintln!("        (no HPET on this machine; register access not exercised)");
        return Ok(());
    };
    let Some(base) = table
        .get(44..52)
        .map(|bytes| u64::from_le_bytes(bytes.try_into().unwrap()))
    else {
        return Err(String::from("the HPET table is truncated"));
    };
    let hpet = IoMem::claim(base as usize, 0x400)
        .map_err(|e| alloc::format!("claiming the HPET: {e:?}"))?;
    check!(
        IoMem::claim(base as usize + 0x100, 8).err() == Some(IoError::Busy),
        "registers inside a held range were handed out"
    );

    const CAPABILITIES: usize = 0x00;
    const CONFIGURATION: usize = 0x10;
    const COUNTER: usize = 0xF0;
    // The upper half of the capabilities is the counter period in
    // femtoseconds; the specification caps it at 100 ns.
    let period = hpet.read64(CAPABILITIES) >> 32;
    check!(
        period > 0 && period <= 100_000_000,
        "the counter period is {} fs",
        period
    );

    let configuration = hpet.read64(CONFIGURATION);
    hpet.write64(CONFIGURATION, configuration | 1);
    let (first, started) = (hpet.read64(COUNTER), time::now());
    while time::now() - started < Duration::from_millis(5) {
        core::hint::spin_loop();
    }
    let second = hpet.read64(COUNTER);
    hpet.write64(CONFIGURATION, configuration);
    check!(
        second > first,
        "the counter did not advance ({} then {})",
        first,
        second
    );
    let measured =
        Duration::from_nanos(((second - first) as u128 * period as u128 / 1_000_000) as u64);
    check!(
        measured >= Duration::from_millis(2) && measured <= Duration::from_millis(500),
        "5 ms measured as {:?} by the HPET",
        measured
    );

    drop(hpet);
    check!(
        IoMem::claim(base as usize, 0x400).is_ok(),
        "a released range stayed busy"
    );
    Ok(())
}

pub fn interrupt_wakes_a_future() -> Result<(), String> {
    // The interval timer again, this time driven by a future.
    const WANTED: u64 = 40;
    let ports = IoPort::claim(0x40, 4).map_err(|e| alloc::format!("claiming the timer: {e:?}"))?;
    let line = IrqLine::isa(0).map_err(|e| alloc::format!("taking interrupt line 0: {e:?}"))?;
    let handle = spawn(async move {
        let divisor = (1_193_182u32 / 1000) as u16;
        ports.write8(3, 0x34);
        ports.write8(0, divisor as u8);
        ports.write8(0, (divisor >> 8) as u8);
        let mut seen = 0;
        while seen < WANTED {
            seen += interrupt(&line).await;
        }
        seen
    });
    let finished = wait_until(Duration::from_secs(10), || handle.is_finished());
    check!(
        finished,
        "the future did not see {} interrupts in 10 s",
        WANTED
    );
    let seen = block_on(handle);
    check!(seen >= WANTED, "the future counted {} interrupts", seen);
    Ok(())
}

pub fn claims_end_with_their_domain() -> Result<(), String> {
    use kestrel_core::sync::SpinLock;
    use kestrel_domain::Domain;

    // A driver claims the interval timer's ports and interrupt line, and
    // smuggles the port handle out to the kernel.
    let smuggled: Arc<SpinLock<Option<Arc<IoPort>>>> = Arc::new(SpinLock::new(None));
    let domain = Domain::new("timer driver");
    let inside = smuggled.clone();
    let claimed = domain.call(move || {
        let (Ok(ports), Ok(line)) = (IoPort::claim(PIT_BASE, 4), IrqLine::isa(0)) else {
            return false;
        };
        core::mem::forget(line);
        *inside.lock() = Some(kestrel_core::mm::in_kernel_heap(|| Arc::new(ports)));
        true
    });
    check!(
        matches!(claimed, Ok(true)),
        "the driver could not claim its device"
    );
    check!(
        IoPort::claim(PIT_BASE, 4).err() == Some(IoError::Busy)
            && IrqLine::isa(0).err() == Some(IrqError::Busy),
        "the driver's claims are not held"
    );

    // The driver fails: its claims go with it.
    let _ = domain.call(|| panic!("the driver fails"));
    let ports = IoPort::claim(PIT_BASE, 4);
    let line = IrqLine::isa(0);
    check!(
        ports.is_ok() && line.is_ok(),
        "the device stayed claimed after its driver ended: {:?} {:?}",
        ports.as_ref().err(),
        line.as_ref().err()
    );

    // The handle that got out is dead, and dropping it does not release
    // the new driver's claim.
    let stale = smuggled.lock().take().ok_or("the handle did not get out")?;
    let probe = stale.clone();
    let used = kestrel_core::recover::catch(move || probe.read8(0));
    check!(
        used.is_err_and(|fault| fault.message().contains("revoked")),
        "a revoked port handle still worked"
    );
    drop(stale);
    check!(
        IoPort::claim(PIT_BASE, 4).err() == Some(IoError::Busy),
        "dropping a revoked handle released somebody else's claim"
    );
    drop((ports, line));
    Ok(())
}
