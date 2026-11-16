// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for device access from safe code on an ARM machine: memory
//! handles and interrupt lines.
//!
//! The device is the PL031 real-time clock that QEMU's `virt` board has,
//! found through the device tree. It counts seconds and raises an
//! interrupt when the count reaches a chosen value. On a machine without
//! one, the parts that need a device are skipped.

use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;

use kestrel_async::{block_on, interrupt, spawn};
use kestrel_core::io::{IoError, IoMem};
use kestrel_core::irq::{IrqError, IrqLine};
use kestrel_core::{boot, kprintln};

use super::wait_until;

/// The count of seconds.
const DATA: usize = 0x000;
/// The count at which the clock raises its interrupt.
const MATCH: usize = 0x004;
/// Interrupt mask: bit 0 lets the interrupt out.
const INTERRUPT_MASK: usize = 0x010;
/// Writing bit 0 takes the interrupt back.
const INTERRUPT_CLEAR: usize = 0x01C;
/// Four registers that identify the part, and four that identify the
/// family of devices it belongs to.
const IDENTITY: usize = 0xFE0;

/// A real-time clock as the device tree describes it.
struct Clock {
    registers: usize,
    /// Its interrupt, counted among the shared ones.
    interrupt: u32,
    level_triggered: bool,
}

fn find_clock() -> Option<Clock> {
    let node = boot::device_tree()?.compatible("arm,pl031")?;
    let (registers, _) = node.reg().next()?;
    // Three cells: 0 for a shared interrupt, its number, how it signals
    // (1 and 2 are edges, 4 and 8 levels).
    let mut cells = node.cells("interrupts");
    let (kind, interrupt, flags) = (cells.next()?, cells.next()?, cells.next()?);
    (kind == 0).then_some(Clock {
        registers: registers as usize,
        interrupt,
        level_triggered: flags & 0xC != 0,
    })
}

fn no_clock() -> Result<(), String> {
    kprintln!("        (no PL031 clock on this machine; not exercised)");
    Ok(())
}

/// Make the clock interrupt at the start of the next second.
fn arm(clock: &IoMem) {
    clock.write32(INTERRUPT_CLEAR, 1);
    clock.write32(MATCH, clock.read32(DATA).wrapping_add(1));
    clock.write32(INTERRUPT_MASK, 1);
}

pub fn interrupt_line_wakes_a_task() -> Result<(), String> {
    // A driver for the clock's alarm, entirely in safe code: a task that
    // sleeps on the interrupt line, and on each interrupt quiets the
    // device and sets the alarm for the next second.
    const WANTED: u64 = 2;
    let Some(clock) = find_clock() else {
        return no_clock();
    };
    let registers = IoMem::claim(clock.registers, 0x1000)
        .map_err(|e| alloc::format!("claiming the clock: {e:?}"))?;
    let line = IrqLine::spi(clock.interrupt, clock.level_triggered)
        .map_err(|e| alloc::format!("taking the clock's interrupt: {e:?}"))?;
    check!(
        IrqLine::spi(clock.interrupt, clock.level_triggered).err() == Some(IrqError::Busy),
        "the same line was handed out twice"
    );
    check!(
        IrqLine::spi(5000, true).err() == Some(IrqError::NoController),
        "a line the controller does not have was handed out"
    );

    let count = Arc::new(AtomicU64::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let driver = {
        let (count, stop) = (count.clone(), stop.clone());
        kestrel_sched::spawn("clock driver", move || {
            arm(&registers);
            while !stop.load(Ordering::Relaxed) {
                let arrived = line.wait();
                // The line is level-triggered: the device has to be
                // quietened before the line is listened to again.
                arm(&registers);
                count.fetch_add(arrived, Ordering::Relaxed);
            }
            registers.write32(INTERRUPT_MASK, 0);
            registers.write32(INTERRUPT_CLEAR, 1);
            // Dropping the line masks it and frees its slot.
        })
        .ok_or_else(|| String::from("out of memory"))?
    };

    let arrived = wait_until(Duration::from_secs(10), || {
        count.load(Ordering::Relaxed) >= WANTED
    });
    stop.store(true, Ordering::Relaxed);
    check!(
        arrived,
        "only {} interrupts arrived in 10 s",
        count.load(Ordering::Relaxed)
    );
    // The driver sees `stop` after its next interrupt, a second away.
    driver.join();

    // The driver task has dropped the line; it can be taken again.
    let again = IrqLine::spi(clock.interrupt, clock.level_triggered);
    check!(again.is_ok(), "the released line gave {:?}", again.err());
    Ok(())
}

pub fn device_memory() -> Result<(), String> {
    // Memory the kernel must never hand out as device registers.
    let kernel = boot::boot_info().kernel_phys_base as usize;
    let controller = boot::device_tree()
        .and_then(|tree| tree.compatible("arm,gic-v3"))
        .and_then(|node| node.reg().next())
        .map(|(address, _)| address as usize);
    let refused = [
        (Some(kernel), "kernel image"),
        (Some(kernel + 0x100_0000), "ordinary RAM"),
        (controller, "interrupt controller"),
    ];
    for (paddr, why) in refused {
        let Some(paddr) = paddr else {
            continue;
        };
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
        IoMem::claim(0x1000, 0).err() == Some(IoError::BadRange),
        "an empty range was accepted"
    );

    let Some(clock) = find_clock() else {
        return no_clock();
    };
    let registers = IoMem::claim(clock.registers, 0x1000)
        .map_err(|e| alloc::format!("claiming the clock: {e:?}"))?;
    check!(
        IoMem::claim(clock.registers + 0x100, 8).err() == Some(IoError::Busy),
        "registers inside a held range were handed out"
    );

    // The identification registers hold one byte each. The part number is
    // 0x031 and every device of this family ends in the same four bytes.
    let identity: [u32; 8] =
        core::array::from_fn(|index| registers.read32(IDENTITY + 4 * index) & 0xFF);
    check!(
        identity[0] == 0x31 && identity[1] & 0xF == 0 && identity[4..] == [0x0D, 0xF0, 0x05, 0xB1],
        "the clock identifies itself as {:x?}",
        identity
    );
    // A register that holds what is written to it.
    let old = registers.read32(MATCH);
    registers.write32(MATCH, 0x1234_5678);
    let read = registers.read32(MATCH);
    registers.write32(MATCH, old);
    check!(read == 0x1234_5678, "the match register read {:#x}", read);

    drop(registers);
    check!(
        IoMem::claim(clock.registers, 0x1000).is_ok(),
        "a released range stayed busy"
    );
    Ok(())
}

pub fn interrupt_wakes_a_future() -> Result<(), String> {
    // The clock's alarm again, this time awaited by a future.
    let Some(clock) = find_clock() else {
        return no_clock();
    };
    let registers = IoMem::claim(clock.registers, 0x1000)
        .map_err(|e| alloc::format!("claiming the clock: {e:?}"))?;
    let line = IrqLine::spi(clock.interrupt, clock.level_triggered)
        .map_err(|e| alloc::format!("taking the clock's interrupt: {e:?}"))?;
    let handle = spawn(async move {
        arm(&registers);
        let seen = interrupt(&line).await;
        registers.write32(INTERRUPT_MASK, 0);
        registers.write32(INTERRUPT_CLEAR, 1);
        seen
    });
    let finished = wait_until(Duration::from_secs(10), || handle.is_finished());
    check!(finished, "the future did not see an interrupt in 10 s");
    let seen = block_on(handle);
    check!(seen >= 1, "the future counted {} interrupts", seen);
    Ok(())
}

pub fn claims_end_with_their_domain() -> Result<(), String> {
    use kestrel_core::sync::SpinLock;
    use kestrel_domain::Domain;

    let Some(clock) = find_clock() else {
        return no_clock();
    };
    let (registers, interrupt, level) = (clock.registers, clock.interrupt, clock.level_triggered);
    // A driver claims the clock's registers and interrupt line, and
    // smuggles the register handle out to the kernel.
    let smuggled: Arc<SpinLock<Option<Arc<IoMem>>>> = Arc::new(SpinLock::new(None));
    let domain = Domain::new("clock driver");
    let inside = smuggled.clone();
    let claimed = domain.call(move || {
        let (Ok(memory), Ok(line)) = (
            IoMem::claim(registers, 0x1000),
            IrqLine::spi(interrupt, level),
        ) else {
            return false;
        };
        core::mem::forget(line);
        *inside.lock() = Some(kestrel_core::mm::in_kernel_heap(|| Arc::new(memory)));
        true
    });
    check!(
        matches!(claimed, Ok(true)),
        "the driver could not claim its device"
    );
    check!(
        IoMem::claim(registers, 0x1000).err() == Some(IoError::Busy)
            && IrqLine::spi(interrupt, level).err() == Some(IrqError::Busy),
        "the driver's claims are not held"
    );

    // The driver fails: its claims go with it.
    let _ = domain.call(|| panic!("the driver fails"));
    let memory = IoMem::claim(registers, 0x1000);
    let line = IrqLine::spi(interrupt, level);
    check!(
        memory.is_ok() && line.is_ok(),
        "the device stayed claimed after its driver ended: {:?} {:?}",
        memory.as_ref().err(),
        line.as_ref().err()
    );

    // The handle that got out is dead, and dropping it does not release
    // the new driver's claim.
    let stale = smuggled.lock().take().ok_or("the handle did not get out")?;
    let probe = stale.clone();
    let used = kestrel_core::recover::catch(move || probe.read32(DATA));
    check!(
        used.is_err_and(|fault| fault.message().contains("revoked")),
        "a revoked register handle still worked"
    );
    drop(stale);
    check!(
        IoMem::claim(registers, 0x1000).err() == Some(IoError::Busy),
        "dropping a revoked handle released somebody else's claim"
    );
    drop((memory, line));
    Ok(())
}
