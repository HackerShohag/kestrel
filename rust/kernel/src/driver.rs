// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! What every bus does with its drivers: keeping a bound driver's data
//! for as long as it is bound.
//!
//! In Linux a driver's data may borrow from the device it drives
//! (`Data<'bound>`), for as long as the driver is bound. Linux keeps the
//! data in the device's C structure and erases the lifetime with
//! `unsafe` code. Kestrel does it with a future: binding a device starts
//! a future that owns the device, calls `probe`, and then waits, holding
//! the data on its own stack, until it is told to unbind; then it calls
//! `unbind` and drops the data. An `async` block may borrow from its own
//! locals, so the borrow needs no `unsafe`. The future is polled twice:
//! once to bind and once to unbind; and in between if the driver is to
//! bring its device into a safe state because the machine goes down. It
//! never waits for anything else.

use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicU8, Ordering};
use core::task::{Context, Poll, Waker};

use kestrel_core::exchange::Loaned;
use kestrel_core::sync::SpinLock;
use rust_alloc::boxed::Box;
use rust_alloc::sync::Arc;

use crate::error::{Error, Result};
use crate::isolation::{Life, Visit, lend};

pub mod bus;
pub mod sync_state;

/// The outcome of `probe`, which the binding future reports.
pub type Outcome = Arc<SpinLock<Option<Result>>>;

/// What a binding is told: nothing, that the machine goes down, or to end.
const BOUND: u8 = 0;
const SHUTDOWN: u8 = 1;
const UNBIND: u8 = 2;

/// The future of a binding, while nobody polls it.
type Slot = SpinLock<Option<Pin<Box<dyn Future<Output = ()> + Send>>>>;

/// Poll the future in `slot`: whether it has finished, or `None` if
/// somebody else is at it.
fn poll(slot: &Slot) -> Option<bool> {
    // Taken out, since a driver sleeps in there.
    let mut future = slot.lock().take()?;
    let mut context = Context::from_waker(Waker::noop());
    let finished = future.as_mut().poll(&mut context).is_ready();
    if !finished {
        *slot.lock() = Some(future);
    }
    Some(finished)
}

/// A driver bound to a device.
pub struct Binding {
    future: Arc<Slot>,
    told: Arc<AtomicU8>,
    shutdown: Option<Loaned<ShutdownFn>>,
}

/// What a bus does to a bound device before the machine goes down
/// (Linux's `bus_type.shutdown`).
type ShutdownFn = Box<dyn Fn() + Send + Sync>;

/// How the kernel runs it.
pub(crate) type ShutdownHook = Visit<ShutdownFn>;

/// Ready once the binding is told to end.
pub struct Unbound(Arc<AtomicU8>);

impl Future for Unbound {
    type Output = ();
    fn poll(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<()> {
        if self.0.load(Ordering::Acquire) == UNBIND {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

impl Unbound {
    /// Whether the machine goes down, and the driver is to bring its device
    /// into a safe state and wait again ([`Binding::shut_down_inside`]);
    /// `false` at the end.
    pub async fn or_shutdown(&self) -> bool {
        core::future::poll_fn(|_| {
            let shutdown =
                self.0
                    .compare_exchange(SHUTDOWN, BOUND, Ordering::AcqRel, Ordering::Acquire);
            match shutdown {
                Ok(_) => Poll::Ready(true),
                Err(UNBIND) => Poll::Ready(false),
                Err(_) => Poll::Pending,
            }
        })
        .await
    }
}

impl Binding {
    /// Start a binding: `make` gets the signal to wait for and the slot
    /// for probe's outcome, and returns the future that probes, waits for
    /// the signal, and unbinds. Returns the binding if probe succeeded,
    /// probe's error otherwise.
    pub fn start<F>(make: impl FnOnce(Unbound, Outcome) -> F) -> Result<Binding>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let told = Arc::new(AtomicU8::new(BOUND));
        let outcome: Outcome = Arc::new(SpinLock::new(None));
        let future = Box::pin(make(Unbound(told.clone()), outcome.clone()));
        let binding = Binding {
            future: Arc::new(SpinLock::new(Some(future))),
            told,
            shutdown: None,
        };
        let finished = poll(&binding.future) == Some(true);
        let result = outcome.lock().take();
        match result {
            Some(Ok(())) if !finished => Ok(binding),
            Some(Err(error)) => Err(error),
            // A future that reports success and ends at once, or ends
            // without reporting, broke the protocol above.
            _ => Err(crate::error::EINVAL),
        }
    }

    /// Run `hook` on the device when the machine goes down, while it is
    /// bound ([`bus::device_shutdown`]).
    pub fn on_shutdown(mut self, hook: impl Fn() + Send + Sync + 'static) -> Binding {
        self.shutdown = lend(Box::new(hook) as ShutdownFn).ok();
        self
    }

    /// When the machine goes down, have the binding's future know from
    /// [`Unbound::or_shutdown`], as it has the driver's data.
    pub fn shut_down_inside(self) -> Binding {
        let (future, told) = (self.future.clone(), self.told.clone());
        self.on_shutdown(move || {
            let shutdown =
                told.compare_exchange(BOUND, SHUTDOWN, Ordering::AcqRel, Ordering::Acquire);
            if shutdown.is_ok() {
                poll(&future);
            }
        })
    }

    /// The hook, for a binding made in `life`.
    pub(crate) fn shutdown_hook(&self, life: Option<Life>) -> Option<ShutdownHook> {
        Some(Visit::within(life, self.shutdown.as_ref()?))
    }

    /// Unbind: the driver's `unbind` runs and its data is dropped.
    pub fn finish(self) {
        self.told.store(UNBIND, Ordering::Release);
        // Nothing to poll: the driver is just shutting its device down, and
        // the machine goes with it.
        assert!(
            poll(&self.future) != Some(false),
            "a driver binding waited for something besides its unbinding"
        );
    }
}

/// Report `result` through `outcome`; returns the value or `None`.
pub fn report<T>(outcome: &Outcome, result: core::result::Result<T, Error>) -> Option<T> {
    match result {
        Ok(value) => {
            *outcome.lock() = Some(Ok(()));
            Some(value)
        }
        Err(error) => {
            *outcome.lock() = Some(Err(error));
            None
        }
    }
}
