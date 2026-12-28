// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for panic recovery and isolation domains. The panics in this
//! file are deliberate.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use core::task::{Poll, Waker};
use core::time::Duration;

use kestrel_core::cpu;
use kestrel_core::recover::catch;
use kestrel_core::sync::SpinLock;
use kestrel_core::task::{self, PreemptGuard};
use kestrel_core::time;
use kestrel_domain::{Domain, DomainError, Life};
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

/// Fill a good part of a megabyte with small and large blocks, check that
/// they hold what was written, and return how many bytes were asked for.
fn exercise_heap() -> usize {
    let small: Vec<Vec<u8>> = (0..512)
        .map(|index| alloc::vec![index as u8; 700])
        .collect();
    let large = alloc::vec![0xA5u8; 600 * 1024];
    let text: String = (0..200).map(|index| alloc::format!("{index} ")).collect();
    let intact = small
        .iter()
        .enumerate()
        .all(|(index, block)| block.iter().all(|&byte| byte == index as u8))
        && large.iter().all(|&byte| byte == 0xA5)
        && text.ends_with("199 ");
    assert!(intact, "memory from the domain heap lost its contents");
    small.len() * 700 + large.len() + text.len()
}

pub fn a_faulted_domain_gives_its_memory_back() -> Result<(), String> {
    const MIB: usize = 1 << 20;
    let domain = Domain::new("hungry");
    check!(
        domain.memory().mapped_bytes == 0,
        "a new domain already holds memory"
    );

    // Memory allocated inside comes from the domain's heap, not the
    // kernel's, and blocks cross the boundary in both directions.
    let from_outside = alloc::vec![3u8; 5000];
    let outcome = domain.call(move || {
        let asked = exercise_heap();
        // Allocated outside, freed inside; allocated inside, freed outside.
        drop(from_outside);
        (asked, alloc::vec![4u8; 5000])
    });
    let Ok((asked, from_inside)) = outcome else {
        return Err(String::from("a call that only allocates faulted"));
    };
    let memory = domain.memory();
    check!(
        memory.mapped_bytes >= asked && memory.mapped_bytes < 4 * MIB,
        "{} bytes were asked for and the domain holds {}",
        asked,
        memory.mapped_bytes
    );
    check!(
        (from_inside.as_ptr() as usize) >> 44 == 0xFFFFD,
        "a block allocated inside is at {:p}, outside the domain heap area",
        from_inside.as_ptr()
    );
    check!(
        from_inside.iter().all(|&byte| byte == 4),
        "a block handed out of the domain is damaged"
    );
    drop(from_inside);
    // Everything was freed again; the pages stay with the domain.
    let memory = domain.memory();
    check!(
        memory.used_bytes <= 64 * 1024 && memory.mapped_bytes >= asked,
        "after freeing, {} bytes are in use of {} held",
        memory.used_bytes,
        memory.mapped_bytes
    );

    // One fault and restart first, so that page tables which are built
    // once and kept do not count below.
    let _ = domain.call(|| -> usize { panic!("warming up after {} bytes", exercise_heap()) });
    domain.restart();
    // The last call of every round leaves its stack in the cache of stacks,
    // and so does this one: a fault takes a stack out of the cache for
    // good, and the tests before may have emptied it.
    check!(
        domain.call(exercise_heap).is_ok(),
        "the restarted domain cannot allocate"
    );

    let records = Life::records();
    // What the domain holds now goes with it at the end.
    let held = domain.memory().mapped_bytes / 4096;
    let before = kestrel_mem::report().uncommitted_frames() + held;
    let mut lowest = before;
    for round in 0..12 {
        let crash = domain.call(move || -> usize {
            let asked = exercise_heap();
            // Left behind on purpose: nothing will ever free these.
            core::mem::forget(alloc::vec![round as u8; MIB]);
            panic!("round {round} failed with {asked} bytes in use");
        });
        check!(
            matches!(crash, Err(DomainError::Fault(_))),
            "round {} did not fault",
            round
        );
        // The heap went with the fault, not with the restart.
        let memory = domain.memory();
        check!(
            !memory.alive && memory.mapped_bytes == 0,
            "a faulted domain still holds {} bytes",
            memory.mapped_bytes
        );
        lowest = lowest.min(kestrel_mem::report().uncommitted_frames());
        domain.restart();
        let alive = domain.call(exercise_heap);
        check!(alive.is_ok(), "the restarted domain cannot allocate");
        lowest = lowest.min(kestrel_mem::report().uncommitted_frames() + 1024);
    }
    drop(domain);
    check!(
        Life::records() < records,
        "{} lives left their record behind",
        Life::records() + 1 - records
    );
    let after = kestrel_mem::report().uncommitted_frames();
    // Twelve rounds of two megabytes each would be 6000 frames if they
    // leaked. A handful may sit in per-CPU caches.
    check!(
        after + 16 >= before,
        "{} frames did not come back after twelve faults",
        before as isize - after as isize
    );
    check!(
        lowest + 2048 >= before,
        "memory piled up between restarts: {} frames at the lowest point",
        before as isize - lowest as isize
    );
    Ok(())
}

pub fn a_pointer_into_a_dead_domain_faults() -> Result<(), String> {
    // A domain smuggles a box out through a slot the kernel owns.
    let slot: Arc<SpinLock<Option<Box<u64>>>> = Arc::new(SpinLock::new(None));
    let domain = Domain::new("leaky");
    let inside = slot.clone();
    let stored = domain.call(move || {
        let boxed = Box::new(0xC0FFEE_u64);
        *inside.lock() = Some(boxed);
    });
    check!(stored.is_ok(), "the call faulted");

    // While the domain lives, the box is as good as any.
    let boxed = slot.lock().take();
    let Some(boxed) = boxed else {
        return Err(String::from("the box did not arrive"));
    };
    check!(*boxed == 0xC0FFEE, "the box holds {:#x}", *boxed);

    // The domain dies. Its heap is gone, and the box with it.
    let _ = domain.call(|| panic!("the end"));
    check!(!domain.memory().alive, "the heap outlived the fault");

    // Reading through the stale pointer is a fault of whoever does it,
    // contained like any other, and not a read of somebody else's memory.
    let outcome = catch(move || *boxed);
    let Err(fault) = outcome else {
        return Err(String::from(
            "a pointer into a destroyed heap could be read",
        ));
    };
    check!(
        fault.message().contains("kernel fault at 0xffffd"),
        "the fault says: {}",
        fault.message()
    );

    // The same from inside another domain: that domain takes the fault.
    let other = Domain::new("bystander");
    let stale: Arc<SpinLock<Option<Vec<u32>>>> = Arc::new(SpinLock::new(None));
    let inside = stale.clone();
    domain.restart();
    let stored = domain.call(move || {
        let numbers = alloc::vec![7u32; 1000];
        *inside.lock() = Some(numbers);
    });
    check!(stored.is_ok(), "the restarted domain faulted");
    domain.restart();
    let numbers = stale.lock().take();
    let Some(numbers) = numbers else {
        return Err(String::from("the vector did not arrive"));
    };
    let outcome = other.call(move || numbers.iter().sum::<u32>());
    check!(
        matches!(outcome, Err(DomainError::Fault(_))) && !other.is_alive(),
        "a domain that used a stale pointer was not stopped"
    );

    // Nothing of this hurt the kernel or the first domain.
    check!(
        matches!(
            domain.call(|| core::hint::black_box(alloc::vec![1u8; 100]).len()),
            Ok(100)
        ),
        "the first domain does not work any more"
    );
    Ok(())
}

pub fn a_domain_cannot_take_all_memory() -> Result<(), String> {
    const LIMIT: usize = 1 << 20;
    let before = kestrel_mem::report().uncommitted_frames();
    let domain = Domain::with_memory_limit("greedy", LIMIT);
    let outcome = domain.call(|| {
        let mut hoard = Vec::new();
        for _ in 0..4096 {
            hoard.push(alloc::vec![1u8; 16 * 1024]);
        }
        hoard.len()
    });
    let Err(DomainError::Fault(fault)) = outcome else {
        return Err(String::from("a domain allocated far beyond its limit"));
    };
    check!(
        fault.message().contains("allocation"),
        "the fault says: {}",
        fault.message()
    );
    drop(domain);
    let after = kestrel_mem::report().uncommitted_frames();
    check!(
        after + 16 >= before,
        "{} frames did not come back",
        before as isize - after as isize
    );

    // Within the limit there is no problem, and a single request larger
    // than the limit is refused without taking anything.
    let domain = Domain::with_memory_limit("modest", LIMIT);
    // `black_box` keeps the compiler from dropping an allocation whose
    // contents nobody looks at.
    let fits = domain.call(|| core::hint::black_box(alloc::vec![2u8; LIMIT / 2]).len());
    check!(
        matches!(fits, Ok(n) if n == LIMIT / 2),
        "half the limit did not fit"
    );
    let too_much = domain.call(|| core::hint::black_box(alloc::vec![2u8; 2 * LIMIT]).len());
    check!(
        matches!(too_much, Err(DomainError::Fault(_))),
        "twice the limit fitted"
    );
    check!(
        domain.memory().limit_bytes == LIMIT,
        "the limit is reported as {}",
        domain.memory().limit_bytes
    );
    Ok(())
}

pub fn what_the_kernel_owns_survives_a_domain() -> Result<(), String> {
    // A list the kernel owns grows while a domain appends to it. Growth
    // happens under the list's spin lock, where allocations are always the
    // kernel's, so the list must outlive the domain.
    let list: Arc<SpinLock<Vec<u64>>> = Arc::new(SpinLock::new(Vec::new()));
    let kept: Arc<SpinLock<Option<Box<[u8; 300]>>>> = Arc::new(SpinLock::new(None));
    let domain = Domain::new("short-lived");
    let (inside_list, inside_kept) = (list.clone(), kept.clone());
    let crash = domain.call(move || {
        for value in 0..5000u64 {
            inside_list.lock().push(value);
        }
        // An object for the rest of the kernel, allocated on purpose from
        // the kernel heap.
        let object = kestrel_core::mm::in_kernel_heap(|| Box::new([9u8; 300]));
        *inside_kept.lock() = Some(object);
        // A task started from inside is the kernel's too.
        let worker = kestrel_sched::spawn("from a domain", || {});
        if let Some(worker) = worker {
            worker.join();
        }
        panic!("done");
    });
    check!(crash.is_err(), "the call did not fault");
    drop(domain);

    let sum: u64 = list.lock().iter().sum();
    check!(
        list.lock().len() == 5000 && sum == 4999 * 5000 / 2,
        "the kernel's list was damaged: {} entries, sum {}",
        list.lock().len(),
        sum
    );
    check!(
        (list.lock().as_ptr() as usize) >> 44 != 0xFFFFD,
        "the kernel's list lives in a domain heap"
    );
    let object = kept.lock().take();
    check!(
        object.is_some_and(|object| object.iter().all(|&byte| byte == 9)),
        "an object from the kernel heap did not survive"
    );
    Ok(())
}

/// A domain dies while it has timers running: one of a sleep, one that is
/// to wake a future, and one of a future that runs on without it. They go
/// off when its heap is gone.
pub fn a_timer_outlives_its_domain() -> Result<(), String> {
    const LATER: Duration = Duration::from_millis(50);
    let finished = Arc::new(AtomicBool::new(false));
    let domain = Domain::new("asleep");
    let inside = finished.clone();
    let crash = domain.call(move || {
        drop(kestrel_async::spawn(async move {
            kestrel_async::sleep(LATER).await;
            inside.store(true, Ordering::SeqCst);
        }));
        let _alarm = kestrel_sched::wake_at(time::now() + LATER, Waker::noop().clone());
        let mut alarm = None;
        kestrel_async::block_on(core::future::poll_fn(|context| -> Poll<()> {
            alarm = Some(kestrel_sched::wake_at(
                time::now() + LATER,
                context.waker().clone(),
            ));
            panic!("while two timers are running")
        }));
    });
    check!(
        matches!(&crash, Err(DomainError::Fault(fault)) if fault.message().contains("two timers")),
        "the call ended as {:?}",
        crash
    );
    drop(domain);
    super::wait_until(Duration::from_secs(2), || finished.load(Ordering::SeqCst));
    kestrel_sched::sleep(LATER);
    check!(
        finished.load(Ordering::SeqCst),
        "a future did not outlive the domain that spawned it"
    );
    Ok(())
}

/// A task whose domain is stopped while it sleeps ends, and is gone: the
/// timer does not keep it until the sleep would have been over.
pub fn a_task_stopped_in_its_sleep_is_gone() -> Result<(), String> {
    let domain = Arc::new(Domain::new("oversleeping"));
    let asleep = Arc::new(AtomicBool::new(false));
    let (inside, started) = (domain.clone(), asleep.clone());
    let task = kestrel_sched::spawn("oversleeps", move || {
        let _ = inside.call(move || {
            started.store(true, Ordering::SeqCst);
            kestrel_sched::sleep(Duration::from_secs(600));
        });
    })
    .ok_or("out of memory")?;
    super::wait_until(Duration::from_secs(5), || asleep.load(Ordering::SeqCst));
    kestrel_sched::sleep(Duration::from_millis(20));
    domain.stop();
    let mine = || Arc::strong_count(&task) == 1;
    check!(
        super::wait_until(Duration::from_secs(5), mine),
        "{} references to a task that ended",
        Arc::strong_count(&task) - 1
    );
    Ok(())
}

/// Whoever still refers to a task that has finished, like a waker in the
/// heap of a domain that is gone, must not keep its stack.
pub fn finished_tasks_keep_no_stack() -> Result<(), String> {
    const TASKS: usize = 64;
    let frames = || kestrel_core::mm::frame::stats().free;
    let mut finished = Vec::new();
    let before = frames();
    for _ in 0..TASKS {
        let task = kestrel_sched::spawn("short", || ()).ok_or("out of memory")?;
        task.join();
        finished.push(task);
    }
    let gone = before.saturating_sub(frames());
    // A stack is 16 frames; what is left of a task is far less than one.
    check!(
        gone < TASKS * 8,
        "{} finished tasks keep {} frames",
        TASKS,
        gone
    );
    Ok(())
}

pub fn a_call_too_late_is_refused() -> Result<(), String> {
    // Calls that come in at the very moment another one faults have not
    // begun: they are turned away, and are no faults of the domain's.
    for round in 0..200 {
        let domain = Domain::new("late");
        let entered = Arc::new(AtomicUsize::new(0));
        let faults = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        for index in 0..cpu::online_count() {
            let (domain, entered, faults) = (domain.clone(), entered.clone(), faults.clone());
            let task = kestrel_sched::spawn_on(index, "late caller", move || {
                loop {
                    let counter = entered.clone();
                    let outcome = domain.call(move || {
                        if counter.fetch_add(1, Ordering::Relaxed) == 100 {
                            panic!("one caller fails");
                        }
                    });
                    match outcome {
                        Ok(()) => {}
                        Err(DomainError::Fault(_)) => {
                            faults.fetch_add(1, Ordering::Relaxed);
                            break;
                        }
                        Err(_) => break,
                    }
                }
            })
            .ok_or_else(|| String::from("out of memory"))?;
            tasks.push(task);
        }
        for task in &tasks {
            task.join();
        }
        let seen = faults.load(Ordering::Relaxed);
        check!(
            seen == 1 && domain.fault_count() == 1,
            "round {}: {} callers saw a fault, the domain counted {}",
            round,
            seen,
            domain.fault_count()
        );
    }
    Ok(())
}

pub fn calls_in_flight_keep_their_heap() -> Result<(), String> {
    // Every CPU works inside one domain, allocating all the time. One of
    // the calls faults. The others are in the middle of using the heap:
    // it has to last until the last of them has left, and then go.
    let domain = Domain::new("busy");
    let started = Arc::new(AtomicUsize::new(0));
    let damaged = Arc::new(AtomicUsize::new(0));
    let refused = Arc::new(AtomicUsize::new(0));
    let cpus = cpu::online_count();
    let mut tasks = Vec::new();
    for index in 0..cpus {
        let (domain, started, damaged, refused) = (
            domain.clone(),
            started.clone(),
            damaged.clone(),
            refused.clone(),
        );
        let task = kestrel_sched::spawn_on(index, "caller", move || {
            for round in 0..40 {
                let counter = started.clone();
                let outcome = domain.call(move || {
                    counter.fetch_add(1, Ordering::Relaxed);
                    let blocks: Vec<Vec<u64>> = (0..64)
                        .map(|block| alloc::vec![(index * 1000 + block) as u64; 200])
                        .collect();
                    task::yield_now();
                    if index == 0 && round == 10 {
                        panic!("one caller fails");
                    }
                    blocks.iter().enumerate().all(|(block, values)| {
                        values
                            .iter()
                            .all(|&value| value == (index * 1000 + block) as u64)
                    })
                });
                match outcome {
                    Ok(true) => {}
                    Ok(false) => {
                        damaged.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(DomainError::Dead) => {
                        refused.fetch_add(1, Ordering::Relaxed);
                        break;
                    }
                    Err(DomainError::Fault(_)) => break,
                    // A language domain never refuses a call.
                    Err(DomainError::Refused(_)) => {
                        damaged.fetch_add(1, Ordering::Relaxed);
                        break;
                    }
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
        damaged.load(Ordering::Relaxed) == 0,
        "{} calls found their memory changed under them",
        damaged.load(Ordering::Relaxed)
    );
    check!(
        domain.fault_count() == 1 && !domain.is_alive(),
        "the domain counted {} faults",
        domain.fault_count()
    );
    check!(
        cpus == 1 || refused.load(Ordering::Relaxed) > 0,
        "no caller was turned away after the fault"
    );
    // Everybody has left: the heap is gone.
    let memory = domain.memory();
    check!(
        !memory.alive && memory.mapped_bytes == 0,
        "the heap of a faulted domain with no call inside holds {} bytes",
        memory.mapped_bytes
    );
    Ok(())
}
