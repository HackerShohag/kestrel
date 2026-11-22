// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Keeping CPU-time limits on time: `ITIMER_VIRTUAL`, `ITIMER_PROF` and
//! `RLIMIT_CPU` are checked whenever a thread comes back into the kernel
//! from its program, but a program that only computes may never come back
//! by itself: the CPU's timer fires only when the scheduler has something
//! to do. So one kernel task brings the threads of the processes that
//! have such limits back every few milliseconds. With none, it waits and
//! the machine stays idle.

use core::time::Duration;

use kestrel_core::sync::Once;
use kestrel_sync::WaitQueue;

use crate::family::{self, Shared};
use crate::limits::{self, RLIMIT_CPU};

/// How often a computing thread is brought back.
const PERIOD: Duration = Duration::from_millis(10);

static TASK: Once<bool> = Once::new();
static NEWS: WaitQueue = WaitQueue::new();

/// A process may now have a CPU-time limit: start watching if not yet.
pub fn watch() {
    TASK.call_once(|| kestrel_sched::spawn("cpu limits", run).is_some());
    NEWS.wake_all();
}

fn watched(process: &Shared) -> bool {
    process
        .cpu_timers_armed
        .load(core::sync::atomic::Ordering::Relaxed)
        || process
            .inspect()
            .and_then(|inspect| inspect.limit(RLIMIT_CPU).ok())
            .is_some_and(|limit| limit.soft != limits::INFINITY || limit.hard != limits::INFINITY)
}

fn run() {
    loop {
        let processes: alloc::vec::Vec<_> = family::all()
            .into_iter()
            .filter(|process| watched(process))
            .collect();
        if processes.is_empty() {
            NEWS.wait_until(|| {
                family::all()
                    .iter()
                    .any(|process| watched(process))
                    .then_some(())
            });
            continue;
        }
        for process in processes {
            process.kick_threads();
        }
        kestrel_sched::sleep(PERIOD);
    }
}
