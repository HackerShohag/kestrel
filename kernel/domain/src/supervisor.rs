// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Supervision: noticing that a service has failed or hangs, and bringing
//! it back.
//!
//! A [`Supervisor`] is a task that looks at the services it watches every
//! so often, the way an Erlang supervisor does:
//!
//! 1. **Detect.** A fault ends a call by itself. A call that runs longer
//!    than the service's deadline is a hang: the supervisor stops it
//!    ([`Domain::stop_overdue`]), which turns it into a fault.
//! 2. **Quiesce.** A faulted incarnation refuses new calls; its heap,
//!    exchange values, device claims and interrupt lines go when the last
//!    call has left (see `kestrel_core::mm::DomainHeap`).
//! 3. **Restart.** The supervisor makes a new incarnation from the
//!    service's `init`, unless the service has failed more often than its
//!    [`Policy`] allows; then it stays down, and the supervisor says so.
//! 4. **Replay.** Callers that still hold their request make it again
//!    (`Service::call_replaying`).

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;

use kestrel_core::sync::SpinLock;
use kestrel_core::task::Task;
use kestrel_core::time;

use crate::{Domain, DomainError, Service, in_kernel_heap};

/// How a supervisor treats one service.
#[derive(Clone, Copy, Debug)]
pub struct Policy {
    /// A call that runs longer than this is stopped as a hang. `None`
    /// lets calls run as long as they like.
    pub deadline: Option<Duration>,
    /// At most this many restarts within `window`; after that the
    /// service stays down.
    pub max_restarts: usize,
    pub window: Duration,
}

impl Default for Policy {
    /// A deadline of one second, and ten restarts a minute.
    fn default() -> Policy {
        Policy {
            deadline: Some(Duration::from_secs(1)),
            max_restarts: 10,
            window: Duration::from_secs(60),
        }
    }
}

/// What a supervisor needs from what it watches.
pub trait Supervised: Send + Sync {
    fn domain(&self) -> &Domain;
    fn restart(&self) -> Result<u64, DomainError>;
    fn set_supervised(&self, supervised: bool);
}

impl<S: Send + 'static> Supervised for Service<S> {
    fn domain(&self) -> &Domain {
        Service::domain(self)
    }

    fn restart(&self) -> Result<u64, DomainError> {
        Service::restart(self)
    }

    fn set_supervised(&self, supervised: bool) {
        self.supervised.store(supervised, Ordering::Release);
    }
}

struct Watched {
    service: Weak<dyn Supervised>,
    policy: Policy,
    /// When the restarts within the window happened.
    restarts: Vec<Duration>,
    given_up: bool,
}

/// What a supervisor has done so far.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SupervisorStats {
    /// Services brought back.
    pub restarts: u64,
    /// Calls stopped because they ran past their deadline.
    pub stopped: u64,
    /// Services left down because they failed too often.
    pub given_up: u64,
}

struct Inner {
    watched: SpinLock<Vec<Watched>>,
    stop: AtomicBool,
    restarts: AtomicU64,
    stopped: AtomicU64,
    given_up: AtomicU64,
}

/// A task that watches services and restarts them. Dropping it stops it.
pub struct Supervisor {
    inner: Arc<Inner>,
    task: Option<Arc<Task>>,
}

impl Supervisor {
    /// Start a supervisor that looks at its services every `period`.
    pub fn start(period: Duration) -> Option<Supervisor> {
        let inner = in_kernel_heap(|| {
            Arc::new(Inner {
                watched: SpinLock::new(Vec::new()),
                stop: AtomicBool::new(false),
                restarts: AtomicU64::new(0),
                stopped: AtomicU64::new(0),
                given_up: AtomicU64::new(0),
            })
        });
        let state = inner.clone();
        let task = kestrel_sched::spawn("supervisor", move || {
            while !state.stop.load(Ordering::Acquire) {
                state.round();
                kestrel_sched::sleep(period);
            }
        })?;
        Some(Supervisor {
            inner,
            task: Some(task),
        })
    }

    /// Watch `service` with `policy`.
    pub fn watch<S: Send + 'static>(&self, service: &Arc<Service<S>>, policy: Policy) {
        let service: Arc<dyn Supervised> = service.clone();
        service.set_supervised(true);
        let watched = Watched {
            service: Arc::downgrade(&service),
            policy,
            restarts: Vec::new(),
            given_up: false,
        };
        in_kernel_heap(|| self.inner.watched.lock().push(watched));
    }

    pub fn stats(&self) -> SupervisorStats {
        SupervisorStats {
            restarts: self.inner.restarts.load(Ordering::Relaxed),
            stopped: self.inner.stopped.load(Ordering::Relaxed),
            given_up: self.inner.given_up.load(Ordering::Relaxed),
        }
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        self.inner.stop.store(true, Ordering::Release);
        if let Some(task) = self.task.take() {
            task.join();
        }
        for watched in self.inner.watched.lock().iter() {
            if let Some(service) = watched.service.upgrade() {
                service.set_supervised(false);
            }
        }
    }
}

impl Inner {
    /// Look at every service once.
    fn round(&self) {
        // The services are handled outside the lock: restarting one runs
        // code in its domain, which may take a while.
        let services: Vec<(usize, Arc<dyn Supervised>, Policy)> = in_kernel_heap(|| {
            let mut watched = self.watched.lock();
            watched.retain(|entry| entry.service.strong_count() > 0);
            watched
                .iter()
                .enumerate()
                .filter(|(_, entry)| !entry.given_up)
                .filter_map(|(index, entry)| Some((index, entry.service.upgrade()?, entry.policy)))
                .collect()
        });
        for (index, service, policy) in services {
            if let Some(deadline) = policy.deadline {
                let stopped = service.domain().stop_overdue(deadline);
                self.stopped.fetch_add(stopped as u64, Ordering::Relaxed);
            }
            if service.domain().is_alive() {
                continue;
            }
            let now = time::now();
            let allowed = {
                let mut watched = self.watched.lock();
                let Some(entry) = watched.get_mut(index) else {
                    continue;
                };
                entry
                    .restarts
                    .retain(|&at| now.saturating_sub(at) < policy.window);
                if entry.restarts.len() >= policy.max_restarts {
                    entry.given_up = true;
                    false
                } else {
                    true
                }
            };
            if !allowed {
                self.given_up.fetch_add(1, Ordering::Relaxed);
                kestrel_core::warn!(
                    "supervisor: {} failed too often; leaving it down",
                    service.domain().name()
                );
                continue;
            }
            if service.restart().is_ok() {
                self.restarts.fetch_add(1, Ordering::Relaxed);
                let mut watched = self.watched.lock();
                if let Some(entry) = watched.get_mut(index) {
                    in_kernel_heap(|| entry.restarts.push(now));
                }
            }
        }
    }
}
