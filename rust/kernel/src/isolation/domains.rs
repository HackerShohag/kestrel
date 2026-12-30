// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The domains of PCI drivers and their supervisor.
//!
//! Each function whose driver is made for it ([`crate::pci::Driver::ISOLATED`])
//! gets a [linked](Domain::linked) domain when the driver is first offered
//! the function, and keeps it: a restart is a new life of the same domain,
//! by which the kernel's side finds the disks and interfaces that belong to
//! the driver ([`Life::home`]).
//!
//! The supervisor stops a domain whose device asks for memory it has no
//! business with, in which a call hangs, or whose disk does not finish a
//! request. When a life is over, for these
//! or for a fault, it waits until the last call has left, which takes the
//! device's registers, interrupts and DMA memory away, and offers the
//! function to its driver again, whose probe resets the device.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;

use kestrel_core::io::IoError;
use kestrel_core::pci::PciFunction;
use kestrel_core::sync::SpinLock;
use kestrel_core::time;
use kestrel_domain::supervisor::{Supervised, SupervisorStats};
use kestrel_domain::{Domain, DomainError, Policy, Supervisor};
use rust_alloc::string::String;
use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use super::{Life, outside};
use crate::pci::{BUS, PciBase};

/// How much memory a driver may use. DMA buffers do not count.
const MEMORY_LIMIT: usize = 16 << 20;

/// How often the supervisor looks for what nobody tells it of: calls that
/// hang and blocked DMA.
const PERIOD: Duration = Duration::from_millis(100);

/// How long a disk may work on one request before its driver is taken to
/// have lost it (Linux's default for a request's timeout).
const STUCK: Duration = Duration::from_secs(30);

/// How long the calls of a life that is over get to leave, and a probe
/// that is running already to end.
const PATIENCE: Duration = Duration::from_secs(5);

/// What is allowed unless a test says otherwise.
pub const POLICY: Policy = Policy {
    // Longer than any wait of a driver for its device that ends well.
    deadline: Some(Duration::from_secs(5)),
    max_restarts: 10,
    window: Duration::from_secs(60),
};

/// What is allowed now.
static ALLOWED: SpinLock<Policy> = SpinLock::new(POLICY);

/// [`STUCK`] in milliseconds, unless a test says otherwise.
static STUCK_MS: AtomicU64 = AtomicU64::new(STUCK.as_millis() as u64);

/// Whether drivers get domains (not with `driver_domains=off` on the
/// command line).
static ENABLED: AtomicBool = AtomicBool::new(true);

static DOMAINS: SpinLock<Vec<Arc<DriverDomain>>> = SpinLock::new(Vec::new());

/// Started with the first domain, and never stopped.
static SUPERVISOR: crate::sync::Mutex<Option<Supervisor>> = crate::sync::Mutex::__new(None);

/// The bus offers every unbound function to the drivers: one restart at a
/// time, or one would find its function taken by another's offer.
static OFFERING: crate::sync::Mutex<()> = crate::sync::Mutex::__new(());

/// The domain of one function's driver.
struct DriverDomain {
    domain: Arc<Domain>,
    base: PciBase,
    /// Its driver did not come back at the last attempt.
    missing: AtomicBool,
    /// Its driver was unbound, and the domain is being cleaned: over for a
    /// moment, but not because it failed.
    leaving: AtomicBool,
    /// Nobody tries any more.
    given_up: AtomicBool,
}

/// Whether drivers bound from now on get domains.
pub fn set_enabled(enabled: bool) {
    ENABLED.store(enabled, Ordering::Release);
}

/// See [`set_enabled`].
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

fn find(base: &PciBase) -> Option<Arc<DriverDomain>> {
    DOMAINS
        .lock()
        .iter()
        .find(|own| Arc::ptr_eq(own.base.inner(), base.inner()))
        .cloned()
}

/// The life that a driver of the function `base` runs in, if drivers get
/// domains.
pub(crate) fn life_for(base: &PciBase) -> Option<Life> {
    if !enabled() {
        return None;
    }
    if let Some(own) = find(base) {
        return Some(own.domain.life());
    }
    let name = base
        .inner()
        .name()
        .to_str()
        .map_or_else(|_| String::from("driver"), String::from);
    let own = Arc::new(DriverDomain {
        domain: Domain::linked(&name, MEMORY_LIMIT),
        base: base.clone(),
        missing: AtomicBool::new(false),
        leaving: AtomicBool::new(false),
        given_up: AtomicBool::new(false),
    });
    let mut supervisor = SUPERVISOR.lock();
    if supervisor.is_none() {
        *supervisor = Supervisor::start(PERIOD);
    }
    // Without a task to watch over it, it would fail for good.
    supervisor.as_ref()?.watch(&own, policy());
    drop(supervisor);
    own.alarm_at_end();
    DOMAINS.lock().push(own.clone());
    Some(own.domain.life())
}

/// The driver of the function `base` was unbound, or did not bind: what is
/// left in its domain goes, and the next driver finds it as new.
pub(crate) fn vacated(base: &PciBase) {
    let Some(own) = find(base) else {
        return;
    };
    let life = own.domain.life();
    if life.is_over() {
        // It failed on its way out: the supervisor's.
        return;
    }
    // Nobody is to come back for it.
    own.missing.store(false, Ordering::SeqCst);
    own.leaving.store(true, Ordering::SeqCst);
    let _ = own.renew(&life);
    own.leaving.store(false, Ordering::SeqCst);
}

impl DriverDomain {
    /// Have the supervisor look as soon as the current life is over.
    fn alarm_at_end(&self) {
        let alarm = SUPERVISOR.lock().as_ref().map(Supervisor::alarm);
        if let Some(alarm) = alarm {
            self.domain.life().on_over(move || alarm.ring());
        }
    }

    /// Stop the driver if its device was kept from memory it has no
    /// business with; whether it was.
    fn stop_if_blocked(&self) -> bool {
        let faults = kestrel_core::dma::faults_of(self.base.requester());
        // A device that was cut off may still have been on its way to
        // memory it had: only what happens to a living driver is its fault.
        let Some(fault) = faults.first().filter(|_| self.domain.is_alive()) else {
            return false;
        };
        kestrel_core::warn!(
            "{}: blocked DMA {} {:#x}; stopping the driver",
            self.domain.name(),
            if fault.write { "write to" } else { "read of" },
            fault.address
        );
        self.domain.stop();
        true
    }

    /// Reset the device, if it can be: its next driver finds it as new, and
    /// not in the middle of what the last one had it do.
    fn reset_device(&self) {
        let address = self.base.address();
        let reset = PciFunction::claim(address)
            .and_then(|mut function| function.reset(kestrel_sched::sleep));
        match reset {
            Ok(()) | Err(IoError::Unsupported) => {}
            Err(error) => kestrel_core::warn!(
                "{}: the device was not reset: {error:?}",
                self.domain.name()
            ),
        }
    }

    /// End `life` and begin the next.
    fn renew(&self, life: &Life) -> Result<u64, DomainError> {
        life.stop();
        if !wait(|| life.has_ended()) {
            return Err(DomainError::Refused("a call does not leave the domain"));
        }
        let generation = self.domain.restart();
        self.alarm_at_end();
        Ok(generation)
    }
}

/// Wait until `condition` is true, for as long as is reasonable; whether it
/// is.
fn wait(condition: impl Fn() -> bool) -> bool {
    let start = time::now();
    while !condition() {
        if time::now().saturating_sub(start) > PATIENCE {
            return false;
        }
        kestrel_sched::sleep(Duration::from_millis(1));
    }
    true
}

impl Supervised for DriverDomain {
    fn name(&self) -> &str {
        self.domain.name()
    }

    fn is_alive(&self) -> bool {
        self.leaving.load(Ordering::SeqCst)
            || self.domain.is_alive() && !self.missing.load(Ordering::SeqCst)
    }

    fn stop_overdue(&self, deadline: Duration) -> usize {
        let mut stopped = self.domain.stop_overdue(deadline);
        if stopped > 0 {
            kestrel_core::warn!("{}: the driver hangs; stopping it", self.domain.name());
        }
        stopped += usize::from(self.stop_if_blocked());
        let stuck = Duration::from_millis(STUCK_MS.load(Ordering::Relaxed));
        if self.domain.is_alive() && kestrel_blk::shell::stuck(self.domain.id(), stuck) {
            kestrel_core::warn!(
                "{}: a disk request does not end; stopping the driver",
                self.domain.name()
            );
            self.domain.stop();
            stopped += 1;
        }
        stopped
    }

    fn restart(&self) -> Result<u64, DomainError> {
        outside(|| {
            let life = self.domain.life();
            // Until its driver is there again.
            self.missing.store(true, Ordering::SeqCst);
            life.stop();
            // Not with the lock held: this can take a while, and `renew`
            // is the one to say so if it does not end.
            wait(|| life.has_ended());
            // From here on the function would be taken by a driver, but it
            // is still to be reset.
            let _offering = OFFERING.lock();
            let generation = self.renew(&life)?;
            self.reset_device();
            // Whoever saw the driver fail may still be on the way out of
            // its probe.
            let dev = self.base.inner();
            wait(|| BUS.is_bound(dev).is_some());
            BUS.reprobe();
            if BUS.is_bound(dev) != Some(true) {
                return Err(DomainError::Refused("the driver did not bind"));
            }
            self.missing.store(false, Ordering::SeqCst);
            kestrel_core::info!(
                "{}: driver restarted ({})",
                self.domain.name(),
                self.domain
                    .last_fault()
                    .unwrap_or_else(|| String::from("stopped"))
            );
            Ok(generation)
        })
    }

    fn set_supervised(&self, _supervised: bool) {}

    fn given_up(&self) {
        self.given_up.store(true, Ordering::SeqCst);
        crate::net::abandon(self.domain.id());
        kestrel_blk::shell::abandon(self.domain.id());
    }
}

/// The driver whose code calls this says that its device failed. Stop it if
/// the device was kept from memory: then the driver told it something wrong,
/// and the next one is to try what failed.
pub(crate) fn device_failed() {
    let Some(life) = Life::current() else {
        return;
    };
    outside(|| {
        let own = DOMAINS
            .lock()
            .iter()
            .find(|own| own.domain.id() == life.home())
            .cloned();
        if let Some(own) = own {
            own.stop_if_blocked();
        }
    });
}

/// Wait until every driver that failed is back, or given up: whoever is
/// about to look for a disk. Whether all are back.
pub fn settle() -> bool {
    let down = |own: &Arc<DriverDomain>| !own.is_alive() && !own.given_up.load(Ordering::SeqCst);
    let domains = DOMAINS.lock().clone();
    while domains.iter().any(down) {
        kestrel_sched::sleep(Duration::from_millis(1));
    }
    // Not whether all are alive: one may have failed again since.
    !domains
        .iter()
        .any(|own| own.given_up.load(Ordering::SeqCst))
}

/// Treat all drivers by `policy` from now on, [`POLICY`] unless a test
/// needs another; one that was given up is tried again.
pub fn set_policy(policy: Policy) {
    *ALLOWED.lock() = policy;
    for own in DOMAINS.lock().iter() {
        own.given_up.store(false, Ordering::SeqCst);
    }
    if let Some(supervisor) = SUPERVISOR.lock().as_ref() {
        supervisor.set_policy(policy);
        supervisor.alarm().ring();
    }
}

/// What is allowed now ([`set_policy`]).
pub fn policy() -> Policy {
    *ALLOWED.lock()
}

/// Take a driver to have lost a disk's request after `limit`, instead of
/// [`STUCK`] or, with `None`, again after that: for tests.
pub fn set_stuck(limit: Option<Duration>) {
    let limit = limit.unwrap_or(STUCK).as_millis() as u64;
    STUCK_MS.store(limit, Ordering::Relaxed);
}

/// What the supervisor has done so far.
pub fn stats() -> SupervisorStats {
    SUPERVISOR
        .lock()
        .as_ref()
        .map_or_else(SupervisorStats::default, Supervisor::stats)
}

/// The domain of the driver of the PCI function called `name`
/// (`0000:00:03.0`): for tests.
pub fn domain(name: &str) -> Option<Arc<Domain>> {
    DOMAINS
        .lock()
        .iter()
        .find(|own| own.domain.name() == name)
        .map(|own| own.domain.clone())
}
