// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Interrupt vectors, their dispatch, and device interrupt lines.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering};
use core::task::{Context, Poll, Waker};

use crate::arch::{apic, ioapic};
use crate::sync::SpinLock;
use crate::task::{self, Task};
use crate::{acpi, cpu};

/// First vector of the remapped legacy interrupt controllers. Their lines
/// are masked; only spurious interrupts can arrive here.
pub(crate) const VECTOR_LEGACY_BASE: u8 = 32;
/// First vector available to devices.
pub(crate) const VECTOR_DEVICE_BASE: u8 = 48;
/// Local APIC timer.
pub(crate) const VECTOR_TIMER: u8 = 0xF0;
/// Wakes a halted CPU so that it looks at its run queue.
pub(crate) const VECTOR_RESCHEDULE: u8 = 0xF1;
/// Asks a CPU to flush its translation cache.
pub(crate) const VECTOR_TLB_FLUSH: u8 = 0xF2;
/// Stops a CPU for good; sent on panic.
pub(crate) const VECTOR_HALT: u8 = 0xF3;
/// Local APIC spurious interrupt.
pub(crate) const VECTOR_SPURIOUS: u8 = 0xFF;

/// Handle interrupt `vector`. Called from trap entry with interrupts masked.
pub(crate) fn handle(vector: u8) {
    dispatch(vector);
    task::note_quiescent();
}

fn dispatch(vector: u8) {
    match vector {
        VECTOR_TIMER => {
            apic::end_of_interrupt();
            crate::time::on_event(true);
            crate::task::on_tick();
        }
        // Another CPU queued work for this one: let the policy look.
        VECTOR_RESCHEDULE => {
            apic::end_of_interrupt();
            crate::time::on_event(false);
            crate::task::on_tick();
        }
        VECTOR_TLB_FLUSH => {
            let irq = crate::sync::IrqGuard::new();
            crate::mm::vm::handle_flush_request(crate::cpu::local(&irq));
            apic::end_of_interrupt();
        }
        VECTOR_HALT => crate::arch::halt_loop(),
        // Spurious interrupts are not acknowledged.
        VECTOR_SPURIOUS => {}
        VECTOR_LEGACY_BASE..VECTOR_DEVICE_BASE => {}
        VECTOR_DEVICE_BASE..VECTOR_TIMER => {
            handle_device(vector);
            apic::end_of_interrupt();
        }
        _ => {
            crate::warn!("unexpected interrupt on vector {}", vector);
            apic::end_of_interrupt();
        }
    }
}

/// Why an interrupt line could not be set up.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IrqError {
    /// Somebody already holds the line.
    Busy,
    /// Every device vector is in use.
    NoVector,
    /// No interrupt controller serves the line.
    NoController,
}

const DEVICE_VECTORS: usize = (VECTOR_TIMER - VECTOR_DEVICE_BASE) as usize;

/// Who to tell when an interrupt arrives.
enum Waiter {
    /// A task blocked in [`IrqLine::wait`].
    Task(Arc<Task>),
    /// A future polling [`IrqLine::poll_wait`].
    Waker(Waker),
}

struct Line {
    vector: u8,
    /// Global system interrupt the line is wired to.
    gsi: u32,
    level_triggered: bool,
    /// Interrupts that arrived and were not collected yet.
    pending: AtomicU64,
    /// The task to wake when one arrives.
    waiter: SpinLock<Option<Waiter>>,
}

static LINES: SpinLock<[Option<Arc<Line>>; DEVICE_VECTORS]> =
    SpinLock::new([const { None }; DEVICE_VECTORS]);

/// A device interrupt line, delivered to a task.
///
/// The interrupt handler itself stays in the core and does the minimum:
/// count the interrupt and wake the task blocked in [`IrqLine::wait`]. The
/// driver's work happens in that task, in safe code. Dropping the handle
/// masks the line and frees its vector.
pub struct IrqLine {
    line: Arc<Line>,
}

impl IrqLine {
    /// Take the legacy (ISA) interrupt line `irq`, routed as the firmware
    /// tables describe.
    pub fn isa(irq: u8) -> Result<IrqLine, IrqError> {
        let route = acpi::madt().isa_route(irq);
        let boot_cpu = cpu::get(0).expect("the boot CPU exists");
        let line = {
            let mut lines = LINES.lock();
            if lines.iter().flatten().any(|line| line.gsi == route.gsi) {
                return Err(IrqError::Busy);
            }
            let slot = lines
                .iter()
                .position(Option::is_none)
                .ok_or(IrqError::NoVector)?;
            let line = Arc::new(Line {
                vector: VECTOR_DEVICE_BASE + slot as u8,
                gsi: route.gsi,
                level_triggered: route.level_triggered(),
                pending: AtomicU64::new(0),
                waiter: SpinLock::new(None),
            });
            lines[slot] = Some(line.clone());
            line
        };
        // Registered first, routed second: an interrupt can arrive as soon
        // as the line is unmasked.
        let routed = ioapic::route(
            line.gsi,
            line.vector,
            boot_cpu.apic_id.load(Ordering::Acquire),
            line.level_triggered,
            route.active_low(),
        );
        let handle = IrqLine { line };
        if !routed {
            // Dropping the handle unregisters the line again.
            return Err(IrqError::NoController);
        }
        ioapic::set_masked(handle.line.gsi, false);
        Ok(handle)
    }

    /// Collect the interrupts that arrived since the last call, without
    /// blocking.
    pub fn take(&self) -> u64 {
        self.line.pending.swap(0, Ordering::AcqRel)
    }

    /// Block the calling task until at least one interrupt has arrived, and
    /// return how many did since the last call.
    pub fn wait(&self) -> u64 {
        loop {
            let count = self.take();
            if count > 0 {
                return count;
            }
            // A level-triggered line was masked when it fired; the driver
            // has dealt with the device by the time it waits again.
            if self.line.level_triggered {
                ioapic::set_masked(self.line.gsi, false);
            }
            *self.line.waiter.lock() = Some(Waiter::Task(Task::current()));
            // An interrupt between the check above and the registration
            // found no waiter; look again before sleeping.
            if self.line.pending.load(Ordering::Acquire) == 0 {
                task::park();
            }
        }
    }
}

impl IrqLine {
    /// The asynchronous form of [`wait`](IrqLine::wait): ready with the
    /// number of interrupts since the last call, or pending with the
    /// context's waker registered to be called on the next interrupt.
    pub fn poll_wait(&self, context: &mut Context<'_>) -> Poll<u64> {
        let count = self.take();
        if count > 0 {
            return Poll::Ready(count);
        }
        if self.line.level_triggered {
            ioapic::set_masked(self.line.gsi, false);
        }
        *self.line.waiter.lock() = Some(Waiter::Waker(context.waker().clone()));
        // An interrupt between the check above and the registration found
        // no waiter; look again.
        match self.take() {
            0 => Poll::Pending,
            count => Poll::Ready(count),
        }
    }
}

impl Drop for IrqLine {
    fn drop(&mut self) {
        ioapic::set_masked(self.line.gsi, true);
        LINES.lock()[(self.line.vector - VECTOR_DEVICE_BASE) as usize] = None;
    }
}

/// Top half of a device interrupt.
fn handle_device(vector: u8) {
    let line = LINES.lock()[(vector - VECTOR_DEVICE_BASE) as usize].clone();
    let Some(line) = line else {
        crate::warn!("interrupt on unclaimed vector {}", vector);
        return;
    };
    // A level-triggered line stays asserted until the driver has serviced
    // the device; mask it so that it does not fire again right away.
    if line.level_triggered {
        ioapic::set_masked(line.gsi, true);
    }
    line.pending.fetch_add(1, Ordering::AcqRel);
    let waiter = line.waiter.lock().take();
    match waiter {
        Some(Waiter::Task(task)) => task.unpark(),
        // A waker runs code from outside the core, in interrupt context.
        // It can only do what safe code can do; if it blocks or takes long,
        // that is a bug in its executor, not a memory-safety problem.
        Some(Waiter::Waker(waker)) => waker.wake(),
        None => {}
    }
}
