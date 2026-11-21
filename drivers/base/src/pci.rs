// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! PCI drivers: which functions a driver drives, handing them over, and
//! their interrupts.
//!
//! A driver lists what it matches ([`PciMatch`]) and implements
//! [`PciDriver::probe`], which gets the claimed function and returns what
//! it made of it. [`probe`] offers every function nobody holds to the
//! drivers in order; the first that matches and succeeds keeps it, and
//! what it returned lives until [`unbind`]. A probe that fails leaves the
//! function to the next driver.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll};

use kestrel_core::irq::{IrqError, IrqLine};
use kestrel_core::pci::{self, FunctionInfo, PciAddress, PciFunction};
use kestrel_core::sync::SpinLock;

/// Functions a driver drives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PciMatch {
    /// One vendor's device.
    Device { vendor: u16, device: u16 },
    /// A class and subclass, whoever made it.
    Class { class: u8, subclass: u8 },
}

impl PciMatch {
    pub fn matches(&self, info: &FunctionInfo) -> bool {
        match *self {
            PciMatch::Device { vendor, device } => info.vendor == vendor && info.device == device,
            PciMatch::Class { class, subclass } => {
                (info.class >> 16) as u8 == class && (info.class >> 8) as u8 == subclass
            }
        }
    }
}

/// What a driver made of a function, kept for as long as it drives it.
/// Shared so that others can be lent it ([`bound_device`]) without a lock
/// held while they use it.
pub type Device = Arc<dyn Any + Send + Sync>;

/// A driver for PCI functions.
pub trait PciDriver: Sync {
    fn name(&self) -> &'static str;
    /// The functions it drives.
    fn matches(&self) -> &'static [PciMatch];
    /// Take over `function`. On failure the function is let go and offered
    /// to the next driver.
    fn probe(&self, function: PciFunction) -> Result<Device, String>;
}

struct Bound {
    driver: &'static str,
    address: PciAddress,
    device: Device,
}

static BOUND: SpinLock<Vec<Bound>> = SpinLock::new(Vec::new());

fn is_bound(address: PciAddress) -> bool {
    BOUND.lock().iter().any(|bound| bound.address == address)
}

/// Offer every function no driver holds to `drivers`, in order. Returns
/// how many were bound. Functions somebody else claimed are skipped.
pub fn probe(drivers: &[&dyn PciDriver]) -> usize {
    let mut count = 0;
    for info in pci::functions() {
        if is_bound(info.address) {
            continue;
        }
        for driver in drivers {
            if !driver.matches().iter().any(|wanted| wanted.matches(info)) {
                continue;
            }
            let Ok(function) = PciFunction::claim(info.address) else {
                break;
            };
            // The driver's code runs with no lock held.
            match driver.probe(function) {
                Ok(device) => {
                    kestrel_core::info!("PCI {}: {}", info.address, driver.name());
                    BOUND.lock().push(Bound {
                        driver: driver.name(),
                        address: info.address,
                        device,
                    });
                    count += 1;
                    break;
                }
                Err(why) => {
                    kestrel_core::warn!("PCI {}: {}: {}", info.address, driver.name(), why);
                }
            }
        }
    }
    count
}

/// The functions drivers hold: which driver, and where.
pub fn bound() -> Vec<(&'static str, PciAddress)> {
    BOUND
        .lock()
        .iter()
        .map(|bound| (bound.driver, bound.address))
        .collect()
}

/// What the driver of the function at `address` made of it, to be
/// downcast to the driver's own type.
pub fn bound_device(address: PciAddress) -> Option<Device> {
    BOUND
        .lock()
        .iter()
        .find(|bound| bound.address == address)
        .map(|bound| bound.device.clone())
}

/// Stop driving the function at `address`: what its driver made of it is
/// dropped (once nobody it was lent to holds it), which lets the function
/// go. False if no driver held it.
pub fn unbind(address: PciAddress) -> bool {
    let device = {
        let mut bound = BOUND.lock();
        let Some(index) = bound.iter().position(|bound| bound.address == address) else {
            return false;
        };
        bound.remove(index)
    };
    // Dropped outside the lock: a device's teardown may take a while.
    drop(device);
    true
}

/// `function`'s interrupt: MSI where the machine delivers it safely (the
/// function has to master the bus for it), its legacy pin otherwise.
pub fn interrupt(function: &PciFunction) -> Result<IrqLine, IrqError> {
    match IrqLine::msi(function) {
        Err(IrqError::NoController | IrqError::Unsupported) => IrqLine::intx(function),
        other => other,
    }
}

/// The interrupts that arrive on `line` next, for drivers that are
/// futures: ready with how many came since the last time.
pub fn next_interrupt(line: &IrqLine) -> NextInterrupt<'_> {
    NextInterrupt(line)
}

/// See [`next_interrupt`].
pub struct NextInterrupt<'a>(&'a IrqLine);

impl Future for NextInterrupt<'_> {
    type Output = u64;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<u64> {
        self.0.poll_wait(context)
    }
}
