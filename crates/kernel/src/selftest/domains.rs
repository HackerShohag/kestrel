// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for panic recovery and isolation domains. The panics in this
//! file are deliberate.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};

use kestrel_core::cpu;
use kestrel_core::recover::catch;
use kestrel_core::task::{self, PreemptGuard};
use kestrel_domain::{Domain, DomainError};
use kestrel_sync::Mutex;

pub fn a_panic_is_caught() -> Result<(), String> {
    // No panic: the value comes through.
    let value = catch(|| 6 * 7).map_err(|fault| alloc::format!("{fault}"))?;
    check!(value == 42, "the call returned {}", value);

    // A panic: the caller gets the message and carries on.
    let outcome = catch(|| -> u32 { panic!("deliberate failure number {}", 7) });
    let Err(fault) = outcome else {
        return Err(String::from("a panicking call returned a value"));
    };
    check!(
        fault.message().contains("deliberate failure number 7"),
        "the fault says: {}",
        fault.message()
    );
    check!(
        fault.message().contains("domains.rs"),
        "the fault does not say where: {}",
        fault.message()
    );

    // Failures that are not written as `panic!`.
    let index = catch(|| {
        let numbers = alloc::vec![1, 2, 3];
        let position = core::hint::black_box(7);
        numbers[position]
    });
    check!(index.is_err(), "an out-of-bounds index did not fault");
    let unwrap = catch(|| core::hint::black_box(None::<u32>).expect("nothing there"));
    check!(
        unwrap.is_err_and(|fault| fault.message().contains("nothing there")),
        "a failed expect did not fault"
    );

    // Work goes on as before.
    let boxed = catch(|| Box::new([7u8; 300])).map_err(|fault| alloc::format!("{fault}"))?;
    check!(
        boxed.iter().all(|&byte| byte == 7),
        "a later call returned garbage"
    );
    Ok(())
}

pub fn nested_and_repeated_faults() -> Result<(), String> {
    // An inner fault is the inner call's business only.
    let outer = catch(|| {
        let inner = catch(|| -> u32 { panic!("inner") });
        (inner.is_err(), 5)
    });
    check!(
        matches!(outer, Ok((true, 5))),
        "an inner fault escaped or was lost"
    );
    // An outer fault after an inner call that went well.
    let outer = catch(|| -> u32 {
        let inner = catch(|| 1).unwrap_or(0);
        panic!("outer after inner returned {inner}")
    });
    check!(
        outer.is_err_and(|fault| fault.message().contains("outer after inner returned 1")),
        "the outer fault was lost"
    );

    // Many faults in a row, on every CPU at once.
    const ROUNDS: usize = 20;
    let wrong = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::new();
    for index in 0..cpu::online_count() {
        let wrong = wrong.clone();
        let task = kestrel_sched::spawn_on(index, "faulty", move || {
            for round in 0..ROUNDS {
                let outcome = catch(move || {
                    task::yield_now();
                    if round % 2 == 0 {
                        panic!("round {round} on CPU {index}");
                    }
                    round * 10 + index
                });
                let expected = match &outcome {
                    Ok(value) => round % 2 == 1 && *value == round * 10 + index,
                    Err(fault) => round % 2 == 0 && fault.message().contains("round"),
                };
                if !expected {
                    wrong.fetch_add(1, Ordering::Relaxed);
                }
            }
        })
        .ok_or_else(|| String::from("out of memory"))?;
        tasks.push(task);
    }
    for task in &tasks {
        task.join();
    }
    check!(
        wrong.load(Ordering::Relaxed) == 0,
        "{} calls gave the wrong outcome",
        wrong.load(Ordering::Relaxed)
    );
    Ok(())
}

pub fn what_a_fault_leaves_behind() -> Result<(), String> {
    static LOCKED: Mutex<u32> = Mutex::new(0);
    let shared = Arc::new(AtomicUsize::new(0));
    let witness = shared.clone();

    let outcome = catch(move || {
        let _owned = witness;
        let mut value = LOCKED.lock();
        *value = 1;
        let _stay = PreemptGuard::new();
        panic!("with a lock and a guard held");
    });
    check!(outcome.is_err(), "the call did not fault");

    // The lock was never released: nobody can see the half-done update.
    check!(
        LOCKED.try_lock().is_none(),
        "a lock held by an abandoned call is free"
    );
    // The preemption guard is gone with the call; the task is not stuck
    // with preemption off.
    check!(
        !PreemptGuard::held(),
        "a guard of the abandoned call still counts"
    );
    task::yield_now();
    // What the call owned is leaked, not freed: its destructors never ran.
    check!(
        Arc::strong_count(&shared) == 2,
        "an object owned by the abandoned call was dropped"
    );
    Ok(())
}

pub fn domains_contain_faults() -> Result<(), String> {
    let domain = Domain::new("test driver");
    check!(
        domain.is_alive() && domain.fault_count() == 0,
        "a new domain is not in its initial state"
    );
    let sum = domain.call(|| (1..=10).sum::<u32>());
    check!(
        matches!(sum, Ok(55)),
        "a call into a healthy domain gave {:?}",
        sum.ok()
    );

    let crash = domain.call(|| -> u32 { panic!("the driver hit a bug") });
    check!(
        matches!(crash, Err(DomainError::Fault(_))),
        "the fault was not reported"
    );
    check!(
        !domain.is_alive() && domain.fault_count() == 1,
        "the domain is not marked as faulted"
    );
    check!(
        domain
            .last_fault()
            .is_some_and(|message| message.contains("the driver hit a bug")),
        "the fault message was not kept"
    );

    // Until it is restarted, the domain is not entered.
    let entered = Arc::new(AtomicUsize::new(0));
    let counter = entered.clone();
    let refused = domain.call(move || counter.fetch_add(1, Ordering::Relaxed));
    check!(
        matches!(refused, Err(DomainError::Dead)),
        "a faulted domain accepted a call"
    );
    check!(
        entered.load(Ordering::Relaxed) == 0,
        "the refused call ran anyway"
    );

    // After a restart it works again, as a new incarnation.
    check!(
        domain.restart() == 1 && domain.generation() == 1,
        "the restart was not counted"
    );
    let again = domain.call(|| 9);
    check!(matches!(again, Ok(9)), "the restarted domain does not work");

    // One domain's fault is not another's.
    let other = Domain::new("other");
    let _ = domain.call(|| panic!("again"));
    check!(
        matches!(other.call(|| 3), Ok(3)),
        "a healthy domain was affected by another's fault"
    );
    check!(
        domain.fault_count() == 2 && other.fault_count() == 0,
        "faults were counted against the wrong domain"
    );
    Ok(())
}
