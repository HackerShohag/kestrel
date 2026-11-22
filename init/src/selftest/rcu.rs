// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for read-copy-update and preemption guards.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;

use kestrel_core::sync::rcu::{Rcu, RcuGuard, call_rcu, synchronize};
use kestrel_core::task::{self, PreemptGuard};
use kestrel_core::{cpu, time};

fn oom() -> String {
    String::from("out of memory")
}

/// A value whose two halves must always match. Freed memory is reused by
/// the heap for its own bookkeeping, which breaks the match, so a reader
/// that is handed a freed value notices.
struct Version {
    generation: u64,
    check: u64,
    drops: Arc<AtomicUsize>,
}

impl Version {
    fn new(generation: u64, drops: &Arc<AtomicUsize>) -> Self {
        Self {
            generation,
            check: !generation,
            drops: drops.clone(),
        }
    }
}

impl Drop for Version {
    fn drop(&mut self) {
        // Make a use after free visible even before the memory is reused.
        self.check = 0;
        self.drops.fetch_add(1, Ordering::Relaxed);
    }
}

pub fn readers_never_see_freed_values() -> Result<(), String> {
    const UPDATES: u64 = 300;
    let drops = Arc::new(AtomicUsize::new(0));
    let cell = Arc::new(Rcu::new(Version::new(0, &drops)));
    let stop = Arc::new(AtomicBool::new(false));
    let broken = Arc::new(AtomicUsize::new(0));
    let backwards = Arc::new(AtomicUsize::new(0));
    let reads = Arc::new(AtomicU64::new(0));
    let mut readers = Vec::new();
    for index in 0..2 * cpu::online_count() {
        let (cell, stop, broken, backwards, reads) = (
            cell.clone(),
            stop.clone(),
            broken.clone(),
            backwards.clone(),
            reads.clone(),
        );
        let task = kestrel_sched::spawn_on(index % cpu::online_count(), "reader", move || {
            let mut last = 0;
            while !stop.load(Ordering::Relaxed) {
                {
                    let guard = RcuGuard::new();
                    let version = cell.read(&guard);
                    // Look twice, with a pause, at the same reference.
                    let first = (version.generation, version.check);
                    for _ in 0..50 {
                        core::hint::spin_loop();
                    }
                    let second = (version.generation, version.check);
                    if first != second || first.1 != !first.0 {
                        broken.fetch_add(1, Ordering::Relaxed);
                    }
                    if first.0 < last {
                        backwards.fetch_add(1, Ordering::Relaxed);
                    }
                    last = first.0;
                }
                reads.fetch_add(1, Ordering::Relaxed);
                // Outside the critical section: let others have the CPU.
                task::yield_now();
            }
        })
        .ok_or_else(oom)?;
        readers.push(task);
    }

    for generation in 1..=UPDATES {
        cell.replace(Version::new(generation, &drops));
        // On a single CPU a grace period ends at once (the CPU is running
        // the writer, so no reader is in mid-section). Make room for the
        // readers explicitly.
        task::yield_now();
    }
    stop.store(true, Ordering::Relaxed);
    for reader in &readers {
        reader.join();
    }
    check!(reads.load(Ordering::Relaxed) > 0, "the readers never ran");
    check!(
        broken.load(Ordering::Relaxed) == 0,
        "{} reads saw a freed or changing value",
        broken.load(Ordering::Relaxed)
    );
    check!(
        backwards.load(Ordering::Relaxed) == 0,
        "a reader saw an older value after a newer one"
    );
    // Every replaced value was freed, exactly once, and the last is alive.
    check!(
        drops.load(Ordering::Relaxed) == UPDATES as usize,
        "{} of {} old values were freed",
        drops.load(Ordering::Relaxed),
        UPDATES
    );
    let last = {
        let guard = RcuGuard::new();
        cell.read(&guard).generation
    };
    check!(last == UPDATES, "the final value is generation {}", last);
    drop(cell);
    check!(
        drops.load(Ordering::Relaxed) == UPDATES as usize + 1,
        "the last value was not freed with the cell"
    );
    Ok(())
}

pub fn grace_period_with_idle_and_busy_cpus() -> Result<(), String> {
    // Some CPUs are halted, one runs a task that never gives up the CPU and
    // takes no timer interrupts. A grace period must still end: the waiting
    // CPU interrupts the others to see where they are.
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let spinner = kestrel_sched::spawn_on(cpu::online_count() - 1, "spinner", move || {
        while !flag.load(Ordering::Relaxed) {
            core::hint::spin_loop();
        }
    })
    .ok_or_else(oom)?;
    kestrel_sched::sleep(Duration::from_millis(10));
    let start = time::now();
    for _ in 0..20 {
        synchronize();
    }
    let took = time::now() - start;
    stop.store(true, Ordering::Relaxed);
    spinner.join();
    check!(
        took < Duration::from_secs(5),
        "20 grace periods took {:?}",
        took
    );
    Ok(())
}

pub fn preemption_guard_holds_the_cpu() -> Result<(), String> {
    // Two tasks on one CPU. The first holds a guard for several time
    // slices; the second must not get the CPU during that time, and must
    // get it right after.
    let target = cpu::online_count() - 1;
    let other_ran = Arc::new(AtomicBool::new(false));
    let intruded = Arc::new(AtomicBool::new(false));
    let waited = Arc::new(AtomicBool::new(false));
    let holder = {
        let (other_ran, intruded, waited) = (other_ran.clone(), intruded.clone(), waited.clone());
        kestrel_sched::spawn_on(target, "holder", move || {
            let other = {
                let other_ran = other_ran.clone();
                kestrel_sched::spawn_on(target, "other", move || {
                    other_ran.store(true, Ordering::Release)
                })
            };
            {
                let _guard = PreemptGuard::new();
                // Asking to give up the CPU does nothing inside a guard.
                task::yield_now();
                let start = time::now();
                while time::now() - start < Duration::from_millis(20) {
                    core::hint::spin_loop();
                }
                intruded.store(other_ran.load(Ordering::Acquire), Ordering::Release);
            }
            // The postponed preemption happens when the guard is dropped.
            if let Some(other) = other {
                other.join();
                waited.store(true, Ordering::Release);
            }
        })
        .ok_or_else(oom)?
    };
    holder.join();
    check!(
        waited.load(Ordering::Acquire),
        "the second task could not be started"
    );
    check!(
        !intruded.load(Ordering::Acquire),
        "a task holding a preemption guard was preempted"
    );
    check!(
        other_ran.load(Ordering::Acquire),
        "the waiting task never ran"
    );
    check!(
        !PreemptGuard::held(),
        "a guard is still counted after it was dropped"
    );
    Ok(())
}

pub fn callbacks_wait_for_readers() -> Result<(), String> {
    // A reader on another CPU is inside a critical section. A callback
    // queued now must not run until it has left; a value replaced without
    // waiting is not freed before then either.
    // The reader spins on a CPU of its own.
    if cpu::online_count() < 2 {
        return Ok(());
    }
    let target = cpu::online_count() - 1;
    let inside = Arc::new(AtomicBool::new(false));
    let leave = Arc::new(AtomicBool::new(false));
    let drops = Arc::new(AtomicUsize::new(0));
    let cell = Arc::new(Rcu::new(Version::new(0, &drops)));
    let reader = {
        let (inside, leave, cell) = (inside.clone(), leave.clone(), cell.clone());
        kestrel_sched::spawn_on(target, "reader", move || {
            let guard = RcuGuard::new();
            let value = cell.read(&guard);
            inside.store(true, Ordering::Release);
            while !leave.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
            // Still the value it read, intact.
            assert_eq!(value.check, !value.generation);
        })
        .ok_or_else(oom)?
    };
    while !inside.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
    let ran = Arc::new(AtomicU64::new(0));
    let counter = ran.clone();
    check!(
        call_rcu(move || {
            counter.fetch_add(1, Ordering::Release);
        }),
        "call_rcu could not queue"
    );
    cell.replace_deferred(Version::new(1, &drops));
    kestrel_sched::sleep(Duration::from_millis(30));
    let early = ran.load(Ordering::Acquire) != 0 || drops.load(Ordering::Acquire) != 0;
    leave.store(true, Ordering::Release);
    reader.join();
    let end = time::now() + Duration::from_secs(5);
    while (ran.load(Ordering::Acquire) == 0 || drops.load(Ordering::Acquire) == 0)
        && time::now() < end
    {
        kestrel_sched::sleep(Duration::from_millis(1));
    }
    check!(
        !early,
        "a callback ran, or a value was freed, while a reader could see it"
    );
    check!(
        ran.load(Ordering::Acquire) == 1 && drops.load(Ordering::Acquire) == 1,
        "the callback did not run, or the old value was not freed, after the reader left"
    );
    Ok(())
}

pub fn lockup_detector_finds_a_masked_cpu() -> Result<(), String> {
    // One CPU spins with interrupts masked for longer than the detector
    // waits. The detector reports it, and on x86-64 the CPU answers the
    // non-maskable interrupt it is sent with where it is.
    if cpu::online_count() < 2 {
        return Ok(());
    }
    kestrel_sched::watchdog::start(Duration::from_millis(250), 4);
    let (found, reports) = (
        kestrel_sched::watchdog::lockups_found(),
        cpu::reports_made(),
    );
    let target = cpu::online_count() - 1;
    let stuck = kestrel_sched::spawn_on(target, "masked", move || {
        let _masked = kestrel_core::sync::IrqGuard::new();
        let end = time::now() + Duration::from_secs(2);
        while time::now() < end {
            core::hint::spin_loop();
        }
    })
    .ok_or_else(oom)?;
    stuck.join();
    check!(
        kestrel_sched::watchdog::lockups_found() > found,
        "a CPU with interrupts masked for 2 s was not reported"
    );
    if cfg!(target_arch = "x86_64") {
        check!(
            cpu::reports_made() > reports,
            "the stuck CPU did not answer the non-maskable interrupt"
        );
    }
    Ok(())
}
