// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for what lets whole drivers run in domains: faults inside
//! spin-lock sections and kernel services called from a domain.
//! The panics in this file are deliberate.

use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use core::time::Duration;

use kestrel_core::cpu;
use kestrel_core::mm::current_heap_id;
use kestrel_core::recover::{AbortToken, catch_abortable, outside};
use kestrel_core::sync::{SpinLock, irq};
use kestrel_core::task::{PreemptGuard, Task};
use kestrel_core::time;
use kestrel_domain::{Domain, DomainError};
use kestrel_sync::Mutex;

/// Spin for ever, in a way the compiler leaves alone.
fn hang() -> ! {
    loop {
        core::hint::spin_loop();
    }
}

/// Interrupts every CPU every few milliseconds while it exists, as a
/// supervisor's timers do: a CPU with one task has no tick of its own.
struct Ticker(Arc<AtomicBool>, Arc<Task>);

impl Ticker {
    fn start() -> Result<Ticker, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let seen = stop.clone();
        let task = kestrel_sched::spawn("ticker", move || {
            while !seen.load(Ordering::Acquire) {
                kestrel_sched::sleep(Duration::from_millis(3));
                (0..cpu::count()).for_each(cpu::kick);
            }
        })
        .ok_or_else(|| String::from("out of memory"))?;
        Ok(Ticker(stop, task))
    }
}

impl Drop for Ticker {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
        self.1.join();
    }
}

/// Somebody spins on a domain's lock when its holder dies: only a stop gets them out.
/// Each on a CPU of its own, as the holder keeps the one it is on.
fn a_waiter_is_stopped() -> Result<(), String> {
    let domain = Domain::new("waited-for");
    let lock = domain
        .call(|| Arc::new(SpinLock::new(0u32)))
        .map_err(|error| alloc::format!("{error:?}"))?;
    let holding = Arc::new(AtomicBool::new(false));
    let die = Arc::new(AtomicBool::new(false));
    let outcomes: [Arc<Mutex<Option<String>>>; 2] =
        core::array::from_fn(|_| Arc::new(Mutex::new(None)));
    let note = |slot: &Arc<Mutex<Option<String>>>| {
        let slot = slot.clone();
        move |outcome: Result<u32, DomainError>| {
            *slot.lock() = Some(alloc::format!("{outcome:?}"));
        }
    };

    let (held, go, inside) = (holding.clone(), die.clone(), lock.clone());
    let (callee, done) = (domain.clone(), note(&outcomes[0]));
    let holder = kestrel_sched::spawn_on(0, "lock-holder", move || {
        done(callee.call(move || {
            let _value = inside.lock();
            held.store(true, Ordering::Release);
            while !go.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
            panic!("with a spin lock held")
        }));
    })
    .ok_or("out of memory")?;
    let (callee, done, waiting) = (domain.clone(), note(&outcomes[1]), lock.clone());
    let waiter = kestrel_sched::spawn_on(1, "lock-waiter", move || {
        while !holding.load(Ordering::Acquire) {
            kestrel_sched::sleep(Duration::from_millis(1));
        }
        done(callee.call(move || {
            die.store(true, Ordering::Release);
            *waiting.lock()
        }));
    })
    .ok_or("out of memory")?;
    // Freeing the handle would touch the lock's heap, which is about to go.
    core::mem::forget(lock);
    holder.join();
    // The waiter spins on until somebody ends the domain's calls.
    kestrel_sched::sleep(Duration::from_millis(5));
    let still_in = outcomes[1].lock().is_none();
    domain.stop();
    waiter.join();
    let [first, second] = outcomes.map(|slot| slot.lock().take().unwrap_or_default());
    check!(
        first.contains("with a spin lock held"),
        "the panic was not recovered: {}",
        first
    );
    check!(
        still_in && second.contains("stopped from outside"),
        "the call waiting for the abandoned lock ended with {}",
        second
    );
    Ok(())
}

pub fn a_fault_under_a_domains_spin_lock_is_recovered() -> Result<(), String> {
    let domain = Domain::new("locked");
    // The `Arc`, and the lock in it, are in the domain's heap.
    let lock = domain
        .call(|| Arc::new(SpinLock::new(0u32)))
        .map_err(|error| alloc::format!("{error:?}"))?;

    // The lock keeps the holder on its CPU, with interrupts on.
    let inside = lock.clone();
    let seen = domain.call(move || {
        let mut value = inside.lock();
        *value += 1;
        let first = (
            irq::enabled(),
            PreemptGuard::held(),
            inside.try_lock().is_none(),
        );
        drop(value);
        (first, PreemptGuard::held(), *inside.lock())
    });
    check!(
        matches!(seen, Ok(((true, true, true), false, 1))),
        "a lock in a domain's heap behaves differently: {:?}",
        seen
    );

    if cpu::online_count() > 1 {
        a_waiter_is_stopped()?;
    }
    let inside = lock.clone();
    let outcome = domain.call(move || -> u32 {
        let _value = inside.lock();
        panic!("with a spin lock held")
    });
    check!(
        matches!(&outcome, Err(DomainError::Fault(fault)) if fault.message().contains("spin lock")),
        "the panic was not recovered: {:?}",
        outcome
    );
    check!(
        !PreemptGuard::held() && irq::enabled(),
        "the abandoned lock still keeps the task on its CPU"
    );
    core::mem::forget(lock);
    domain.stop();
    check!(!domain.memory().alive, "the domain's heap is still there");

    // Hanging with the lock held: nothing else runs on this CPU, so the
    // call has to notice by itself that its time is up.
    domain.restart();
    let token = AbortToken::with_limit(Duration::from_millis(30));
    let heap = domain.call(|| Arc::new(SpinLock::new(0u32)));
    let lock = heap.map_err(|error| alloc::format!("{error:?}"))?;
    let _ticker = Ticker::start()?;
    let start = time::now();
    let outcome = catch_abortable(&token, move || {
        let _value = lock.lock();
        hang()
    });
    let took = time::now() - start;
    check!(outcome.is_err(), "a hang with a lock held came back");
    check!(
        took >= Duration::from_millis(30) && took < Duration::from_secs(5),
        "it was stopped after {:?}",
        took
    );
    check!(!token.is_requested(), "somebody else asked it to stop");
    check!(
        !PreemptGuard::held(),
        "the stopped call still keeps the task on its CPU"
    );
    Ok(())
}

pub fn kernel_work_inside_a_domain_is_finished() -> Result<(), String> {
    let _ticker = Ticker::start()?;
    let domain = Domain::new("caller");
    let steps = Arc::new(AtomicUsize::new(0));
    let progress = steps.clone();
    let heaps = domain.call(move || {
        let own = current_heap_id();
        let there = outside(|| {
            let nested = outside(current_heap_id);
            progress.fetch_add(1, Ordering::AcqRel);
            (current_heap_id(), nested)
        });
        (own, there, current_heap_id())
    });
    let Ok((Some(own), (None, None), Some(back))) = heaps else {
        return Err(alloc::format!("the heaps were {heaps:?}"));
    };
    check!(own == back, "the call came back to another heap");

    // Stopped while in the kernel's code: that is finished first, and the
    // call ends when it comes back. The time does not count as the call's.
    let token = AbortToken::with_limit(Duration::from_millis(20));
    let stopper = token.clone();
    let (progress, after) = (steps.clone(), Arc::new(AtomicBool::new(false)));
    let came_back = after.clone();
    let counted = token.clone();
    let measured = Arc::new(SpinLock::new(Duration::ZERO));
    let measure = measured.clone();
    let outcome = catch_abortable(&token, move || {
        outside(|| {
            kestrel_sched::sleep(Duration::from_millis(60));
            *measure.lock() = counted.running_for();
            stopper.abort();
            kestrel_sched::sleep(Duration::from_millis(5));
            // A call into a domain from here can still be stopped.
            let inner = AbortToken::with_limit(Duration::from_millis(5));
            if catch_abortable(&inner, || hang()).is_err() {
                progress.fetch_add(1, Ordering::AcqRel);
            }
        });
        came_back.store(true, Ordering::Release);
    });
    check!(outcome.is_err(), "the stopped call went on");
    check!(
        steps.load(Ordering::Acquire) == 2,
        "the kernel's part of the call was cut short"
    );
    check!(
        !after.load(Ordering::Acquire),
        "the call went on after the kernel's part"
    );
    let counted = *measured.lock();
    check!(
        counted < Duration::from_millis(20),
        "60 ms in the kernel counted as {:?} of the call",
        counted
    );

    // The same call without a stop runs to its end: the time outside is not
    // held against its limit.
    let token = AbortToken::with_limit(Duration::from_millis(20));
    let outcome = catch_abortable(&token, || {
        outside(|| kestrel_sched::sleep(Duration::from_millis(60)));
        7
    });
    check!(
        matches!(outcome, Ok(7)),
        "a call was stopped for time it spent in the kernel: {:?}",
        outcome
    );
    Ok(())
}
