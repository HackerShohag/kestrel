// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host controllers: what the USB core asks of the driver of one, and what
//! the driver tells it (the part `struct hc_driver` and `struct urb` have in
//! Linux).
//!
//! The core is the kernel's, the driver may be in a domain of its own. The
//! core calls the driver through [`Visit`], and does without an answer once
//! the driver has failed. A transfer goes to the driver as a number. The
//! core keeps what belongs to it: its memory, and what to do at its end. So
//! the driver cannot lose a transfer: when its life is over the core ends
//! those that are left. A number that the driver makes up means nothing.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use kestrel_core::exchange::Loaned;
use rust_alloc::boxed::Box;
use rust_alloc::collections::BTreeMap;
use rust_alloc::sync::{Arc, Weak};
use rust_alloc::vec::Vec;

use super::ch9::{CtrlRequest, Speed};
use super::config::HostEndpoint;
use super::hub;
use crate::device;
use crate::dma::{Coherent, DmaDevice};
use crate::error::{EINVAL, ENODEV, ENOENT, ESHUTDOWN, ETIMEDOUT, Result};
use crate::isolation::{Life, Owned, Visit, lend};
use crate::sync::{SpinLock, WaitQueue};
use crate::time::Delta;

#[cfg(test)]
mod tests;

/// How long a transfer that is given up may take to end. The driver may
/// have to wait for a command of its own, and to abort that.
pub(super) const CANCEL_TIMEOUT: Delta = Delta::from_secs(20);

/// Where a device is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Place {
    pub speed: Speed,
    /// The port of the controller, counted from 1.
    pub root_port: u8,
    /// The ports of the hubs on the way, 4 bits each, the first in the
    /// lowest.
    pub route: u32,
    /// For a slow device behind a fast hub: what translates for it.
    pub translator: Option<Translator>,
}

/// The transaction translator of a high-speed hub.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Translator {
    /// The hub's slot.
    pub slot: u8,
    pub port: u8,
    /// The hub has one for each port.
    pub multi: bool,
}

/// What a hub is, for the devices behind it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Hub {
    pub ports: u8,
    pub multi: bool,
    /// How long the translator thinks, 0 to 3.
    pub think_time: u8,
}

/// Bits of what has changed at a port since it was acknowledged, as in a
/// hub's `wPortChange`.
pub mod change {
    pub const CONNECTION: u16 = 1 << 0;
    pub const ENABLE: u16 = 1 << 1;
    pub const OVER_CURRENT: u16 = 1 << 3;
    pub const RESET: u16 = 1 << 4;
    /// The rest are those of SuperSpeed ports.
    pub const WARM_RESET: u16 = 1 << 5;
    pub const LINK_STATE: u16 = 1 << 6;
    pub const CONFIG_ERROR: u16 = 1 << 7;
}

/// What a port says.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PortStatus {
    /// A device is there, at this speed. A USB 2 one says its speed only
    /// after a reset.
    pub device: Option<Speed>,
    /// Transfers get through.
    pub enabled: bool,
    pub resetting: bool,
    pub powered: bool,
    pub over_current: bool,
    /// The SuperSpeed link is in a state that only a warm reset ends.
    pub needs_warm_reset: bool,
    /// Of the bits in [`change`].
    pub changes: u16,
}

/// Memory of a transfer: where the controller sees it, and its length.
pub type Piece = (u64, u32);

/// A transfer, as the driver gets it.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Transfer {
    /// What the core calls it.
    pub id: u64,
    pub slot: u8,
    /// The address of the endpoint, 0 for the control endpoint.
    pub endpoint: u8,
    /// For a control transfer, whose data is one piece at most.
    pub request: Option<CtrlRequest>,
    pub data: Vec<Piece>,
}

/// What became of a transfer.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Outcome {
    pub status: Result,
    /// How many bytes were moved.
    pub actual: u32,
}

/// What the driver of a controller does. All but [`submit`](HostOps::submit)
/// may wait.
pub trait HostOps: Send + Sync + 'static {
    /// How many ports the controller has.
    fn ports(&self) -> u8;
    /// Whether port `port`, counted from 1, is of the SuperSpeed bus;
    /// `None` if it is not to be used.
    fn is_super_speed(&self, port: u8) -> Option<bool>;
    fn port_status(&self, port: u8) -> Result<PortStatus>;
    /// The changes in `changes` have been seen.
    fn acknowledge(&self, port: u8, changes: u16) -> Result;
    fn set_power(&self, port: u8, on: bool) -> Result;
    /// Begin to reset a port; `warm` for the link too. A change tells of
    /// the end.
    fn reset_port(&self, port: u8, warm: bool) -> Result;
    fn disable_port(&self, port: u8) -> Result;
    /// A slot for a device. Only its control endpoint can be used, and that
    /// after [`address`](HostOps::address).
    fn enable(&self, place: Place) -> Result<u8>;
    /// Give the device its address if `assign`, or else have it asked at
    /// address 0. `EPROTO`: the device did not answer, and needs a new slot.
    fn address(&self, slot: u8, assign: bool) -> Result<u8>;
    /// The size of the control endpoint's packets.
    fn set_packet(&self, slot: u8, bytes: u16) -> Result;
    /// Stop using the endpoints with the addresses in `drop` and use those
    /// in `add`: all of it or nothing.
    fn configure(&self, slot: u8, drop: &[u8], add: &[HostEndpoint]) -> Result;
    fn set_hub(&self, slot: u8, hub: Hub) -> Result;
    /// The device's port was reset: it has its control endpoint only, and no
    /// address.
    fn reset_device(&self, slot: u8) -> Result;
    /// The device is gone. All its transfers end.
    fn release(&self, slot: u8);
    /// Start a transfer. When it ends, and not before the controller is done
    /// with its memory, [`Registration::complete`] gets its number. On an
    /// error that does not happen.
    fn submit(&self, transfer: Transfer) -> Result;
    /// Have transfer `id` end soon, with `ETIMEDOUT` if not by itself.
    /// `ENOENT` if it has ended.
    fn cancel(&self, slot: u8, endpoint: u8, id: u64) -> Result;
}

/// Called at the end of a transfer, maybe by the interrupt handler: it must
/// not wait.
pub type Done = Box<dyn FnOnce(Outcome) + Send>;

/// Memory for transfers. The controller has it while one uses it.
pub type Buffer = Arc<Coherent<[u8]>>;

/// A transfer that has not ended.
struct Pending {
    done: Done,
    /// How long it is: the driver could say that it moved more.
    length: u32,
    _buffer: Option<Buffer>,
}

/// What the core's hubs hear of a controller.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event {
    /// The driver is ready to be asked.
    Started,
    /// Something changed at this port.
    Port(u8),
    /// There is no driver any more.
    Gone,
}

/// Who hears it: must not wait.
pub type Listener = Box<dyn Fn(Event) + Send + Sync>;

/// A controller as the core sees it (`struct usb_hcd`).
pub struct Hcd {
    dma: DmaDevice,
    ops: Visit<Arc<dyn HostOps>>,
    /// The driver has failed or is going: it is not asked any more.
    gone: AtomicBool,
    next: AtomicU64,
    pending: SpinLock<BTreeMap<u64, Pending>>,
    listener: Listener,
}

impl Hcd {
    /// The device, for messages.
    pub fn dev(&self) -> &device::Device {
        self.dma.dev()
    }

    pub fn is_gone(&self) -> bool {
        self.gone.load(Ordering::Acquire)
    }

    /// Ask the driver; `ENODEV` if there is none any more.
    ///
    /// An answer is `Copy`: memory the driver allocates goes with it.
    pub fn ask<R: Copy + 'static>(
        &self,
        question: impl FnOnce(&dyn HostOps) -> R + Send + 'static,
    ) -> Result<R> {
        if self.is_gone() {
            return Err(ENODEV);
        }
        self.ops.visit(move |ops| question(&**ops)).ok_or(ENODEV)
    }

    /// `len` bytes for transfers.
    pub fn buffer(&self, len: usize) -> Result<Buffer> {
        Ok(Arc::new(self.dma.zeroed_slice(len)?))
    }

    /// Start a transfer of the first `len` bytes of `buffer`, on the
    /// endpoint with address `endpoint` of the device in slot `slot`
    /// (`usb_submit_urb`). Gives its number, for [`cancel`](Hcd::cancel). On
    /// an error `done` is not called.
    pub fn submit(
        &self,
        slot: u8,
        endpoint: u8,
        request: Option<CtrlRequest>,
        data: Option<(&Buffer, u32)>,
        done: Done,
    ) -> Result<u64> {
        let mut pieces = Vec::new();
        if let Some((buffer, len)) = data {
            if len as usize > buffer.size() {
                return Err(EINVAL);
            }
            if len != 0 {
                pieces.push((buffer.dma_address(), len));
            }
        }
        let sent = pieces.first().map_or(0, |piece| piece.1);
        if request.is_some_and(|request| u32::from(request.wLength) != sent) {
            return Err(EINVAL);
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let transfer = Transfer {
            id,
            slot,
            endpoint,
            request,
            data: pieces,
        };
        let pending = Pending {
            done,
            length: sent,
            _buffer: data.map(|(buffer, _)| buffer.clone()),
        };
        {
            // It can end before the driver has said that it began.
            let mut list = self.pending.lock();
            // Under the lock, as whoever sets it empties the list next.
            if self.is_gone() {
                return Err(ESHUTDOWN);
            }
            list.insert(id, pending);
        }
        let started = self
            .ask(move |ops| ops.submit(transfer))
            .and_then(|result| result);
        if let Err(error) = started {
            // If it is not there it was ended, and `done` has been called.
            let taken = self.pending.lock().remove(&id);
            return if taken.is_some() { Err(error) } else { Ok(id) };
        }
        Ok(id)
    }

    /// Have a transfer end soon (`usb_unlink_urb`, but this may wait).
    pub fn cancel(&self, slot: u8, endpoint: u8, id: u64) {
        // `ENOENT` is as good, and without a driver the core ends them all.
        let _ = self.ask(move |ops| ops.cancel(slot, endpoint, id));
    }

    /// Start a transfer and wait for its end, `timeout` at most: how many
    /// bytes were moved (`usb_start_wait_urb`).
    pub fn transfer(
        &self,
        slot: u8,
        endpoint: u8,
        request: Option<CtrlRequest>,
        data: Option<(&Buffer, u32)>,
        timeout: Delta,
    ) -> Result<u32> {
        struct Waiter {
            outcome: SpinLock<Option<Outcome>>,
            ended: WaitQueue,
        }
        let waiter = Arc::new(Waiter {
            outcome: SpinLock::__new(None),
            ended: WaitQueue::new(),
        });
        let told = waiter.clone();
        let done = Box::new(move |outcome| {
            *told.outcome.lock() = Some(outcome);
            told.ended.wake_all();
        });
        let id = self.submit(slot, endpoint, request, data, done)?;
        let ended = || *waiter.outcome.lock();
        let outcome = waiter
            .ended
            .wait_until_timeout(timeout, ended)
            .or_else(|| {
                self.cancel(slot, endpoint, id);
                waiter.ended.wait_until_timeout(CANCEL_TIMEOUT, ended)
            })
            .unwrap_or_else(|| {
                // The driver has forgotten it. Nor does it matter now if
                // the controller has: the memory is taken from it.
                self.pending.lock().remove(&id);
                Outcome {
                    status: Err(ETIMEDOUT),
                    actual: 0,
                }
            });
        outcome.status.map(|()| outcome.actual)
    }

    /// End a transfer that the driver has forgotten. The controller may not
    /// have, but its memory is taken from it.
    pub(super) fn abandon(&self, id: u64) {
        let _ = self.finish(
            id,
            Outcome {
                status: Err(ETIMEDOUT),
                actual: 0,
            },
        );
    }

    /// Transfer `id` is over.
    fn finish(&self, id: u64, outcome: Outcome) -> Result {
        let ended = self.pending.lock().remove(&id).ok_or(ENOENT)?;
        (ended.done)(Outcome {
            status: outcome.status,
            actual: outcome.actual.min(ended.length),
        });
        Ok(())
    }

    /// The driver does nothing more.
    fn leave(&self) {
        self.gone.store(true, Ordering::Release);
    }

    /// End what the driver has not.
    fn end_all(&self) {
        self.leave();
        let left = core::mem::take(&mut *self.pending.lock());
        for (_, transfer) in left {
            (transfer.done)(Outcome {
                status: Err(ESHUTDOWN),
                actual: 0,
            });
        }
        (self.listener)(Event::Gone);
    }
}

/// What the driver of a controller holds while the core uses it. It is
/// dropped after the controller has been stopped.
pub struct Registration {
    hcd: Owned<Listed>,
    _ops: Loaned<Arc<dyn HostOps>>,
}

/// Ends the transfers when the driver lets go.
struct Listed(Arc<Hcd>);

impl Drop for Listed {
    fn drop(&mut self) {
        self.0.end_all();
    }
}

impl Registration {
    /// Offer a controller. The core looks for devices after
    /// [`start`](Registration::start).
    pub fn new(dma: &DmaDevice, ops: Arc<dyn HostOps>) -> Result<Registration> {
        Registration::with(dma, ops, |hcd| {
            let hubs = hub::Controller::new(hcd.clone());
            Box::new(move |event| match event {
                Event::Started => hubs.start(),
                Event::Port(port) => hubs.port_changed(port),
                Event::Gone => hubs.leave(),
            })
        })
    }

    /// The same with another listener, which `listen` makes in the kernel
    /// proper (for tests).
    pub fn with(
        dma: &DmaDevice,
        ops: Arc<dyn HostOps>,
        listen: impl FnOnce(&Weak<Hcd>) -> Listener,
    ) -> Result<Registration> {
        let life = Life::current();
        let lent = lend(ops)?;
        let ops = Visit::to(&lent);
        let hcd = Owned::make(|| {
            let hcd = Arc::new_cyclic(|this| Hcd {
                dma: dma.clone(),
                ops,
                gone: AtomicBool::new(false),
                next: AtomicU64::new(1),
                pending: SpinLock::__new(BTreeMap::new()),
                listener: listen(this),
            });
            if let Some(life) = &life {
                let failed = hcd.clone();
                life.on_over(move || failed.leave());
                // By now the device reaches no memory any more.
                let failed = hcd.clone();
                life.on_end(move || failed.end_all());
            }
            Ok(Listed(hcd))
        })?;
        Ok(Registration { hcd, _ops: lent })
    }

    /// The controller, for the core.
    pub fn hcd(&self) -> Option<Arc<Hcd>> {
        self.hcd.with(|listed| listed.0.clone())
    }

    /// Transfer `id` has ended (`usb_hcd_giveback_urb`), and the controller
    /// does not use its memory any more. `ENOENT` if there is no such.
    pub fn complete(&self, id: u64, status: Result, actual: u32) -> Result {
        let outcome = Outcome { status, actual };
        self.hcd
            .with(|listed| listed.0.finish(id, outcome))
            .unwrap_or(Err(ENODEV))
    }

    /// The driver is ready to be asked.
    pub fn start(&self) {
        self.tell(Event::Started);
    }

    /// Something changed at port `port`.
    pub fn port_changed(&self, port: u8) {
        self.tell(Event::Port(port));
    }

    fn tell(&self, event: Event) {
        self.hcd.with(|listed| (listed.0.listener)(event));
    }
}
