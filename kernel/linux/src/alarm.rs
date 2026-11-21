// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `alarm` and `setitimer(ITIMER_REAL)`: `SIGALRM` after a while, once or
//! at an interval.
//!
//! Each process has at most one such timer. One kernel task keeps them
//! all, sleeps until the earliest, sends the signal and sets the next one.
//! Without a timer set it sleeps for good, so an idle machine stays idle.

use alloc::collections::{BTreeMap, BTreeSet};
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;

use kestrel_core::sync::{Once, SpinLock};
use kestrel_core::time;
use kestrel_sync::WaitQueue;

use crate::family;
use crate::signal::SIGALRM;

/// A process's timer: when it fires, and then how often.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Timer {
    pub deadline: Duration,
    pub interval: Duration,
}

struct Alarms {
    /// By process.
    timers: BTreeMap<u32, Timer>,
    /// The same, by deadline.
    queue: BTreeSet<(Duration, u32)>,
}

static ALARMS: SpinLock<Alarms> = SpinLock::new(Alarms {
    timers: BTreeMap::new(),
    queue: BTreeSet::new(),
});
static CHANGED: WaitQueue = WaitQueue::new();
static NEWS: AtomicBool = AtomicBool::new(false);
static TASK: Once<bool> = Once::new();

/// Set process `pid`'s timer (none for `None`), returning the one before:
/// how long it had left, and its interval.
pub fn set(pid: u32, timer: Option<(Duration, Duration)>) -> Option<(Duration, Duration)> {
    TASK.call_once(|| kestrel_sched::spawn("alarms", run).is_some());
    let now = time::now();
    let old = {
        let mut alarms = ALARMS.lock();
        let old = alarms.timers.remove(&pid);
        if let Some(old) = old {
            alarms.queue.remove(&(old.deadline, pid));
        }
        if let Some((after, interval)) = timer {
            let timer = Timer {
                deadline: now.saturating_add(after),
                interval,
            };
            alarms.timers.insert(pid, timer);
            alarms.queue.insert((timer.deadline, pid));
        }
        old
    };
    NEWS.store(true, Ordering::Release);
    CHANGED.wake_all();
    old.map(|old| (old.deadline.saturating_sub(now), old.interval))
}

/// What is left of process `pid`'s timer, and its interval.
pub fn get(pid: u32) -> Option<(Duration, Duration)> {
    let now = time::now();
    ALARMS
        .lock()
        .timers
        .get(&pid)
        .map(|timer| (timer.deadline.saturating_sub(now), timer.interval))
}

fn run() {
    loop {
        NEWS.store(false, Ordering::Release);
        let now = time::now();
        let mut due = alloc::vec::Vec::new();
        let next = {
            let mut alarms = ALARMS.lock();
            while let Some(&(deadline, pid)) = alarms.queue.first() {
                if deadline > now {
                    break;
                }
                alarms.queue.pop_first();
                let timer = alarms.timers.remove(&pid).expect("queued timers are kept");
                if !timer.interval.is_zero() {
                    // At the interval from when it was due, not from now.
                    let mut next = timer.deadline.saturating_add(timer.interval);
                    if next <= now {
                        next = now.saturating_add(timer.interval);
                    }
                    alarms.timers.insert(
                        pid,
                        Timer {
                            deadline: next,
                            ..timer
                        },
                    );
                    alarms.queue.insert((next, pid));
                }
                due.push(pid);
            }
            alarms.queue.first().map(|&(deadline, _)| deadline)
        };
        for pid in due {
            match family::find(pid) {
                Some(process) => process.send(SIGALRM),
                // The process is gone; so is its timer.
                None => {
                    set(pid, None);
                }
            }
        }
        let news = || NEWS.load(Ordering::Acquire).then_some(());
        match next {
            Some(deadline) => {
                let wait = deadline.saturating_sub(time::now());
                if !wait.is_zero() {
                    let _ = CHANGED.wait_until_timeout(wait, news);
                }
            }
            None => CHANGED.wait_until(news),
        }
    }
}
