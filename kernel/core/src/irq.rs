// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Interrupt dispatch and device interrupt lines.
//!
//! The architecture's entry code calls [`handle`] with the number of the
//! interrupt it took (a vector on x86-64, an interrupt identifier on
//! AArch64). What that number means is the architecture's business
//! (`arch::intc::classify`); what to do about it is decided here.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::task::{Context, Poll, Waker};

use crate::arch::intc;
use crate::cpu;
use crate::sync::SpinLock;
use crate::task::{self, Task};

/// What an interrupt is, as the architecture classifies it.
pub(crate) enum Interrupt {
    Timer,
    Reschedule,
    TlbFlush,
    Halt,
    /// A device line, by its slot in the line table.
    Device(usize),
    /// Nothing to do and nothing to acknowledge.
    Spurious,
    Unknown,
}

/// Handle interrupt `id`. Called from trap entry with interrupts masked.
pub(crate) fn handle(id: u32) {
    dispatch(id);
    task::note_quiescent();
}

fn dispatch(id: u32) {
    match intc::classify(id) {
        Interrupt::Timer => {
            intc::end_of_interrupt(id);
            crate::time::on_event(true);
            crate::task::on_tick();
        }
        // Another CPU queued work for this one: let the policy look.
        Interrupt::Reschedule => {
            intc::end_of_interrupt(id);
            crate::time::on_event(false);
            crate::task::on_tick();
        }
        Interrupt::TlbFlush => {
            let irq = crate::sync::IrqGuard::new();
            crate::mm::vm::handle_flush_request(cpu::local(&irq));
            intc::end_of_interrupt(id);
        }
        Interrupt::Halt => crate::arch::halt_loop(),
        Interrupt::Spurious => {}
        Interrupt::Device(slot) => {
            handle_device(slot);
            intc::end_of_interrupt(id);
        }
        Interrupt::Unknown => {
            crate::warn!("unexpected interrupt {}", id);
            intc::end_of_interrupt(id);
        }
    }
}

/// Why an interrupt line could not be set up.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IrqError {
    /// Somebody already holds the line.
    Busy,
    /// Every slot for device lines is in use.
    NoVector,
    /// No interrupt controller serves the line.
    NoController,
}

/// Who to tell when an interrupt arrives.
enum Waiter {
    /// A task blocked in [`IrqLine::wait`].
    Task(Arc<Task>),
    /// A future polling [`IrqLine::poll_wait`].
    Waker(Waker),
}

struct Line {
    /// The line's place in the table, which is how the architecture
    /// reports its interrupts.
    slot: usize,
    /// The line as the interrupt controller numbers it.
    source: u32,
    level_triggered: bool,
    /// Interrupts that arrived and were not collected yet.
    pending: AtomicU64,
    /// The task to wake when one arrives.
    waiter: SpinLock<Option<Waiter>>,
    /// The domain heap that claimed the line, or 0 for the kernel.
    owner: u64,
    /// Set when the line was taken away because its domain ended.
    revoked: AtomicBool,
}

static LINES: SpinLock<[Option<Arc<Line>>; intc::DEVICE_LINES]> =
    SpinLock::new([const { None }; intc::DEVICE_LINES]);

/// A device interrupt line, delivered to a task.
///
/// The interrupt handler itself stays in the core and does the minimum:
/// count the interrupt and wake the task blocked in [`IrqLine::wait`]. The
/// driver's work happens in that task, in safe code. Dropping the handle
/// masks the line and frees its slot.
pub struct IrqLine {
    line: Arc<Line>,
}

impl IrqLine {
    /// Register a line and route it to the boot CPU.
    fn claim(source: u32, level_triggered: bool, active_low: bool) -> Result<IrqLine, IrqError> {
        let boot_cpu = cpu::get(0).expect("the boot CPU exists");
        let line = {
            let mut lines = LINES.lock();
            if lines.iter().flatten().any(|line| line.source == source) {
                return Err(IrqError::Busy);
            }
            let slot = lines
                .iter()
                .position(Option::is_none)
                .ok_or(IrqError::NoVector)?;
            // Allocated under the table's lock, hence from the kernel
            // heap: the line outlives whoever claims it from a domain.
            let line = Arc::new(Line {
                slot,
                source,
                level_triggered,
                pending: AtomicU64::new(0),
                waiter: SpinLock::new(None),
                owner: crate::mm::domain_heap::current_owner(),
                revoked: AtomicBool::new(false),
            });
            lines[slot] = Some(line.clone());
            line
        };
        // Registered first, routed second: an interrupt can arrive as soon
        // as the line is unmasked.
        let routed = intc::route(
            line.source,
            line.slot,
            boot_cpu.hw_id.load(Ordering::Acquire),
            line.level_triggered,
            active_low,
        );
        let handle = IrqLine { line };
        if !routed {
            // Dropping the handle unregisters the line again.
            return Err(IrqError::NoController);
        }
        intc::set_line_masked(handle.line.source, false);
        Ok(handle)
    }

    /// Take the legacy (ISA) interrupt line `irq`, routed as the firmware
    /// tables describe.
    #[cfg(target_arch = "x86_64")]
    pub fn isa(irq: u8) -> Result<IrqLine, IrqError> {
        let route = intc::isa_route(irq);
        Self::claim(route.source, route.level_triggered, route.active_low)
    }

    /// Take shared peripheral interrupt `number` of the interrupt
    /// controller, as device trees count them (the first one is 0).
    #[cfg(target_arch = "aarch64")]
    pub fn spi(number: u32, level_triggered: bool) -> Result<IrqLine, IrqError> {
        /// Identifiers below this belong to the CPUs themselves.
        const SHARED_BASE: u32 = 32;
        let source = number
            .checked_add(SHARED_BASE)
            .ok_or(IrqError::NoController)?;
        Self::claim(source, level_triggered, false)
    }

    /// Panic if the line was taken away because the domain that claimed
    /// it ended.
    fn check(&self) {
        assert!(
            !self.line.revoked.load(Ordering::Acquire),
            "this interrupt line was revoked when the domain that claimed it ended"
        );
    }

    /// Collect the interrupts that arrived since the last call, without
    /// blocking.
    pub fn take(&self) -> u64 {
        self.check();
        self.line.pending.swap(0, Ordering::AcqRel)
    }

    /// Block the calling task until at least one interrupt has arrived, and
    /// return how many did since the last call.
    pub fn wait(&self) -> u64 {
        loop {
            self.check();
            let count = self.take();
            if count > 0 {
                return count;
            }
            // A level-triggered line was masked when it fired; the driver
            // has dealt with the device by the time it waits again.
            if self.line.level_triggered {
                intc::set_line_masked(self.line.source, false);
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
    /// Get ready to wait: return the interrupts that arrived since the last
    /// call, or with none, register the calling task to be woken by the
    /// next one and return 0. The caller then parks, in whatever way it
    /// likes (with a timeout, say), and calls this again when it wakes.
    pub fn arm(&self) -> u64 {
        self.check();
        let count = self.take();
        if count > 0 {
            return count;
        }
        if self.line.level_triggered {
            intc::set_line_masked(self.line.source, false);
        }
        *self.line.waiter.lock() = Some(Waiter::Task(Task::current()));
        // An interrupt between the check above and the registration found
        // no waiter; look again.
        self.take()
    }

    /// The asynchronous form of [`wait`](IrqLine::wait): ready with the
    /// number of interrupts since the last call, or pending with the
    /// context's waker registered to be called on the next interrupt.
    pub fn poll_wait(&self, context: &mut Context<'_>) -> Poll<u64> {
        self.check();
        let count = self.take();
        if count > 0 {
            return Poll::Ready(count);
        }
        if self.line.level_triggered {
            intc::set_line_masked(self.line.source, false);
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
        let mut lines = LINES.lock();
        // A revoked line's slot may hold somebody else's line by now.
        let slot = &mut lines[self.line.slot];
        if slot
            .as_ref()
            .is_some_and(|line| Arc::ptr_eq(line, &self.line))
        {
            intc::set_line_masked(self.line.source, true);
            *slot = None;
        }
    }
}

/// Take away every line that domain heap `owner` claimed: mask it, free
/// its slot, and wake whoever waits on it, who finds it revoked. Called
/// when the heap is destroyed.
pub(crate) fn revoke(owner: u64) {
    let mut revoked = alloc::vec::Vec::new();
    {
        let mut lines = LINES.lock();
        for slot in lines.iter_mut() {
            if slot.as_ref().is_some_and(|line| line.owner == owner)
                && let Some(line) = slot.take()
            {
                intc::set_line_masked(line.source, true);
                line.revoked.store(true, Ordering::Release);
                revoked.push(line);
            }
        }
    }
    for line in revoked {
        match line.waiter.lock().take() {
            Some(Waiter::Task(task)) => task.unpark(),
            Some(Waiter::Waker(waker)) => waker.wake(),
            None => {}
        }
    }
}

/// Top half of a device interrupt.
fn handle_device(slot: usize) {
    let line = LINES.lock().get(slot).cloned().flatten();
    let Some(line) = line else {
        crate::warn!("interrupt on unclaimed device line slot {}", slot);
        return;
    };
    // A level-triggered line stays asserted until the driver has serviced
    // the device; mask it so that it does not fire again right away.
    if line.level_triggered {
        intc::set_line_masked(line.source, true);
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
