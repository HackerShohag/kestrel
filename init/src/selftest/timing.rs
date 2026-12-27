// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for sleeping, timeouts and tickless operation.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;

use kestrel_core::task::Task;
use kestrel_core::{cpu, time};

/// Emulated time is loose; a wake-up this late still counts.
const SLACK: Duration = Duration::from_secs(2);

pub fn sleep_is_not_early() -> Result<(), String> {
    for millis in [1, 5, 20, 60] {
        let wanted = Duration::from_millis(millis);
        let start = time::now();
        kestrel_sched::sleep(wanted);
        let slept = time::now() - start;
        check!(
            slept >= wanted,
            "a {:?} sleep returned after {:?}",
            wanted,
            slept
        );
        check!(
            slept < wanted + SLACK,
            "a {:?} sleep took {:?}",
            wanted,
            slept
        );
    }
    // A deadline in the past does not block.
    let start = time::now();
    kestrel_sched::sleep_until(Duration::ZERO);
    check!(
        time::now() - start < Duration::from_millis(500),
        "sleeping until the past blocked"
    );
    Ok(())
}

pub fn many_sleepers() -> Result<(), String> {
    // Sleepers with different deadlines on every CPU, queued out of order.
    const SLEEPERS: usize = 40;
    let early = Arc::new(AtomicUsize::new(0));
    let late = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::new();
    for index in 0..SLEEPERS {
        let wanted = Duration::from_millis(((index * 7) % 10 + 1) as u64 * 4);
        let (early, late) = (early.clone(), late.clone());
        let task = kestrel_sched::spawn_on(index % cpu::online_count(), "sleeper", move || {
            for _ in 0..3 {
                let start = time::now();
                kestrel_sched::sleep(wanted);
                let slept = time::now() - start;
                if slept < wanted {
                    early.fetch_add(1, Ordering::Relaxed);
                }
                if slept > wanted + SLACK {
                    late.fetch_add(1, Ordering::Relaxed);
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
        early.load(Ordering::Relaxed) == 0,
        "{} sleeps ended early",
        early.load(Ordering::Relaxed)
    );
    check!(
        late.load(Ordering::Relaxed) == 0,
        "{} sleeps ended far too late",
        late.load(Ordering::Relaxed)
    );
    Ok(())
}

pub fn park_with_timeout() -> Result<(), String> {
    // Nobody wakes the task: the timeout does.
    let timeout = Duration::from_millis(15);
    let start = time::now();
    let mut woken = kestrel_sched::park_timeout(timeout);
    // A stale wake-up token is allowed to end one park early.
    if woken {
        woken = kestrel_sched::park_timeout(timeout);
    }
    let waited = time::now() - start;
    check!(!woken, "park_timeout reported a wake-up that nobody sent");
    check!(waited >= timeout, "the timeout came after {:?}", waited);

    // Somebody wakes the task long before the timeout.
    let main = Task::current();
    let waker = kestrel_sched::spawn("waker", move || {
        kestrel_sched::sleep(Duration::from_millis(5));
        main.unpark();
    })
    .ok_or_else(|| String::from("out of memory"))?;
    let start = time::now();
    let woken = kestrel_sched::park_timeout(Duration::from_secs(30));
    let waited = time::now() - start;
    waker.join();
    check!(woken, "the wake-up was reported as a timeout");
    check!(waited < SLACK, "the wake-up took {:?}", waited);
    Ok(())
}

pub fn early_wakes_leave_no_timers() -> Result<(), String> {
    // Other tasks have timers too, some more or fewer after a while.
    const ROUNDS: usize = 2000;
    const OTHERS: usize = 200;
    let far = Duration::from_secs(3600);
    let before = kestrel_sched::timers();
    for _ in 0..ROUNDS {
        Task::current().unpark();
        kestrel_sched::park_timeout(far);
    }
    let left = kestrel_sched::timers().saturating_sub(before);
    check!(left < OTHERS, "{left} timers left by tasks woken early");

    // A sleep that something else is chosen over.
    for _ in 0..ROUNDS {
        let mut sleep = core::pin::pin!(kestrel_async::sleep(far));
        kestrel_async::block_on(core::future::poll_fn(|context| {
            let pending = sleep.as_mut().poll(context).is_pending();
            core::task::Poll::Ready(pending)
        }));
    }
    let left = kestrel_sched::timers().saturating_sub(before);
    check!(left < OTHERS, "{left} timers left by futures dropped early");
    Ok(())
}

pub fn idle_cpus_take_no_timer_interrupts() -> Result<(), String> {
    // Let every CPU settle into its idle task, then sleep. With a periodic
    // tick this would be 75 interrupts per CPU; tickless, it is the one
    // that ends the sleep plus the odd leftover timer.
    kestrel_sched::sleep(Duration::from_millis(50));
    let before = time::ticks();
    kestrel_sched::sleep(Duration::from_millis(300));
    let interrupts = time::ticks() - before;
    check!(
        interrupts <= 12,
        "{} timer interrupts while idle for 300 ms",
        interrupts
    );
    Ok(())
}
