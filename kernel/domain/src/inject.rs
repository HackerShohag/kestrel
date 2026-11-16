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

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;

use crate::{Domain, in_kernel_heap};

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
