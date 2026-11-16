// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for supervision: stopping calls that hang, restarting what
//! fails, and the fault-injection harness of the Stage 3 exit gate. The
//! faults in this file are deliberate.

use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;

use kestrel_core::exchange;
use kestrel_core::sync::{Once, SpinLock};
use kestrel_domain::inject::{self, Injected, Stale};
use kestrel_domain::{Domain, DomainError, Policy, Service, Supervisor};

use super::wait_until;

/// Where a call made in the background leaves its outcome.
type Outcome = Arc<SpinLock<Option<Result<u64, String>>>>;

/// Run `action` in `domain` on another task; return a slot for its
/// outcome and the task.
fn call_in_background(
    domain: &Arc<Domain>,
    action: fn() -> u64,
) -> Result<(Outcome, Arc<kestrel_core::task::Task>), String> {
    let outcome = Arc::new(SpinLock::new(None));
    let (slot, domain) = (outcome.clone(), domain.clone());
    let task = kestrel_sched::spawn("caller", move || {
        let result = domain
            .call(action)
            .map_err(|error| alloc::format!("{error:?}"));
        *slot.lock() = Some(result);
    })
    .ok_or_else(|| String::from("out of memory"))?;
    Ok((outcome, task))
}

fn stopped(outcome: &Outcome) -> bool {
    outcome.lock().as_ref().is_some_and(|result| {
        result
            .as_ref()
            .is_err_and(|error| error.contains("stopped from outside"))
    })
}

pub fn a_hung_call_is_stopped() -> Result<(), String> {
    for (kind, action) in [
        (
            "spinning",
            (|| loop {
                core::hint::spin_loop()
            }) as fn() -> u64,
        ),
        ("waiting", || {
            loop {
                kestrel_core::task::park()
            }
        }),
    ] {
        let domain = Domain::new("hung");
        let (outcome, task) = call_in_background(&domain, action)?;
        kestrel_sched::sleep(Duration::from_millis(20));
        check!(
            outcome.lock().is_none(),
            "the {} call ended by itself",
            kind
        );
        // A call younger than the deadline is left alone.
        check!(
            domain.stop_overdue(Duration::from_secs(60)) == 0,
            "a {} call was stopped before its deadline",
            kind
        );
        check!(
            domain.stop_overdue(Duration::from_millis(5)) == 1,
            "the overdue {} call was not found",
            kind
        );
        let ended = wait_until(Duration::from_secs(10), || outcome.lock().is_some());
        task.join();
        check!(
            ended && stopped(&outcome),
            "the {} call was not stopped: {:?}",
            kind,
            outcome.lock().clone()
        );
        check!(
            !domain.is_alive(),
            "a domain whose call was stopped is still alive"
        );
        let memory = domain.memory();
        check!(
            !memory.alive && memory.mapped_bytes == 0,
            "the stopped call's heap is still there"
        );
    }

    // `stop` ends every call and refuses new ones.
    let domain = Domain::new("stopping");
    let (first, one) = call_in_background(&domain, || {
        loop {
            kestrel_core::task::park()
        }
    })?;
    let (second, two) = call_in_background(&domain, || {
        loop {
            core::hint::spin_loop()
        }
    })?;
    kestrel_sched::sleep(Duration::from_millis(20));
    domain.stop();
    one.join();
    two.join();
    check!(
        stopped(&first) && stopped(&second),
        "stop did not end both calls"
    );
    check!(
        matches!(domain.call(|| 1), Err(DomainError::Dead)),
        "a stopped domain took a call"
    );
    Ok(())
}

/// A service that fails on request.
struct Fragile {
    calls: u64,
}

impl Fragile {
    fn new() -> Fragile {
        Fragile { calls: 0 }
    }

    fn poke(&mut self, fail: bool) -> u64 {
        if fail {
            panic!("asked to fail");
        }
        self.calls += 1;
        self.calls
    }
}

pub fn a_supervisor_restarts_and_gives_up() -> Result<(), String> {
    let service =
        Service::start("fragile", 1 << 20, Fragile::new).map_err(|e| alloc::format!("{e:?}"))?;
    let supervisor = Supervisor::start(Duration::from_millis(2)).ok_or("no supervisor")?;
    let policy = Policy {
        deadline: None,
        max_restarts: 3,
        window: Duration::from_secs(60),
    };
    supervisor.watch(&service, policy);
    for round in 1..=3 {
        check!(
            matches!(
                service.call(true, Fragile::poke),
                Err(DomainError::Fault(_))
            ),
            "round {} did not fault",
            round
        );
        let back = wait_until(Duration::from_secs(5), || service.domain().is_alive());
        check!(
            back,
            "the supervisor did not restart the service in round {}",
            round
        );
        check!(
            matches!(service.call(false, Fragile::poke), Ok(1)),
            "the restarted service did not start afresh"
        );
    }
    check!(supervisor.stats().restarts == 3, "{:?}", supervisor.stats());
    // A fourth fault within the window is one too many.
    let _ = service.call(true, Fragile::poke);
    let given_up = wait_until(Duration::from_secs(5), || supervisor.stats().given_up == 1);
    check!(
        given_up,
        "the supervisor did not give up: {:?}",
        supervisor.stats()
    );
    kestrel_sched::sleep(Duration::from_millis(20));
    check!(
        !service.domain().is_alive(),
        "a service that failed too often came back"
    );
    drop(supervisor);
    Ok(())
}

/// The worker of the fault-injection harness.
struct Worker {
    total: u64,
}

/// What the wild-pointer faults read through: set up once.
static STALE: Once<Stale> = Once::new();

impl Worker {
    fn new() -> Worker {
        Worker { total: 0 }
    }

    /// Add `value`, after failing in the way `fault` names (0: not at all).
    fn work(&mut self, value: u64, fault: u64) -> u64 {
        if let Some(kind) = (fault as usize)
            .checked_sub(1)
            .and_then(|index| Injected::ALL.get(index))
        {
            let stale = STALE.get().expect("set up before the first call");
            inject::fire(*kind, stale);
        }
        self.total += value;
        value * 2
    }
}

kestrel_domain::domain_interface! {
    interface Harness for Worker {
        fn work(value: u64, fault: u64) -> u64;
    }
}

/// A small random-number generator, for picking faults.
pub(super) struct XorShift(pub(super) u64);

impl XorShift {
    pub(super) fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

pub fn every_injected_fault_is_recovered() -> Result<(), String> {
    const ROUNDS: u64 = 150;
    STALE.call_once(Stale::new);
    let frames_before = kestrel_mem::report().uncommitted_frames();
    let live_before = exchange::stats().live;
    let service =
        Service::start("injected", 1 << 20, Worker::new).map_err(|e| alloc::format!("{e:?}"))?;
    let supervisor = Supervisor::start(Duration::from_millis(2)).ok_or("no supervisor")?;
    supervisor.watch(
        &service,
        Policy {
            deadline: Some(Duration::from_millis(30)),
            max_restarts: 10_000,
            window: Duration::from_secs(60),
        },
    );
    let mut random = XorShift(0x2545_F491_4F6C_DD1D);
    let injected = [const { AtomicUsize::new(0) }; 5];
    let mut recovered = 0;
    for round in 0..ROUNDS {
        let fault = if random.next().is_multiple_of(3) {
            1 + random.next() % Injected::ALL.len() as u64
        } else {
            0
        };
        let outcome = service.call((round, fault), |worker, (value, fault)| {
            worker.work(value, fault)
        });
        match (fault, &outcome) {
            (0, Ok(doubled)) if *doubled == round * 2 => {}
            (0, _) => {
                return Err(alloc::format!(
                    "round {round}: a call without a fault gave {:?}",
                    outcome.err()
                ));
            }
            (_, Ok(_)) => {
                return Err(alloc::format!(
                    "round {round}: the {:?} fault did not happen",
                    Injected::ALL[fault as usize - 1]
                ));
            }
            (_, Err(_)) => {
                injected[fault as usize - 1].fetch_add(1, Ordering::Relaxed);
                // The caller still holds its request: make it again, once
                // the supervisor has the service back.
                let replay = service.call_replaying(
                    || (round, 0),
                    |worker, (value, fault)| worker.work(value, fault),
                    20,
                );
                check!(
                    matches!(replay, Ok(doubled) if doubled == round * 2),
                    "round {}: the {:?} fault was not recovered from: {:?}",
                    round,
                    Injected::ALL[fault as usize - 1],
                    replay.err()
                );
                recovered += 1;
            }
        }
    }
    let counts: alloc::vec::Vec<usize> = injected
        .iter()
        .map(|count| count.load(Ordering::Relaxed))
        .collect();
    check!(
        counts.iter().all(|&count| count > 0),
        "not every kind of fault was injected: {:?}",
        counts
    );
    let total: usize = counts.iter().sum();
    check!(
        recovered == total,
        "{} of {} faults were recovered",
        recovered,
        total
    );
    check!(
        supervisor.stats().restarts as usize >= total && supervisor.stats().given_up == 0,
        "{:?} for {} faults",
        supervisor.stats(),
        total
    );
    drop(supervisor);
    drop(service);
    let frames_after = kestrel_mem::report().uncommitted_frames();
    check!(
        frames_after + 64 >= frames_before,
        "{} frames did not come back after {} faults",
        frames_before as isize - frames_after as isize,
        total
    );
    check!(
        exchange::stats().live == live_before,
        "{} exchange values were left behind",
        exchange::stats().live - live_before
    );
    kestrel_core::kprintln!(
        "        ({} faults injected: {} panics, {} hangs, {} blocked waits, {} wild pointers, {} out of memory; all recovered)",
        total,
        counts[0],
        counts[1],
        counts[2],
        counts[3],
        counts[4]
    );
    Ok(())
}
