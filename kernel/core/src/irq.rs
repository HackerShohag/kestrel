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

/// Interrupts nothing was set up for, since boot.
static UNEXPECTED: AtomicU64 = AtomicU64::new(0);

/// How many interrupts arrived that nothing was set up for: spurious
/// ones, or ones a device sent where it should not have.
pub fn unexpected_count() -> u64 {
    UNEXPECTED.load(Ordering::Relaxed)
}

fn dispatch(id: u32) {
    {
        let irq = crate::sync::IrqGuard::new();
        cpu::local(&irq).interrupts.fetch_add(1, Ordering::Release);
    }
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
            UNEXPECTED.fetch_add(1, Ordering::Relaxed);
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
    /// No interrupt controller serves the line, or (for MSI) the machine
    /// has no safe way to deliver message-signalled interrupts: on x86
    /// that takes interrupt remapping, on AArch64 the GIC's ITS, which the
    /// core does not drive yet.
    NoController,
    /// The device has no MSI capability.
    Unsupported,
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
    /// A wired line as the interrupt controller numbers it; `None` for a
    /// message-signalled one, which no controller masks.
    source: Option<u32>,
    level_triggered: bool,
    /// Interrupts that arrived and were not collected yet.
    pending: AtomicU64,
    /// The task to wake when one arrives.
    waiter: SpinLock<Option<Waiter>>,
    /// The domain heap that claimed the line, or 0 for the kernel.
    owner: u64,
    /// Set when the line was taken away because its domain ended.
    revoked: AtomicBool,
    /// What a message-signalled line has to give back.
    msi: Option<Msi>,
    /// The PCI function whose legacy pin this is, and this line's
    /// identifier, which the function remembers. Lines of several
    /// functions share a pin.
    intx: Option<(usize, u64)>,
    /// Handed an interrupt of a level-triggered source that it has not
    /// dealt with yet. The source stays masked while any line that shares
    /// it is.
    busy: AtomicBool,
    /// The next line that shares the source. Kept when this line leaves
    /// the chain, for an interrupt on its way through it.
    next: SpinLock<Option<Arc<Line>>>,
}

/// The lines of a slot, which share one source.
struct Chain(Option<Arc<Line>>);

impl Iterator for Chain {
    type Item = Arc<Line>;
    fn next(&mut self) -> Option<Arc<Line>> {
        let line = self.0.take()?;
        self.0 = line.next.lock().clone();
        Some(line)
    }
}

struct Msi {
    /// The PCI function, by its place in the core's list.
    function: usize,
    /// The MSI-X table entry, or `None` for MSI.
    entry: Option<usize>,
    /// This line's identifier, which the function remembers.
    id: u64,
    /// What the architecture made the message from.
    handle: usize,
}

/// Identifiers of the lines PCI functions remember.
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

impl Line {
    fn set_masked(&self, masked: bool) {
        if let Some(source) = self.source {
            intc::set_line_masked(source, masked);
        }
    }

    /// Stop the line's interrupts, or give back what its message was made
    /// of. Called with the line out of the table, which had it in `slot`.
    fn release(&self, slot: &Option<Arc<Line>>) {
        if let Some((function, id)) = self.intx {
            crate::pci::disable_intx(function, id);
        }
        match &self.msi {
            None if slot.is_none() => self.set_masked(true),
            // The others wait for this one no longer.
            None => unmask_unless_busy(slot),
            Some(msi) => {
                match msi.entry {
                    None => crate::pci::disable_msi(msi.function, msi.id),
                    Some(entry) => crate::pci::disable_msix_entry(msi.function, entry, msi.id),
                }
                intc::msi_release(msi.handle);
            }
        }
    }
}

/// Unmask the source of `slot`'s lines once each has dealt with the last
/// interrupt.
fn unmask_unless_busy(slot: &Option<Arc<Line>>) {
    if let Some(first) = slot
        && first.level_triggered
        && !Chain(slot.clone()).any(|line| line.busy.load(Ordering::Acquire))
    {
        first.set_masked(false);
    }
}

/// Take `line` out of `slot`'s chain. False if it is not in it.
fn unlink(slot: &mut Option<Arc<Line>>, line: &Arc<Line>) -> bool {
    if slot.as_ref().is_some_and(|first| Arc::ptr_eq(first, line)) {
        *slot = line.next.lock().clone();
        return true;
    }
    // Before the loop takes a lock: nothing orders the locks of two lines.
    let after = line.next.lock().clone();
    for before in Chain(slot.clone()) {
        let mut next = before.next.lock();
        if next.as_ref().is_some_and(|next| Arc::ptr_eq(next, line)) {
            *next = after;
            return true;
        }
    }
    false
}

/// Every device line, by slot: the first of those that share the slot's
/// source.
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
    /// Register a line and route it to the boot CPU. With `intx` (see
    /// [`Line`]) the source may have lines of other functions already.
    fn claim(
        source: u32,
        level_triggered: bool,
        active_low: bool,
        intx: Option<(usize, u64)>,
    ) -> Result<IrqLine, IrqError> {
        let boot_cpu = cpu::get(0).expect("the boot CPU exists");
        let line = {
            let mut lines = LINES.lock();
            let taken = lines.iter().position(|slot| {
                slot.as_ref()
                    .is_some_and(|line| line.source == Some(source))
            });
            let slot = match taken {
                Some(slot) => {
                    let shares = Chain(lines[slot].clone()).all(|line| {
                        line.level_triggered == level_triggered
                            && matches!((line.intx, intx), (Some(a), Some(b)) if a.0 != b.0)
                    });
                    if !shares {
                        return Err(IrqError::Busy);
                    }
                    slot
                }
                None => lines
                    .iter()
                    .position(Option::is_none)
                    .ok_or(IrqError::NoVector)?,
            };
            // The first line routes the source, before the table's lock
            // goes: whoever shares it finds it routed. An interrupt that
            // comes at once waits for the lock.
            if taken.is_none()
                && !intc::route(
                    source,
                    slot,
                    boot_cpu.hw_id.load(Ordering::Acquire),
                    level_triggered,
                    active_low,
                )
            {
                return Err(IrqError::NoController);
            }
            // Allocated under the table's lock, hence from the kernel
            // heap: the line outlives whoever claims it from a domain.
            let line = Arc::new(Line {
                slot,
                source: Some(source),
                level_triggered,
                pending: AtomicU64::new(0),
                waiter: SpinLock::new(None),
                owner: crate::mm::domain_heap::current_owner(),
                revoked: AtomicBool::new(false),
                msi: None,
                intx,
                busy: AtomicBool::new(false),
                next: SpinLock::new(lines[slot].take()),
            });
            lines[slot] = Some(line.clone());
            if taken.is_none() {
                line.set_masked(false);
            }
            line
        };
        Ok(IrqLine { line })
    }

    /// Take the legacy interrupt pin of PCI function `function`, routed as
    /// the firmware describes: level-triggered and shared with other
    /// functions' pins. Every line that shares it gets every interrupt,
    /// so its holder asks its device whether it was the one, and the pin
    /// stays masked until each has. `Busy` if the function's pin is taken.
    /// `NoController` where the routing is not known: on x86 it is in
    /// ACPI's `_PRT`, which takes an AML interpreter.
    pub fn intx(function: &crate::pci::PciFunction) -> Result<IrqLine, IrqError> {
        let (number, level_triggered) = function.intx().ok_or(IrqError::NoController)?;
        #[cfg(target_arch = "aarch64")]
        {
            let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
            let line =
                Self::shared_peripheral(number, level_triggered, Some((function.index(), id)))?;
            // From here on dropping the line gives the pin back.
            function.enable_intx(id).map_err(|_| IrqError::Busy)?;
            Ok(line)
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            let _ = (number, level_triggered);
            Err(IrqError::NoController)
        }
    }

    /// Take the MSI of PCI function `function`: one interrupt, delivered
    /// to the boot CPU, edge-triggered. The function has to master the
    /// bus for its messages to arrive.
    pub fn msi(function: &crate::pci::PciFunction) -> Result<IrqLine, IrqError> {
        Self::message(function, None)
    }

    /// Take MSI-X table entry `entry` of PCI function `function` (count
    /// them with `PciFunction::msix_entries`): one interrupt, delivered to
    /// the boot CPU, edge-triggered. The first such line turns MSI-X on
    /// with every other entry masked; MSI and MSI-X exclude each other.
    pub fn msix(function: &crate::pci::PciFunction, entry: usize) -> Result<IrqLine, IrqError> {
        Self::message(function, Some(entry))
    }

    /// A message-signalled line: MSI, or MSI-X entry `entry`.
    fn message(
        function: &crate::pci::PciFunction,
        entry: Option<usize>,
    ) -> Result<IrqLine, IrqError> {
        let boot_cpu = cpu::get(0).expect("the boot CPU exists");
        let requester = function.info().address.requester_id();
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let (line, message) = {
            let mut lines = LINES.lock();
            let slot = lines
                .iter()
                .position(Option::is_none)
                .ok_or(IrqError::NoVector)?;
            let message =
                intc::msi_compose(slot, boot_cpu.hw_id.load(Ordering::Acquire), requester)
                    .ok_or(IrqError::NoController)?;
            let line = Arc::new(Line {
                slot,
                source: None,
                level_triggered: false,
                pending: AtomicU64::new(0),
                waiter: SpinLock::new(None),
                owner: crate::mm::domain_heap::current_owner(),
                revoked: AtomicBool::new(false),
                msi: Some(Msi {
                    function: function.index(),
                    entry,
                    id,
                    handle: message.handle,
                }),
                intx: None,
                busy: AtomicBool::new(false),
                next: SpinLock::new(None),
            });
            lines[slot] = Some(line.clone());
            (line, message)
        };
        // From here on dropping the handle gives everything back.
        let handle = IrqLine { line };
        match entry {
            None => function.enable_msi(id, message.address, message.data),
            Some(entry) => {
                function.enable_msix_entry(id, entry, message.address, u32::from(message.data))
            }
        }
        .map_err(|error| match error {
            crate::io::IoError::Unsupported => IrqError::Unsupported,
            _ => IrqError::Busy,
        })?;
        Ok(handle)
    }

    /// Take the legacy (ISA) interrupt line `irq`, routed as the firmware
    /// tables describe.
    #[cfg(target_arch = "x86_64")]
    pub fn isa(irq: u8) -> Result<IrqLine, IrqError> {
        let route = intc::isa_route(irq);
        Self::claim(route.source, route.level_triggered, route.active_low, None)
    }

    /// Take shared peripheral interrupt `number` of the interrupt
    /// controller, as device trees count them (the first one is 0).
    #[cfg(target_arch = "aarch64")]
    pub fn spi(number: u32, level_triggered: bool) -> Result<IrqLine, IrqError> {
        Self::shared_peripheral(number, level_triggered, None)
    }

    #[cfg(target_arch = "aarch64")]
    fn shared_peripheral(
        number: u32,
        level_triggered: bool,
        intx: Option<(usize, u64)>,
    ) -> Result<IrqLine, IrqError> {
        /// Identifiers below this belong to the CPUs themselves.
        const SHARED_BASE: u32 = 32;
        let source = number
            .checked_add(SHARED_BASE)
            .ok_or(IrqError::NoController)?;
        Self::claim(source, level_triggered, false, intx)
    }

    /// Panic if the line was taken away because the domain that claimed
    /// it ended.
    fn check(&self) {
        assert!(
            !self.line.revoked.load(Ordering::Acquire),
            "this interrupt line was revoked when the domain that claimed it ended"
        );
    }

    /// A level-triggered source was masked when it fired. The driver has
    /// dealt with its device by the time it waits again: unmask the source
    /// if every other line that shares it has, too.
    fn ready(&self) {
        if !self.line.busy.load(Ordering::Acquire) {
            return;
        }
        let lines = LINES.lock();
        self.line.busy.store(false, Ordering::Release);
        let slot = &lines[self.line.slot];
        // A revoked line's slot may hold somebody else's line by now.
        if Chain(slot.clone()).any(|line| Arc::ptr_eq(&line, &self.line)) {
            unmask_unless_busy(slot);
        }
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
            self.ready();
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
        self.poll_next(context).map(|count| {
            count.expect("this interrupt line was revoked when the domain that claimed it ended")
        })
    }

    /// Like [`poll_wait`](IrqLine::poll_wait), for a task of the kernel's
    /// that waits on behalf of a domain: `None` once the line was taken
    /// away because the domain that claimed it ended.
    pub fn poll_next(&self, context: &mut Context<'_>) -> Poll<Option<u64>> {
        if self.line.revoked.load(Ordering::Acquire) {
            return Poll::Ready(None);
        }
        let count = self.line.pending.swap(0, Ordering::AcqRel);
        if count > 0 {
            return Poll::Ready(Some(count));
        }
        self.ready();
        *self.line.waiter.lock() = Some(Waiter::Waker(context.waker().clone()));
        // An interrupt between the check above and the registration found
        // no waiter, and neither did a revocation; look again.
        if self.line.revoked.load(Ordering::Acquire) {
            return Poll::Ready(None);
        }
        match self.line.pending.swap(0, Ordering::AcqRel) {
            0 => Poll::Pending,
            count => Poll::Ready(Some(count)),
        }
    }
}

impl Drop for IrqLine {
    fn drop(&mut self) {
        let mut lines = LINES.lock();
        // Not there if it was revoked.
        let slot = &mut lines[self.line.slot];
        if unlink(slot, &self.line) {
            self.line.release(slot);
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
            for line in Chain(slot.clone()).filter(|line| line.owner == owner) {
                unlink(slot, &line);
                line.release(slot);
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
    let first = {
        let lines = LINES.lock();
        let first = lines.get(slot).cloned().flatten();
        // A level-triggered source stays asserted until the driver has
        // serviced the device; mask it so that it does not fire again
        // right away.
        if let Some(first) = first.as_ref().filter(|line| line.level_triggered) {
            first.set_masked(true);
            for line in Chain(Some(first.clone())) {
                line.busy.store(true, Ordering::Release);
            }
        }
        first
    };
    if first.is_none() {
        crate::warn!("interrupt on unclaimed device line slot {}", slot);
        return;
    }
    for line in Chain(first) {
        line.pending.fetch_add(1, Ordering::AcqRel);
        let waiter = line.waiter.lock().take();
        match waiter {
            Some(Waiter::Task(task)) => task.unpark(),
            // A waker runs code from outside the core, in interrupt
            // context. It can only do what safe code can do; if it blocks
            // or takes long, that is a bug in its executor, not a
            // memory-safety problem.
            Some(Waiter::Waker(waker)) => waker.wake(),
            None => {}
        }
    }
}
