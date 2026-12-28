// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2008 Intel Corp.

// Translated in part from Linux 7.3.5's drivers/usb/host/xhci-ring.c
// (GPL-2.0-only), onto kestrel-rfl.

//! Transfers: what is put on an endpoint's ring for one, what the events
//! about it mean, and how an endpoint gets going again after an error.
//!
//! After an error the endpoint stands still at the transfer that failed.
//! That one is given back only when the controller has been moved past it,
//! by a work item, as commands are waited for. The transfers behind it stay
//! on the ring and go on afterwards. Giving a transfer up works the same
//! way, after the endpoint has been stopped. Until then its memory is the
//! controller's.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

use kernel::error::code::{
    EILSEQ, EINVAL, EIO, ENOENT, ENOSR, EOVERFLOW, EPIPE, EPROTO, ESHUTDOWN,
};
use kernel::prelude::*;
use kernel::sync::{Mutex, SpinLock};
use kernel::usb::ch9::CtrlRequest;
pub use kernel::usb::hcd::{Outcome, Piece};
use kernel::workqueue::{Queue, Work};

use crate::context::{DeviceContext, State as EndpointState};
use crate::ctrl::Ctrl;
use crate::ring::{Ring, Span};
use crate::trb::{Code, Trb, flag, kind};

/// The most data of a TRB, which must not cross a multiple of it
/// (`TRB_MAX_BUFF_SIZE`).
const TRB_DATA: u64 = 1 << 16;
/// How often a transfer is tried again after an error on the bus
/// (`MAX_SOFT_RETRY`).
const SOFT_RETRIES: u8 = 3;

/// Where endpoints are got going again. Not on the system queue: an item of
/// that may wait for a transfer which waits for this.
pub static REPAIRS: Queue = Queue::new("xhci-repair");

/// A control transfer (`xhci_queue_ctrl_tx`), with its data at `data`.
pub fn control(request: &CtrlRequest, data: u64, version: u16) -> Vec<Trb> {
    let length = u32::from(request.wLength);
    let mut setup = Trb::new(kind::SETUP);
    setup.parameter = u64::from_le_bytes(request.to_bytes());
    setup.status = 8;
    setup.control |= flag::IMMEDIATE;
    if version >= 0x100 && length != 0 {
        // Which way the data goes.
        setup.control |= if request.is_in() { 3 } else { 2 } << 16;
    }
    let mut trbs = alloc::vec![setup];
    if length != 0 {
        let mut stage = Trb::new(kind::DATA);
        stage.parameter = data;
        stage.status = length | td_size(0, length, length, true, 1, version);
        if request.is_in() {
            stage.control |= flag::SHORT_PACKET | flag::DIRECTION_IN;
        }
        trbs.push(stage);
    }
    let mut status = Trb::new(kind::STATUS);
    status.control |= flag::COMPLETION;
    if length == 0 || !request.is_in() {
        status.control |= flag::DIRECTION_IN;
    }
    trbs.push(status);
    trbs
}

/// A bulk or interrupt transfer of the memory in `pieces`, to the host if
/// `dir_in` (`xhci_queue_bulk_tx`). `packet` is the endpoint's packet size.
pub fn normal(pieces: &[Piece], dir_in: bool, packet: u16, version: u16) -> Result<Vec<Trb>> {
    if packet == 0 {
        return Err(EINVAL);
    }
    let total = pieces
        .iter()
        .try_fold(0u32, |sum, (_, length)| sum.checked_add(*length))
        .ok_or(EINVAL)?;
    let mut trbs = Vec::new();
    let mut sent = 0;
    for &(mut address, mut left) in pieces {
        while left != 0 {
            let length = left.min((TRB_DATA - address % TRB_DATA) as u32);
            let more = sent + length < total;
            // Or the ring's end could come in the middle of a packet, which
            // the controller cannot put together (`xhci_align_td`).
            if more && length % u32::from(packet) != 0 {
                return Err(EINVAL);
            }
            let mut trb = Trb::new(kind::NORMAL);
            trb.parameter = address;
            trb.status = length | td_size(sent, length, total, more, packet.into(), version);
            trb.control |= if more { flag::CHAIN } else { flag::COMPLETION };
            trbs.push(trb);
            sent += length;
            address += u64::from(length);
            left -= length;
        }
    }
    if trbs.is_empty() {
        // A packet without data.
        let mut trb = Trb::new(kind::NORMAL);
        trb.control |= flag::COMPLETION;
        trbs.push(trb);
    }
    if dir_in {
        for trb in &mut trbs {
            trb.control |= flag::SHORT_PACKET;
        }
    }
    Ok(trbs)
}

/// How much comes after a TRB, for its status word (`xhci_td_remainder`).
fn td_size(sent: u32, length: u32, total: u32, more: bool, packet: u32, version: u16) -> u32 {
    let left = if version < 0x100 {
        (total - sent) >> 10
    } else if !more || length == total {
        0
    } else {
        total.div_ceil(packet) - (sent + length) / packet
    };
    left.min(31) << 17
}

/// Called once the controller has nothing to do with the transfer any more.
/// It owns the transfer's memory until then. From the interrupt handler or a
/// work item: it must not wait.
pub type Done = Box<dyn FnOnce(Outcome) + Send>;

/// A transfer on the ring (`struct xhci_td`).
struct Transfer {
    /// What who submitted it calls it.
    id: u64,
    /// How many came before it.
    number: u64,
    span: Span,
    /// Where it begins, for `Set TR Dequeue Pointer`.
    start: u64,
    /// Kind and length of each of its TRBs.
    stages: Vec<(u8, u32)>,
    /// What the data stage of a control transfer moved.
    moved: Option<u32>,
    outcome: Option<Outcome>,
    done: Done,
}

/// What an event says of the transfer it is about.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Verdict {
    /// More events follow.
    GoesOn,
    Over(Outcome),
}

impl Transfer {
    /// `process_ctrl_td` and `process_bulk_intr_td`: the event with `code`
    /// about TRB `index`, which left `residue` bytes unmoved.
    fn judge(&mut self, index: usize, code: Code, residue: u32) -> Verdict {
        let (stage, length) = self.stages[index];
        // It cannot leave more than it was given.
        let moved = length.saturating_sub(residue);
        let status = code.status();
        let actual = match stage {
            kind::DATA if status.is_ok() => {
                self.moved = Some(moved);
                return Verdict::GoesOn;
            }
            kind::DATA => moved,
            kind::STATUS if status.is_ok() => {
                let asked = self.stages.iter().map(|(_, length)| length).sum();
                self.moved.unwrap_or(asked)
            }
            kind::SETUP | kind::STATUS => self.moved.unwrap_or(0),
            _ => self.stages[..index].iter().map(|(_, l)| l).sum::<u32>() + moved,
        };
        Verdict::Over(Outcome { status, actual })
    }
}

impl Code {
    /// `handle_tx_event`'s errors.
    pub fn status(self) -> Result {
        match self {
            Code::SUCCESS | Code::SHORT_PACKET => Ok(()),
            Code::STALL => Err(EPIPE),
            Code::BABBLE => Err(EOVERFLOW),
            Code::TRB_ERROR => Err(EILSEQ),
            Code::DATA_BUFFER_ERROR => Err(ENOSR),
            _ => Err(EPROTO),
        }
    }

    /// The endpoint halts (`xhci_halted_host_endpoint`).
    fn halts(self) -> bool {
        matches!(
            self,
            Code::STALL | Code::BABBLE | Code::TRANSACTION_ERROR | Code::SPLIT_ERROR
        )
    }

    /// The endpoint was stopped in the middle of the transfer.
    fn is_stop(self) -> bool {
        matches!(
            self,
            Code::STOPPED | Code::STOPPED_LENGTH_INVALID | Code::STOPPED_SHORT_PACKET
        )
    }
}

struct Inner {
    ring: Ring,
    queue: VecDeque<Transfer>,
    next: u64,
    /// The controller stands still, or is about to: no doorbells.
    halted: bool,
    /// Being stopped to give a transfer up: no doorbells either.
    stopping: bool,
    /// Try the first transfer again, instead of giving it back.
    again: bool,
    /// Errors on the bus since the last success.
    errors: u8,
    /// Nothing more is taken.
    closed: bool,
}

/// An endpoint that is in use (`struct xhci_virt_ep`).
pub struct Pipe {
    ctrl: Arc<Ctrl>,
    slot: u8,
    /// Its identifier, 1 to 31.
    endpoint: u8,
    context: Arc<DeviceContext>,
    /// Behind a transaction translator, which does its own retries.
    translated: bool,
    inner: SpinLock<Inner>,
    /// Held by who changes what the controller does with the endpoint.
    repairing: Mutex<()>,
    repair: Work,
}

impl Pipe {
    pub fn new(
        ctrl: Arc<Ctrl>,
        slot: u8,
        endpoint: u8,
        context: Arc<DeviceContext>,
        translated: bool,
    ) -> Result<Arc<Pipe>> {
        let ring = Ring::new(ctrl.dma())?;
        Ok(Arc::new_cyclic(|pipe: &Weak<Pipe>| {
            let pipe = pipe.clone();
            Pipe {
                ctrl,
                slot,
                endpoint,
                context,
                translated,
                inner: SpinLock::__new(Inner {
                    ring,
                    queue: VecDeque::new(),
                    next: 0,
                    halted: false,
                    stopping: false,
                    again: false,
                    errors: 0,
                    closed: false,
                }),
                repairing: Mutex::__new(()),
                repair: Work::new(move || {
                    if let Some(pipe) = pipe.upgrade() {
                        pipe.get_going();
                    }
                }),
            }
        }))
    }

    /// Where its next transfer will be, for the endpoint's context while
    /// there is none.
    pub fn position(&self) -> u64 {
        self.inner.lock().ring.resume()
    }

    /// Put a transfer on the ring, which [`control`] or [`normal`] made.
    /// `EBUSY` if there is no room now. On an error `done` is not called.
    /// `id` is what [`cancel`](Pipe::cancel) finds it by.
    pub fn submit(&self, id: u64, trbs: &[Trb], done: Done) -> Result {
        let mut inner = self.inner.lock();
        if inner.closed || self.ctrl.is_dead() {
            return Err(ESHUTDOWN);
        }
        let start = inner.ring.resume();
        let span = inner.ring.enqueue(trbs)?;
        let number = inner.next;
        inner.next += 1;
        inner.queue.push_back(Transfer {
            id,
            number,
            span,
            start,
            stages: trbs
                .iter()
                .map(|trb| match trb.kind() {
                    // Its length is that of the request, not of data.
                    kind::SETUP => (kind::SETUP, 0),
                    stage => (stage, trb.status & 0x1_ffff),
                })
                .collect(),
            moved: None,
            outcome: None,
            done,
        });
        self.doorbell(&inner);
        Ok(())
    }

    /// Have the controller look at the ring, if it may. With the lock held:
    /// a late one could start an endpoint that is being moved.
    fn doorbell(&self, inner: &Inner) {
        if !inner.halted && !inner.stopping && !inner.queue.is_empty() {
            // It fails only when the driver is going.
            let _ = self.ctrl.ring(self.slot, self.endpoint);
        }
    }

    /// Take an event about this endpoint (`handle_tx_event`).
    pub fn event(&self, event: &Trb) {
        let code = event.code();
        if code.is_stop() {
            // Who stopped it sees to the rest.
            return;
        }
        let mut inner = self.inner.lock();
        let position = inner.ring.position(event.parameter);
        let first = inner.queue.front_mut();
        let found = first.and_then(|transfer| {
            let index = transfer.span.index_of(position?)?;
            // It has been judged, and waits for the endpoint.
            transfer.outcome.is_none().then_some((transfer, index))
        });
        let halts = code.halts() || self.stands_still();
        let Some((transfer, index)) = found else {
            // Some controllers report the last TRB of a short transfer once
            // more.
            if code.status().is_err() {
                kernel::dev_warn!(
                    self.ctrl.dev(),
                    "event {:?} for slot {} ep {} is about no transfer\n",
                    code,
                    self.slot,
                    self.endpoint
                );
            }
            if halts && !inner.halted {
                inner.halted = true;
                drop(inner);
                self.repair.schedule_on(&REPAIRS);
            }
            return;
        };
        let verdict = transfer.judge(index, code, event.residue());
        let Verdict::Over(outcome) = verdict else {
            return;
        };
        if halts {
            transfer.outcome = Some(outcome);
            // `xhci_handle_halted_endpoint`.
            inner.again = code == Code::TRANSACTION_ERROR
                && !self.translated
                && self.endpoint != crate::context::CONTROL_ENDPOINT
                && inner.errors < SOFT_RETRIES;
            inner.errors = inner.errors.saturating_add(1);
            inner.halted = true;
            drop(inner);
            self.repair.schedule_on(&REPAIRS);
            return;
        }
        if outcome.status.is_ok() {
            inner.errors = 0;
        }
        let done = inner.finish_first();
        drop(inner);
        if let Some(done) = done {
            done(outcome);
        }
    }

    /// Whether the controller says that it does not go on by itself.
    fn stands_still(&self) -> bool {
        self.context.endpoint(self.endpoint).is_ok_and(|context| {
            matches!(
                context.state(),
                EndpointState::Halted | EndpointState::Error
            )
        })
    }

    /// After an error: past the transfer that failed, or at it again
    /// (`xhci_handle_cmd_reset_ep`).
    fn get_going(&self) {
        let _repairing = self.repairing.lock();
        self.get_going_locked();
    }

    fn get_going_locked(&self) {
        let again = {
            let inner = self.inner.lock();
            if !inner.halted {
                return;
            }
            inner.again
        };
        let halted = self
            .context
            .endpoint(self.endpoint)
            .is_ok_and(|context| context.state() == EndpointState::Halted);
        let mut result = Ok(());
        if halted {
            let mut reset = Trb::command(kind::RESET_ENDPOINT, self.slot, self.endpoint);
            if again {
                reset.control |= flag::KEEP_STATE;
            }
            result = self.command(reset);
        }
        if again && result.is_ok() {
            let mut inner = self.inner.lock();
            if let Some(transfer) = inner.queue.front_mut() {
                (transfer.outcome, transfer.moved) = (None, None);
            }
            (inner.again, inner.halted) = (false, false);
            self.doorbell(&inner);
            return;
        }
        let failed = {
            let mut inner = self.inner.lock();
            inner.again = false;
            match inner.queue.front() {
                Some(transfer) if transfer.outcome.is_some() => inner.queue.pop_front(),
                _ => None,
            }
        };
        if result.is_ok() {
            result = self.move_to_next();
        }
        if let Some(transfer) = failed {
            let outcome = transfer.outcome.unwrap_or(Outcome {
                status: Err(EPROTO),
                actual: 0,
            });
            self.release(transfer, outcome, result);
        }
        self.go_on(|inner| inner.halted = false);
    }

    /// Give up transfer `id` (`xhci_urb_dequeue`): it ends with `status`,
    /// unless it ends by itself before. Its memory is free when this
    /// returns. The caller waits.
    pub fn cancel(&self, id: u64, status: Error) -> Result {
        let _repairing = self.repairing.lock();
        // It may be the one that failed.
        self.get_going_locked();
        {
            let mut inner = self.inner.lock();
            if !inner.queue.iter().any(|transfer| transfer.id == id) {
                return Err(ENOENT);
            }
            inner.stopping = true;
        }
        let stop = Trb::command(kind::STOP_ENDPOINT, self.slot, self.endpoint);
        let mut result = self.command(stop);
        // It may have halted before it could be stopped.
        self.get_going_locked();
        let (transfer, first) = {
            let mut inner = self.inner.lock();
            let index = inner.queue.iter().position(|transfer| transfer.id == id);
            let transfer = index.and_then(|index| inner.queue.remove(index));
            (transfer, index == Some(0))
        };
        let Some(transfer) = transfer else {
            self.go_on(|inner| inner.stopping = false);
            return Ok(());
        };
        if result.is_ok() {
            result = if first {
                self.move_to_next()
            } else {
                // The controller passes over it later.
                self.inner.lock().ring.blank(transfer.span)
            };
        }
        let outcome = Outcome {
            status: Err(status),
            actual: 0,
        };
        self.release(transfer, outcome, result);
        self.go_on(|inner| inner.stopping = false);
        Ok(())
    }

    /// `Set TR Dequeue Pointer` to the transfer that is first now.
    fn move_to_next(&self) -> Result {
        let next = {
            let inner = self.inner.lock();
            let first = inner.queue.front();
            first.map_or_else(|| inner.ring.resume(), |transfer| transfer.start)
        };
        let mut set = Trb::command(kind::SET_DEQUEUE, self.slot, self.endpoint);
        set.parameter = next;
        self.command(set)
    }

    /// A command that has to succeed.
    fn command(&self, trb: Trb) -> Result {
        let code = self.ctrl.command(trb)?.code();
        if code == Code::SUCCESS {
            return Ok(());
        }
        // Stopping one that stands still already is as good.
        if code == Code::CONTEXT_STATE_ERROR && trb.kind() == kind::STOP_ENDPOINT {
            return Ok(());
        }
        kernel::dev_warn!(
            self.ctrl.dev(),
            "command {} for slot {} ep {}: {:?}\n",
            trb.kind(),
            self.slot,
            self.endpoint,
            code
        );
        Err(EIO)
    }

    /// Give a transfer back. If the controller could not be moved away from
    /// it, as `result` says, it might still write to the memory: then it is
    /// stopped altogether first.
    fn release(&self, transfer: Transfer, outcome: Outcome, result: Result) {
        if result.is_err() {
            self.ctrl.give_up();
        }
        {
            let mut inner = self.inner.lock();
            // What comes before the next one is free.
            if inner
                .queue
                .front()
                .is_none_or(|next| next.number > transfer.number)
            {
                inner.ring.retire(transfer.span);
            }
        }
        (transfer.done)(outcome);
    }

    /// Let the endpoint go on.
    fn go_on(&self, change: impl FnOnce(&mut Inner)) {
        let mut inner = self.inner.lock();
        change(&mut inner);
        self.doorbell(&inner);
    }

    /// End all transfers: the controller has let go of the endpoint, with
    /// its slot or for good.
    pub fn close(&self) {
        self.repair.disable_sync();
        let queue = {
            let mut inner = self.inner.lock();
            inner.closed = true;
            core::mem::take(&mut inner.queue)
        };
        for transfer in queue {
            (transfer.done)(Outcome {
                status: Err(ESHUTDOWN),
                actual: 0,
            });
        }
    }
}

impl Inner {
    /// The first transfer is over.
    fn finish_first(&mut self) -> Option<Done> {
        let transfer = self.queue.pop_front()?;
        self.ring.retire(transfer.span);
        Some(transfer.done)
    }
}
