// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for the per-CPU executors.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use core::task::{Context, Poll, Waker};
use core::time::Duration;

use kestrel_async::{block_on, sleep, spawn, yield_now};
use kestrel_core::sync::SpinLock;
use kestrel_core::{cpu, time};

use super::wait_until;

pub fn executors_start() -> Result<(), String> {
    check!(kestrel_async::init(), "the executors did not start");
    check!(!kestrel_async::init(), "the executors started twice");
    let value = block_on(async { 6 * 7 });
    check!(value == 42, "block_on returned {}", value);
    Ok(())
}

/// Drivers' interrupt handlers are futures: a program that is busy on every
/// CPU must not hold them up for its time slice (3 ms).
pub fn futures_run_ahead_of_busy_tasks() -> Result<(), String> {
    const SLEEPS: usize = 60;
    let stop = Arc::new(AtomicBool::new(false));
    let busy: Vec<_> = (0..cpu::online_count())
        .filter_map(|index| {
            let stop = stop.clone();
            kestrel_sched::spawn_on(index, "busy", move || {
                while !stop.load(Ordering::Relaxed) {
                    core::hint::spin_loop();
                }
            })
        })
        .collect();
    let mut late = block_on(spawn(async {
        let mut late = Vec::with_capacity(SLEEPS);
        for _ in 0..SLEEPS {
            let due = time::now() + Duration::from_micros(700);
            kestrel_async::sleep_until(due).await;
            late.push(time::now().saturating_sub(due));
        }
        late
    }));
    stop.store(true, Ordering::Relaxed);
    for task in busy {
        task.join();
    }
    late.sort_unstable();
    // Not the slowest ones: the computer under QEMU may be busy as well.
    let usual = late[SLEEPS / 2];
    kestrel_core::kprintln!(
        "        usually {} us late, at worst {} us",
        usual.as_micros(),
        late[SLEEPS - 1].as_micros()
    );
    check!(
        usual < Duration::from_millis(1),
        "a future ran {usual:?} late on busy CPUs"
    );
    Ok(())
}

pub fn many_futures() -> Result<(), String> {
    // All spawned from one CPU; the other executors have to come and take
    // their share.
    const FUTURES: usize = 2000;
    let polled_on = Arc::new(AtomicUsize::new(0));
    let handles: Vec<_> = (0..FUTURES)
        .map(|index| {
            let polled_on = polled_on.clone();
            spawn(async move {
                for _ in 0..5 {
                    polled_on.fetch_or(1 << cpu::current_id(), Ordering::Relaxed);
                    yield_now().await;
                }
                index
            })
        })
        .collect();
    let sum = block_on(async {
        let mut sum = 0;
        for handle in handles {
            sum += handle.await;
        }
        sum
    });
    check!(
        sum == FUTURES * (FUTURES - 1) / 2,
        "the outputs add up to {}",
        sum
    );
    let cpus = polled_on.load(Ordering::Relaxed).count_ones() as usize;
    check!(
        cpus >= cpu::online_count().min(2),
        "futures ran on {} CPU(s) only",
        cpus
    );
    Ok(())
}

pub fn async_sleep() -> Result<(), String> {
    let handles: Vec<_> = (0..60u64)
        .map(|index| {
            spawn(async move {
                let wanted = Duration::from_millis((index * 7) % 10 * 3 + 1);
                let start = time::now();
                sleep(wanted).await;
                (wanted, time::now() - start)
            })
        })
        .collect();
    let start = time::now();
    let results = block_on(async {
        let mut results = Vec::new();
        for handle in handles {
            results.push(handle.await);
        }
        results
    });
    let total = time::now() - start;
    for (wanted, slept) in results {
        check!(
            slept >= wanted,
            "an async sleep of {:?} ended after {:?}",
            wanted,
            slept
        );
    }
    // They slept side by side: the whole batch takes about as long as the
    // longest sleep, not the sum of all of them (about 0.9 s).
    check!(
        total < Duration::from_millis(600),
        "60 concurrent sleeps took {:?}",
        total
    );
    Ok(())
}

/// A future that reports being polled by two workers at once. It finishes
/// after `polls_left` polls and hands its waker to `waker` each time.
struct Probe {
    polling: Arc<AtomicBool>,
    overlaps: Arc<AtomicUsize>,
    waker: Arc<SpinLock<Option<Waker>>>,
    polls_left: usize,
}

impl Future for Probe {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        if self.polling.swap(true, Ordering::AcqRel) {
            self.overlaps.fetch_add(1, Ordering::Relaxed);
        }
        // Stay inside the poll long enough for a second poller to show up.
        for _ in 0..200 {
            core::hint::spin_loop();
        }
        *self.waker.lock() = Some(context.waker().clone());
        self.polls_left -= 1;
        let done = self.polls_left == 0;
        self.polling.store(false, Ordering::Release);
        if done { Poll::Ready(()) } else { Poll::Pending }
    }
}

pub fn never_polled_twice_at_once() -> Result<(), String> {
    // Tasks on every CPU wake the same future as fast as they can.
    let overlaps = Arc::new(AtomicUsize::new(0));
    let waker = Arc::new(SpinLock::new(None::<Waker>));
    let handle = spawn(Probe {
        polling: Arc::new(AtomicBool::new(false)),
        overlaps: overlaps.clone(),
        waker: waker.clone(),
        polls_left: 3000,
    });
    let stop = Arc::new(AtomicBool::new(false));
    let mut wakers = Vec::new();
    for index in 0..cpu::online_count() {
        let (waker, stop) = (waker.clone(), stop.clone());
        let task = kestrel_sched::spawn_on(index, "waker", move || {
            while !stop.load(Ordering::Relaxed) {
                let current = waker.lock().clone();
                if let Some(current) = current {
                    current.wake();
                }
                core::hint::spin_loop();
            }
        })
        .ok_or_else(|| String::from("out of memory"))?;
        wakers.push(task);
    }
    let finished = wait_until(Duration::from_secs(30), || handle.is_finished());
    stop.store(true, Ordering::Relaxed);
    for task in &wakers {
        task.join();
    }
    check!(finished, "the future did not get its polls");
    check!(
        overlaps.load(Ordering::Relaxed) == 0,
        "the future was polled concurrently {} times",
        overlaps.load(Ordering::Relaxed)
    );
    Ok(())
}
