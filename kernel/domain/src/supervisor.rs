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
//!    The start may fail or hang like any other call: it is made by a task
//!    of its own, and the supervisor goes on watching.
//! 4. **Replay.** Callers that still hold their request make it again
//!    (`Service::call_replaying`).

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;

use kestrel_core::sync::SpinLock;
use kestrel_core::task::Task;
use kestrel_core::time;
use kestrel_sync::WaitQueue;

use crate::tier2::Tier2;
use crate::{DomainError, Service, in_kernel_heap};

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

/// What a supervisor needs from what it watches: services in language
/// domains, and Tier 2 domains.
pub trait Supervised: Send + Sync {
    fn name(&self) -> &str;
    fn is_alive(&self) -> bool;
    /// Stop the calls older than `deadline`; return how many.
    fn stop_overdue(&self, deadline: Duration) -> usize;
    fn restart(&self) -> Result<u64, DomainError>;
    fn set_supervised(&self, supervised: bool);
    /// It has failed too often, and stays down: whoever waits for it to
    /// come back must be told that it does not.
    fn given_up(&self) {}
}

impl<S: Send + 'static> Supervised for Service<S> {
    fn name(&self) -> &str {
        self.domain().name()
    }

    fn is_alive(&self) -> bool {
        self.domain().is_alive()
    }

    fn stop_overdue(&self, deadline: Duration) -> usize {
        self.domain().stop_overdue(deadline)
    }

    fn restart(&self) -> Result<u64, DomainError> {
        Service::restart(self)
    }

    fn set_supervised(&self, supervised: bool) {
        self.supervised.store(supervised, Ordering::Release);
    }
}

impl Supervised for Tier2 {
    fn name(&self) -> &str {
        Tier2::name(self)
    }

    fn is_alive(&self) -> bool {
        Tier2::is_alive(self)
    }

    fn stop_overdue(&self, deadline: Duration) -> usize {
        Tier2::stop_overdue(self, deadline)
    }

    fn restart(&self) -> Result<u64, DomainError> {
        Tier2::restart(self)
    }

    fn set_supervised(&self, supervised: bool) {
        self.supervised.store(supervised, Ordering::Release);
    }
}

struct Watched {
    /// Names the entry while the list is not locked.
    key: u64,
    service: Weak<dyn Supervised>,
    /// A task is restarting it.
    restarting: bool,
    policy: Policy,
    /// When the restarts within the window were tried.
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
    next_key: AtomicU64,
    /// Restarts under way.
    under_way: AtomicUsize,
    /// Rung to have the next look now.
    bell: WaitQueue,
    rung: AtomicBool,
    stop: AtomicBool,
    restarts: AtomicU64,
    stopped: AtomicU64,
    given_up: AtomicU64,
}

/// Wakes a [`Supervisor`] before its period is over, see
/// [`Supervisor::alarm`].
#[derive(Clone)]
pub struct Alarm(Weak<Inner>);

impl Alarm {
    /// Something failed: look now.
    pub fn ring(&self) {
        if let Some(inner) = self.0.upgrade() {
            inner.rung.store(true, Ordering::SeqCst);
            inner.bell.wake_all();
        }
    }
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
                next_key: AtomicU64::new(0),
                under_way: AtomicUsize::new(0),
                bell: WaitQueue::new(),
                rung: AtomicBool::new(false),
                stop: AtomicBool::new(false),
                restarts: AtomicU64::new(0),
                stopped: AtomicU64::new(0),
                given_up: AtomicU64::new(0),
            })
        });
        let state = inner.clone();
        let task = kestrel_sched::spawn("supervisor", move || {
            // A restart under way may hang: watch it to its end.
            while !state.stop.load(Ordering::Acquire) || state.under_way.load(Ordering::Acquire) > 0
            {
                Inner::round(&state);
                state.bell.wait_until_timeout(period, || {
                    state.rung.swap(false, Ordering::SeqCst).then_some(())
                });
            }
        })?;
        Some(Supervisor {
            inner,
            task: Some(task),
        })
    }

    /// Watch `service` (a `Service` or a `Tier2` domain) with `policy`.
    pub fn watch<T: Supervised + 'static>(&self, service: &Arc<T>, policy: Policy) {
        let service: Arc<dyn Supervised> = service.clone();
        service.set_supervised(true);
        let watched = Watched {
            key: self.inner.next_key.fetch_add(1, Ordering::Relaxed),
            service: Arc::downgrade(&service),
            restarting: false,
            policy,
            restarts: Vec::new(),
            given_up: false,
        };
        in_kernel_heap(|| self.inner.watched.lock().push(watched));
    }

    /// Treat everything watched by `policy` from now on. What happened
    /// before does not count any more, and a service it had given up on
    /// gets another chance.
    pub fn set_policy(&self, policy: Policy) {
        for entry in self.inner.watched.lock().iter_mut() {
            entry.policy = policy;
            entry.restarts.clear();
            entry.given_up = false;
        }
    }

    /// For telling it that something has failed, so that it need not find
    /// out by itself at the end of its period.
    pub fn alarm(&self) -> Alarm {
        Alarm(Arc::downgrade(&self.inner))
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
        self.alarm().ring();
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
    fn round(self: &Arc<Self>) {
        // The services are handled outside the lock: restarting one runs
        // code in its domain, which may take a while.
        let services: Vec<(u64, Arc<dyn Supervised>, Policy)> = in_kernel_heap(|| {
            let mut watched = self.watched.lock();
            watched.retain(|entry| entry.service.strong_count() > 0);
            watched
                .iter()
                .filter(|entry| !entry.given_up)
                .filter_map(|entry| Some((entry.key, entry.service.upgrade()?, entry.policy)))
                .collect()
        });
        for (key, service, policy) in services {
            if let Some(deadline) = policy.deadline {
                let stopped = service.stop_overdue(deadline);
                self.stopped.fetch_add(stopped as u64, Ordering::Relaxed);
            }
            if service.is_alive() || self.stop.load(Ordering::Acquire) {
                continue;
            }
            let now = time::now();
            let allowed = {
                let mut watched = self.watched.lock();
                let Some(entry) = watched.iter_mut().find(|entry| entry.key == key) else {
                    continue;
                };
                if entry.restarting {
                    continue;
                }
                entry
                    .restarts
                    .retain(|&at| now.saturating_sub(at) < policy.window);
                if entry.restarts.len() >= policy.max_restarts {
                    entry.given_up = true;
                    false
                } else {
                    // Every attempt counts, or a service whose start fails
                    // would be started forever.
                    in_kernel_heap(|| entry.restarts.push(now));
                    entry.restarting = true;
                    true
                }
            };
            if !allowed {
                self.given_up.fetch_add(1, Ordering::Relaxed);
                kestrel_core::warn!(
                    "supervisor: {} failed too often; leaving it down",
                    service.name()
                );
                service.given_up();
                continue;
            }
            self.under_way.fetch_add(1, Ordering::AcqRel);
            let supervisor = self.clone();
            let started = kestrel_sched::spawn("restart", move || {
                if service.restart().is_ok() {
                    supervisor.restarts.fetch_add(1, Ordering::Relaxed);
                }
                drop(service);
                supervisor.restarted(key);
            });
            if started.is_none() {
                // Out of memory: again at the next look.
                self.restarted(key);
            }
        }
    }

    /// The restart of entry `key` is over, and may have failed.
    fn restarted(&self, key: u64) {
        let mut watched = self.watched.lock();
        if let Some(entry) = watched.iter_mut().find(|entry| entry.key == key) {
            entry.restarting = false;
        }
        drop(watched);
        self.under_way.fetch_sub(1, Ordering::AcqRel);
        self.rung.store(true, Ordering::SeqCst);
        self.bell.wake_all();
    }
}
