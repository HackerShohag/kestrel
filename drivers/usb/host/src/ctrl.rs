// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2008 Intel Corp.

// Translated in part from Linux 7.3.5's drivers/usb/host/xhci.c, xhci-ring.c
// and xhci-mem.c (GPL-2.0-only), onto kestrel-rfl.

//! The controller: starting and stopping it, the commands it is given and
//! the events it answers with.
//!
//! Commands go one at a time, each with a caller that waits. One that is
//! not answered in time is aborted. If even that fails the controller counts
//! as dead: nothing more is asked of it.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use kernel::device;
use kernel::dma::{Coherent, DmaDevice};
use kernel::error::code::{EIO, ENODEV, ENOSPC, ESHUTDOWN, ETIMEDOUT};
use kernel::prelude::*;
use kernel::sync::aref::ARef;
use kernel::sync::{Mutex, SpinLock, WaitQueue};
use kernel::time::{Delta, Instant, Monotonic};

use crate::regs::{Registers, command, command_ring, interrupter, ir, op, status};
use crate::ring::{EventRing, RING_TRBS, Ring, Span};
use crate::trb::{Code, Trb, kind};

/// How long the controller may take to halt or to start
/// (`XHCI_MAX_HALT_USEC`).
const HALT_TIMEOUT: Delta = Delta::from_millis(32);
/// How long a reset may take (`XHCI_RESET_LONG_USEC`).
const RESET_TIMEOUT: Delta = Delta::from_secs(10);
/// How long a command may take (`XHCI_CMD_DEFAULT_TIMEOUT`).
const COMMAND_TIMEOUT: Delta = Delta::from_secs(5);
/// How long the command ring may take to stop.
const ABORT_TIMEOUT: Delta = Delta::from_secs(5);
/// How long the event about that may take after it.
const STOPPED_TIMEOUT: Delta = Delta::from_secs(2);
/// How long the driver may be out of reach of its supervisor.
const SLICE: Delta = Delta::from_millis(250);
/// The least time between interrupts, in units of 250 ns
/// (`imod_interval`: 40 µs).
const MODERATION: u32 = 160;
/// The page size the controller is used with.
const PAGE: usize = 4096;
/// Events handled before the controller is told of it.
const BATCH: usize = RING_TRBS / 2;

/// Where the command that was sent last is.
enum Sent {
    Nothing,
    Waiting(Span),
    /// Answered with this event.
    Done(Trb),
}

struct Commands {
    ring: Ring,
    sent: Sent,
    /// The controller said that it stopped the ring.
    stopped: bool,
}

/// Pages the controller wants for itself.
struct Scratchpads {
    /// Where they are.
    array: Coherent<[u8]>,
    _pages: Vec<Coherent<[u8]>>,
}

/// What is told of events other than answers to commands, from the
/// interrupt handler, where it must not wait.
pub trait Listener: Send + Sync {
    /// Something changed at port `port`, counted from 1.
    fn port(&self, port: u8);
    /// A transfer ended, or a part of it.
    fn transfer(&self, event: &Trb);
}

/// A controller (`struct xhci_hcd`).
pub struct Ctrl {
    dev: ARef<device::Device>,
    dma: DmaDevice,
    pub registers: Registers,
    /// Held by who has a command under way.
    turn: Mutex<()>,
    commands: SpinLock<Commands>,
    answered: WaitQueue,
    events: SpinLock<EventRing>,
    /// Where the context of each slot's device is; entry 0 is that of the
    /// scratchpads.
    contexts: Coherent<[u8]>,
    scratchpads: Option<Scratchpads>,
    listener: SpinLock<Option<Arc<dyn Listener>>>,
    /// The interrupt says itself that it was taken (`ip_autoclear`).
    auto_clear: AtomicBool,
    dead: AtomicBool,
}

impl Ctrl {
    /// Take over the controller with `registers`, whatever it is doing, and
    /// reset it (`xhci_gen_setup`).
    pub fn new(dev: ARef<device::Device>, dma: DmaDevice, registers: Registers) -> Result<Ctrl> {
        halt(&dev, &registers)?;
        reset(&dev, &registers)?;
        if registers.read_op(op::PAGE_SIZE)? & 1 == 0 {
            kernel::dev_err!(&*dev, "no support for pages of 4 KiB\n");
            return Err(ENODEV);
        }
        let layout = registers.layout;
        let contexts: Coherent<[u8]> = dma.zeroed_slice((usize::from(layout.slots) + 1) * 8)?;
        let scratchpads = Scratchpads::new(&dma, layout.scratchpads)?;
        if let Some(pads) = &scratchpads {
            contexts.write_bytes(0, &pads.array.dma_address().to_le_bytes())?;
        }
        Ok(Ctrl {
            turn: Mutex::__new(()),
            commands: SpinLock::__new(Commands {
                ring: Ring::new(&dma)?,
                sent: Sent::Nothing,
                stopped: false,
            }),
            answered: WaitQueue::new(),
            events: SpinLock::__new(EventRing::new(&dma)?),
            contexts,
            scratchpads,
            listener: SpinLock::__new(None),
            auto_clear: AtomicBool::new(false),
            dead: AtomicBool::new(false),
            dev,
            dma,
            registers,
        })
    }

    /// The device, for messages.
    pub fn dev(&self) -> &device::Device {
        &self.dev
    }

    pub fn dma(&self) -> &DmaDevice {
        &self.dma
    }

    /// Tell the controller where everything is and let it run (`xhci_init`,
    /// `xhci_run`). `auto_clear` says that its interrupts are messages.
    pub fn start(&self, auto_clear: bool) -> Result {
        self.auto_clear.store(auto_clear, Ordering::Relaxed);
        let registers = &self.registers;
        let base = registers.layout.operational;
        let config = registers.read_op(op::CONFIG)? & !0xff;
        registers.write_op(op::CONFIG, config | u32::from(registers.layout.slots))?;
        let start = self.commands.lock().ring.start();
        registers.write64(base + op::COMMAND_RING, start)?;
        registers.write64(base + op::CONTEXTS, self.contexts.dma_address())?;
        // Devices that wake up by themselves say so.
        let notifications = registers.read_op(op::NOTIFICATIONS)? & !0xffff;
        registers.write_op(op::NOTIFICATIONS, notifications | 1 << 1)?;

        let interrupter = registers.layout.interrupter();
        let (table, dequeue) = {
            let events = self.events.lock();
            (events.table(), events.dequeue())
        };
        let size = registers.read32(interrupter + ir::TABLE_SIZE)? & !0xffff;
        registers.write32(interrupter + ir::TABLE_SIZE, size | 1)?;
        registers.write64(interrupter + ir::TABLE, table)?;
        registers.write64(interrupter + ir::DEQUEUE, dequeue)?;
        let moderation = registers.read32(interrupter + ir::MODERATION)? & !0xffff;
        registers.write32(interrupter + ir::MODERATION, moderation | MODERATION)?;

        // Interrupts are on before it runs.
        let value = registers.read_op(op::COMMAND)?;
        registers.write_op(op::COMMAND, value | command::INTERRUPTS)?;
        let management = registers.read32(interrupter + ir::MANAGEMENT)?;
        registers.write32(
            interrupter + ir::MANAGEMENT,
            management & !interrupter::PENDING | interrupter::ENABLE,
        )?;
        let value = registers.read_op(op::COMMAND)?;
        registers.write_op(op::COMMAND, value | command::RUN)?;
        let started = wait(registers, op::STATUS, status::HALTED, 0, HALT_TIMEOUT);
        started.inspect_err(|_| {
            kernel::dev_err!(&*self.dev, "Host took too long to start\n");
            let _ = halt(&self.dev, registers);
        })
    }

    /// Let it do nothing more (`xhci_stop`).
    pub fn stop(&self) {
        self.set_listener(None);
        self.dead.store(true, Ordering::Release);
        self.answered.wake_all();
        // Both say themselves what fails.
        if halt(&self.dev, &self.registers).is_ok() {
            let _ = reset(&self.dev, &self.registers);
        }
    }

    pub fn is_dead(&self) -> bool {
        self.dead.load(Ordering::Acquire)
    }

    /// `xhci_hc_died`.
    fn died(&self) {
        if !self.dead.swap(true, Ordering::AcqRel) {
            kernel::dev_err!(
                &*self.dev,
                "xHCI host controller not responding, assume dead\n"
            );
        }
        self.answered.wake_all();
    }

    /// It does not do as it is told: nothing more is asked of it.
    pub fn give_up(&self) {
        // It says itself what fails.
        let _ = halt(&self.dev, &self.registers);
        self.died();
    }

    /// Who hears of events from now on.
    pub fn set_listener(&self, listener: Option<Arc<dyn Listener>>) {
        let old = core::mem::replace(&mut *self.listener.lock(), listener);
        drop(old);
    }

    /// Ring the doorbell of an endpoint (`xhci_ring_ep_doorbell`); slot 0
    /// and target 0 are the command ring.
    pub fn ring(&self, slot: u8, target: u8) -> Result {
        let doorbell = self.registers.layout.doorbell(slot)?;
        self.registers.write32(doorbell, target.into())
    }

    /// Give the controller a command and wait for the event that answers
    /// it, whose code says what came of it.
    pub fn command(&self, trb: Trb) -> Result<Trb> {
        let _turn = self.turn.lock();
        if self.is_dead() {
            return Err(ESHUTDOWN);
        }
        {
            let mut commands = self.commands.lock();
            let span = commands.ring.enqueue(&[trb])?;
            commands.sent = Sent::Waiting(span);
            commands.stopped = false;
        }
        self.ring(0, 0)?;
        match self.answer(COMMAND_TIMEOUT) {
            Some(answer) => answer,
            None => self.abort(trb),
        }
    }

    /// Wait until an event makes `condition` true, `timeout` at most.
    ///
    /// A device may take as long to answer as a driver's call may last. As
    /// this has an end of its own it does not count as hanging. It is done
    /// in slices, so that the driver can be stopped meanwhile.
    fn wait_for<R>(&self, timeout: Delta, mut condition: impl FnMut() -> Option<R>) -> Option<R> {
        // The host's clock stands still while it waits.
        let slice = if cfg!(target_os = "none") {
            SLICE
        } else {
            timeout
        };
        let mut left = timeout.as_nanos();
        while left > 0 {
            let wait = || self.answered.wait_until_timeout(slice, &mut condition);
            if let Some(result) = kernel::isolation::outside(wait) {
                return Some(result);
            }
            left -= slice.as_nanos();
        }
        None
    }

    /// Wait for the answer; `None` if there is none in time.
    fn answer(&self, timeout: Delta) -> Option<Result<Trb>> {
        self.wait_for(timeout, || {
            if let Sent::Done(event) = self.commands.lock().sent {
                return Some(Ok(event));
            }
            self.is_dead().then_some(Err(ESHUTDOWN))
        })
    }

    /// `xhci_abort_cmd_ring`: the answer, if it still came, or `ETIMEDOUT`.
    fn abort(&self, trb: Trb) -> Result<Trb> {
        kernel::dev_warn!(&*self.dev, "command {} timed out\n", trb.kind());
        // If the ring stops before the register is written, this becomes the
        // place to go on from.
        let next = self.commands.lock().ring.resume();
        let register = self.registers.layout.operational + op::COMMAND_RING;
        self.registers
            .write64(register, next | command_ring::ABORT)?;
        let running = command_ring::RUNNING;
        let stopped = wait(&self.registers, op::COMMAND_RING, running, 0, ABORT_TIMEOUT);
        if stopped.is_err() {
            kernel::dev_err!(&*self.dev, "Abort failed to stop command ring\n");
            self.give_up();
            return Err(ESHUTDOWN);
        }
        // Some controllers never say that it stopped.
        self.wait_for(STOPPED_TIMEOUT, || {
            (self.commands.lock().stopped || self.is_dead()).then_some(())
        });
        let mut commands = self.commands.lock();
        match core::mem::replace(&mut commands.sent, Sent::Nothing) {
            Sent::Done(event) if event.code() != Code::ABORTED => Ok(event),
            Sent::Waiting(span) => {
                commands.ring.retire(span);
                Err(ETIMEDOUT)
            }
            _ => Err(ETIMEDOUT),
        }
    }

    /// A slot for a device (`xhci_alloc_dev`).
    pub fn enable_slot(&self) -> Result<u8> {
        let event = self.command(Trb::new(kind::ENABLE_SLOT))?;
        match (event.code(), event.slot()) {
            (Code::SUCCESS, slot) if slot != 0 && slot <= self.registers.layout.slots => Ok(slot),
            (Code::NO_SLOTS, _) => {
                kernel::dev_err!(&*self.dev, "no slots left for more devices\n");
                Err(ENOSPC)
            }
            (code, slot) => {
                kernel::dev_err!(&*self.dev, "slot {} enabled with {:?}\n", slot, code);
                Err(EIO)
            }
        }
    }

    /// Give slot `slot` back (`xhci_disable_slot`).
    pub fn disable_slot(&self, slot: u8) -> Result {
        let answer = self.command(Trb::command(kind::DISABLE_SLOT, slot, 0));
        // The controller uses the context until it says otherwise, so on an
        // error it stays known.
        if answer?.code() == Code::SUCCESS {
            self.set_context(slot, 0)
        } else {
            Err(EIO)
        }
    }

    /// The context of slot `slot`'s device is at `address`; 0 for none.
    pub fn set_context(&self, slot: u8, address: u64) -> Result {
        if slot == 0 {
            return Err(kernel::error::code::EINVAL);
        }
        self.contexts
            .write_bytes(usize::from(slot) * 8, &address.to_le_bytes())
    }

    /// Take the interrupt (`xhci_irq`): whether it was the controller's.
    pub fn interrupt(&self) -> bool {
        self.take_interrupt().unwrap_or(false)
    }

    fn take_interrupt(&self) -> Result<bool> {
        let registers = &self.registers;
        let value = registers.read_op(op::STATUS)?;
        if value == !0 {
            self.died();
            return Err(ENODEV);
        }
        if value & status::INTERRUPT == 0 {
            return Ok(false);
        }
        if value & (status::ERROR | status::FATAL) != 0 {
            let what = if value & status::ERROR != 0 {
                "Controller"
            } else {
                "System"
            };
            kernel::dev_warn!(&*self.dev, "WARNING: Host {} Error\n", what);
            self.give_up();
            return Ok(true);
        }
        // All of these are cleared by writing 1, so only this one is.
        registers.write_op(op::STATUS, status::INTERRUPT)?;
        let interrupter = registers.layout.interrupter();
        if !self.auto_clear.load(Ordering::Relaxed) {
            let management = registers.read32(interrupter + ir::MANAGEMENT)?;
            registers.write32(
                interrupter + ir::MANAGEMENT,
                management | interrupter::PENDING,
            )?;
            registers.read32(interrupter + ir::MANAGEMENT)?;
        }
        loop {
            let mut batch = Vec::new();
            let dequeue = {
                let mut events = self.events.lock();
                while batch.len() < BATCH
                    && let Some(event) = events.take()?
                {
                    batch.push(event);
                }
                events.dequeue()
            };
            let last = batch.len() < BATCH;
            // Only the last one lets the next interrupt come.
            let busy = if last { interrupter::HANDLER_BUSY } else { 0 };
            for event in &batch {
                self.event(event);
            }
            registers.write64(interrupter + ir::DEQUEUE, dequeue | busy)?;
            if last {
                return Ok(true);
            }
        }
    }

    /// `xhci_handle_event_trb`.
    fn event(&self, event: &Trb) {
        match event.kind() {
            kind::COMMAND_COMPLETION => self.command_done(event),
            kind::PORT_STATUS | kind::TRANSFER_EVENT => {
                let listener = self.listener.lock().clone();
                match listener {
                    Some(listener) if event.kind() == kind::PORT_STATUS => {
                        listener.port(event.port())
                    }
                    Some(listener) => listener.transfer(event),
                    None => {}
                }
            }
            kind::DEVICE_NOTIFICATION => {}
            kind::CONTROLLER_EVENT => {
                kernel::dev_warn!(&*self.dev, "the controller reports {:?}\n", event.code())
            }
            other => kernel::dev_warn!(&*self.dev, "ERROR unknown event type {}\n", other),
        }
    }

    /// `handle_cmd_completion`.
    fn command_done(&self, event: &Trb) {
        let mut commands = self.commands.lock();
        if event.code() == Code::RING_STOPPED {
            commands.stopped = true;
        } else {
            let position = commands.ring.position(event.parameter);
            match (&commands.sent, position) {
                (Sent::Waiting(span), Some(position)) if span.index_of(position).is_some() => {
                    let span = *span;
                    commands.ring.retire(span);
                    commands.sent = Sent::Done(*event);
                }
                _ => {
                    drop(commands);
                    kernel::dev_warn!(&*self.dev, "ERROR mismatched command completion event\n");
                    return;
                }
            }
        }
        drop(commands);
        self.answered.wake_all();
    }

    /// Whether the controller asked for pages of its own.
    pub fn has_scratchpads(&self) -> bool {
        self.scratchpads.is_some()
    }
}

impl Scratchpads {
    /// `scratchpad_alloc`.
    fn new(dma: &DmaDevice, count: usize) -> Result<Option<Scratchpads>> {
        if count == 0 {
            return Ok(None);
        }
        let array: Coherent<[u8]> = dma.zeroed_slice(count * 8)?;
        let mut pages = Vec::with_capacity(count);
        for index in 0..count {
            let page: Coherent<[u8]> = dma.zeroed_slice(PAGE)?;
            array.write_bytes(index * 8, &page.dma_address().to_le_bytes())?;
            pages.push(page);
        }
        Ok(Some(Scratchpads {
            array,
            _pages: pages,
        }))
    }
}

/// `xhci_halt`.
pub fn halt(dev: &device::Device, registers: &Registers) -> Result {
    let value = registers.read_op(op::COMMAND)?;
    let off = command::RUN | command::INTERRUPTS | command::HOST_ERRORS | command::WRAP_EVENTS;
    registers.write_op(op::COMMAND, value & !off)?;
    let halted = status::HALTED;
    wait(registers, op::STATUS, halted, halted, HALT_TIMEOUT)
        .inspect_err(|error| kernel::dev_warn!(dev, "Host halt failed, {:?}\n", error))
}

/// `xhci_reset`, of a halted controller.
fn reset(dev: &device::Device, registers: &Registers) -> Result {
    let value = registers.read_op(op::COMMAND)?;
    registers.write_op(op::COMMAND, value | command::RESET)?;
    // Intel's controllers must be left alone for a moment.
    pause(Delta::from_millis(1));
    wait(registers, op::COMMAND, command::RESET, 0, RESET_TIMEOUT)
        // It takes no writes before it is ready.
        .and_then(|()| wait(registers, op::STATUS, status::NOT_READY, 0, RESET_TIMEOUT))
        .inspect_err(|error| kernel::dev_err!(dev, "Host reset failed, {:?}\n", error))
}

/// Wait until the bits `mask` of an operational register are `value`
/// (`xhci_handshake`), for `timeout` at most.
pub fn wait(
    registers: &Registers,
    register: usize,
    mask: u32,
    value: u32,
    timeout: Delta,
) -> Result {
    let offset = registers.layout.operational + register;
    wait_at(registers, offset, mask, value, timeout)
}

/// The same for any register.
pub fn wait_at(
    registers: &Registers,
    offset: usize,
    mask: u32,
    value: u32,
    timeout: Delta,
) -> Result {
    let start = Instant::<Monotonic>::now();
    loop {
        let late = start.elapsed().as_nanos() > timeout.as_nanos();
        let now = registers.read32(offset)?;
        if now == !0 {
            return Err(ENODEV);
        }
        if now & mask == value {
            return Ok(());
        }
        if late {
            return Err(ETIMEDOUT);
        }
        pause(Delta::from_micros(100));
    }
}

/// Sleep. The waits here have an end of their own, so they do not count as
/// a driver that hangs.
fn pause(time: Delta) {
    kernel::isolation::outside(|| kernel::time::delay::fsleep(time));
}
