// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Fault injection: the ways a domain can fail, made to happen on demand,
//! so that recovery can be tested against all of them.
//!
//! Code inside a domain calls [`fire`] where a fault should happen. Each
//! kind fails the way a real bug would:
//!
//! | Kind | What happens | What ends it |
//! | --- | --- | --- |
//! | `Panic` | a panic | the domain's recovery gate |
//! | `Hang` | a loop that never ends | a supervisor's deadline |
//! | `Block` | a wait for a wake-up that never comes | a supervisor's deadline |
//! | `WildPointer` | a read through a pointer into a dead domain's heap | the page fault, caught by the gate |
//! | `OutOfMemory` | allocating until the domain's heap is full | the failed allocation |
//!
//! Drivers contain no such calls. For them there are *points*: whenever a
//! driver asks the kernel or its device for something, the crate it does it
//! through says so ([`point`]), and a test that has [armed](arm) one makes
//! the driver fail there. As the points are numbered, all of them can be
//! tried one after the other. [`slip`] is the same for mistakes that only
//! the device notices. Both exist with the feature `fault-injection` only
//! (`CONFIG_FAULT_INJECTION`), and do nothing without.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::{Domain, in_kernel_heap};

#[cfg(feature = "fault-injection")]
pub use points::{arm, arm_slip, count, disarm, every, fired, point, seen, slip};

/// See the [module](self); nothing in this build.
#[cfg(not(feature = "fault-injection"))]
#[inline(always)]
pub fn point() {}

/// See the [module](self); nothing in this build.
#[cfg(not(feature = "fault-injection"))]
#[inline(always)]
pub fn slip() -> Option<Slip> {
    None
}

/// A mistake of a driver in what it tells its device.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Slip {
    /// It names memory that is not its own.
    WildAddress,
    /// It forgets to pass a request on, and waits for the answer.
    Forget,
}

/// A way for a domain to fail.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Injected {
    Panic,
    Hang,
    Block,
    WildPointer,
    OutOfMemory,
}

impl Injected {
    /// Every kind, for harnesses that pick at random.
    pub const ALL: [Injected; 5] = [
        Injected::Panic,
        Injected::Hang,
        Injected::Block,
        Injected::WildPointer,
        Injected::OutOfMemory,
    ];
}

/// A pointer into the heap of a domain that no longer exists: what a
/// [`Injected::WildPointer`] fault reads through.
#[derive(Clone)]
// The `Box` is the point: its memory is in the dead domain's heap, while
// the `Arc` that holds it is the kernel's.
#[allow(clippy::redundant_allocation)]
pub struct Stale(Arc<Box<[u64; 64]>>);

impl Default for Stale {
    fn default() -> Stale {
        Stale::new()
    }
}

impl Stale {
    /// Make one: a short-lived domain allocates a block and hands it out,
    /// then fails, which takes its heap and the block's memory away.
    pub fn new() -> Stale {
        let scratch = Domain::new("stale-pointer source");
        let block = scratch
            .call(|| Box::new([0x5157_A1E5_u64; 64]))
            .expect("a domain that only allocates does not fault");
        let _ = scratch.call(|| panic!("ending the stale-pointer source"));
        Stale(in_kernel_heap(|| Arc::new(block)))
    }
}

/// Make the fault `kind` happen here, inside the calling domain.
pub fn fire(kind: Injected, stale: &Stale) -> ! {
    match kind {
        Injected::Panic => panic!("injected fault: panic"),
        Injected::Hang => loop {
            core::hint::spin_loop();
        },
        Injected::Block => loop {
            kestrel_core::task::park();
        },
        Injected::WildPointer => {
            let value = stale.0[17];
            panic!("injected fault: a stale pointer was readable ({value:#x})")
        }
        Injected::OutOfMemory => {
            let mut hoard: Vec<Box<[u8; 4096]>> = Vec::new();
            loop {
                hoard.push(Box::new([1; 4096]));
            }
        }
    }
}

/// The numbered points.
#[cfg(feature = "fault-injection")]
mod points {
    use core::sync::atomic::{AtomicBool, Ordering};

    use alloc::boxed::Box;
    use kestrel_core::sync::SpinLock;

    use super::{Injected, Slip, Stale, fire};
    use crate::{Life, in_kernel_heap};

    /// What is to happen, and what has.
    struct Plan {
        /// The domain it is about ([`Domain::id`](crate::Domain::id)), or
        /// all.
        home: Option<u64>,
        what: What,
        /// How many points were passed.
        seen: u64,
        fired: u64,
    }

    enum What {
        Count,
        Fault { at: u64, kind: Injected },
        Slip { at: u64, slip: Slip },
        Every { period: u64, next: u64, random: u64 },
    }

    /// Whether there is a plan, for the many calls when there is none.
    static ARMED: AtomicBool = AtomicBool::new(false);
    static PLAN: SpinLock<Option<Plan>> = SpinLock::new(None);
    /// Made once and kept: a fault would lose any handle to it.
    static STALE: SpinLock<Option<&'static Stale>> = SpinLock::new(None);

    fn plan(home: Option<u64>, what: What) {
        if STALE.lock().is_none() {
            let stale: &'static Stale = in_kernel_heap(|| Box::leak(Box::new(Stale::new())));
            *STALE.lock() = Some(stale);
        }
        *PLAN.lock() = Some(Plan {
            home,
            what,
            seen: 0,
            fired: 0,
        });
        ARMED.store(true, Ordering::SeqCst);
    }

    /// Only count the points that the domain `home` passes from now on.
    pub fn count(home: u64) {
        plan(Some(home), What::Count);
    }

    /// Make the domain `home` fail by `kind` at point number `at` from now
    /// on, counted from 0; once.
    pub fn arm(home: u64, at: u64, kind: Injected) {
        plan(Some(home), What::Fault { at, kind });
    }

    /// Have the domain `home` make the mistake `slip` with request number
    /// `at` to its device from now on, counted from 0; once.
    pub fn arm_slip(home: u64, at: u64, slip: Slip) {
        plan(Some(home), What::Slip { at, slip });
    }

    /// Make whichever domain passes it fail at about every `period`th
    /// point, until [`disarm`], by all kinds in turn.
    pub fn every(period: u64) {
        let period = period.max(1);
        plan(
            None,
            What::Every {
                period,
                next: period,
                random: 0x9E37_79B9_7F4A_7C15,
            },
        );
    }

    /// No more faults.
    pub fn disarm() {
        ARMED.store(false, Ordering::SeqCst);
    }

    /// How many points were passed since the last plan was made.
    pub fn seen() -> u64 {
        PLAN.lock().as_ref().map_or(0, |plan| plan.seen)
    }

    /// How many faults or mistakes the last plan has caused.
    pub fn fired() -> u64 {
        PLAN.lock().as_ref().map_or(0, |plan| plan.fired)
    }

    /// Whether the plan, if there is one, is about the calling code. The
    /// kernel's own is never meant.
    fn is_meant() -> bool {
        if !ARMED.load(Ordering::Relaxed) {
            return false;
        }
        let Some(home) = Life::current().map(|life| life.home()) else {
            return false;
        };
        PLAN.lock()
            .as_ref()
            .is_some_and(|plan| plan.home.is_none_or(|meant| meant == home))
    }

    /// A driver is about to ask for something, or was just given it: a
    /// place for it to fail.
    pub fn point() {
        if !is_meant() {
            return;
        }
        let kind = PLAN.lock().as_mut().and_then(Plan::next_fault);
        let stale = *STALE.lock();
        // Nothing is held here that the fault could lose.
        if let (Some(kind), Some(stale)) = (kind, stale) {
            fire(kind, stale);
        }
    }

    /// A driver passes a request to its device: the mistake to make with
    /// it.
    pub fn slip() -> Option<Slip> {
        if !is_meant() {
            return None;
        }
        PLAN.lock().as_mut().and_then(Plan::next_slip)
    }

    impl Plan {
        fn next_fault(&mut self) -> Option<Injected> {
            let number = self.seen;
            let kind = match &mut self.what {
                What::Slip { .. } => return None,
                What::Count => None,
                What::Fault { at, kind } => (*at == number).then_some(*kind),
                What::Every {
                    period,
                    next,
                    random,
                } => (*next == number).then(|| {
                    // Xorshift: at another place each time.
                    *random ^= *random << 13;
                    *random ^= *random >> 7;
                    *random ^= *random << 17;
                    *next = number + 1 + *period / 2 + *random % *period;
                    Injected::ALL[self.fired as usize % Injected::ALL.len()]
                }),
            };
            self.seen += 1;
            self.fired += u64::from(kind.is_some());
            kind
        }

        fn next_slip(&mut self) -> Option<Slip> {
            let What::Slip { at, slip } = self.what else {
                return None;
            };
            let number = self.seen;
            self.seen += 1;
            let meant = at == number;
            self.fired += u64::from(meant);
            meant.then_some(slip)
        }
    }
}
