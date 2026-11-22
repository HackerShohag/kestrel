// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! A lockup detector: a task that sees whether every CPU still takes
//! interrupts.
//!
//! Every round it interrupts every other online CPU ([`cpu::kick`]), so
//! that even a halted CPU or one running a single task without a timer
//! takes one, and compares the CPUs' interrupt counts with the last
//! round's. A CPU whose count has not moved for `rounds` rounds has
//! interrupts masked all that time: it spins with a spin lock held, or
//! loops with interrupts off (a hard lockup). It is reported once per
//! lockup, and asked to print where it is ([`cpu::request_report`], a
//! non-maskable interrupt, on x86-64 only). The policy (how often, how
//! long is too long) is here; what it needs from the core is the
//! interrupt counts and the report.
//!
//! The task stays on CPU 0 and watches the others, not CPU 0 itself: a
//! task free to move could be on the CPU that hangs, and then nobody
//! would watch.

use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use core::time::Duration;

use kestrel_core::cpu::{self, MAX_CPUS};

static STARTED: AtomicBool = AtomicBool::new(false);

/// Lockups reported since boot.
static FOUND: AtomicU64 = AtomicU64::new(0);

/// How many lockups the detector has reported.
pub fn lockups_found() -> u64 {
    FOUND.load(Ordering::Acquire)
}

/// Start the detector: a round every `interval`, a CPU reported when it
/// has taken no interrupt for `rounds` rounds. False if it runs already
/// or its task cannot be started.
pub fn start(interval: Duration, rounds: u32) -> bool {
    if STARTED.swap(true, Ordering::AcqRel) {
        return false;
    }
    let rounds = rounds.max(2);
    let started = crate::spawn_on(0, "lockup detector", move || watch(interval, rounds)).is_some();
    if !started {
        STARTED.store(false, Ordering::Release);
    }
    started
}

fn watch(interval: Duration, rounds: u32) {
    // Per CPU: the count last seen, rounds it has not moved, and whether
    // this lockup was reported.
    let mut seen: Vec<(Option<u64>, u32, bool)> = alloc::vec![(None, 0, false); MAX_CPUS];
    loop {
        let me = cpu::current_id();
        for (index, (last, still, reported)) in seen.iter_mut().enumerate().take(cpu::count()) {
            let now = cpu::interrupts_taken(index);
            if index == me || now.is_none() {
                *last = now;
                *still = 0;
                *reported = false;
                continue;
            }
            if now == *last {
                *still += 1;
            } else {
                *still = 0;
                *reported = false;
            }
            *last = now;
            if *still >= rounds && !*reported {
                *reported = true;
                FOUND.fetch_add(1, Ordering::AcqRel);
                kestrel_core::warn!(
                    "lockup detector: CPU {index} has taken no interrupt for {:?}: it runs with interrupts masked",
                    interval * rounds
                );
                if !cpu::request_report(index) {
                    kestrel_core::warn!(
                        "lockup detector: this machine cannot interrupt CPU {index} to ask where it is"
                    );
                }
            }
        }
        // Everyone takes an interrupt before the next round.
        for index in 0..cpu::count() {
            cpu::kick(index);
        }
        crate::sleep(interval);
    }
}
