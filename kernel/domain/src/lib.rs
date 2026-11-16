// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Isolation domains.
//!
//! A domain is a part of the kernel (a driver, a file system, a protocol
//! stack) whose failure must not take the rest down. Code enters a domain
//! through [`Domain::call`]. If the code panics, the call returns
//! `Err(DomainError::Fault)` instead of stopping the kernel, the domain is
//! marked as faulted, and further calls are refused until it is restarted.
//!
//! This is the first of the isolation tiers: the boundary is the Rust type
//! system plus the core's ability to abandon a panicking call. It costs a
//! stack switch per call and no change of address space or privilege.
//!
//! Each incarnation of a domain has a heap of its own
//! (`kestrel_core::mm::DomainHeap`): what code allocates while it is inside
//! the domain comes from there. When the domain faults, the whole heap is
//! thrown away, without running a destructor, and its memory is back in
//! the system at once. A restart begins with an empty heap.
//!
//! That has a consequence for what a domain gives out. A value that points
//! into the domain's heap (a `Box`, a `Vec`, a `String` made inside) is
//! good for as long as that incarnation lives and not a moment longer.
//! Using it afterwards is not memory corruption: the address leads
//! nowhere, so the access is a kernel fault, which ends the caller's
//! domain call if it is in one and the kernel otherwise.
//!
//! Data that is to cross the boundary and stay usable goes on the exchange
//! heap (`kestrel_core::exchange::RRef`) and through
//! [`Domain::call_with`], which accepts only what may cross. An `RRef`
//! belongs to the domain that holds it: it is freed if that domain faults,
//! and it survives the domain it came from.
//!
//! What a fault still leaves behind (see `kestrel_core::recover`): locks
//! the abandoned call held stay locked. Domains should therefore keep
//! their state to themselves and exchange owned values with the outside,
//! not share locked state with it.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use kestrel_core::exchange::Exchangeable;
use kestrel_core::mm::{DomainHeap, in_kernel_heap};
use kestrel_core::recover::{self, Fault};
use kestrel_core::sync::SpinLock;

pub use kestrel_core::mm::DomainHeapStats as DomainMemory;

/// How much memory a domain may hold unless it is created with a limit of
/// its own.
pub const DEFAULT_MEMORY_LIMIT: usize = 64 << 20;

/// Why a call into a domain did not produce a result.
#[derive(Debug)]
pub enum DomainError {
    /// The domain faulted earlier and has not been restarted. The call was
    /// not made.
    Dead,
    /// The call panicked. The domain is now faulted.
    Fault(Fault),
}

/// One life of a domain, from its creation or a restart to its fault or
/// the next restart.
struct Incarnation {
    heap: DomainHeap,
    /// Calls that are inside.
    calls: AtomicUsize,
    /// Set when the incarnation is over. Its heap is destroyed as soon as
    /// no call is inside any more.
    over: AtomicBool,
}

impl Incarnation {
    fn new(limit: usize) -> Arc<Incarnation> {
        // The record outlives the heap it describes: it is the kernel's.
        in_kernel_heap(|| {
            Arc::new(Incarnation {
                heap: DomainHeap::new(limit),
                calls: AtomicUsize::new(0),
                over: AtomicBool::new(false),
            })
        })
    }

    /// Count a call in. Refused once the incarnation is over.
    fn enter(&self) -> bool {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.over.load(Ordering::SeqCst) {
            self.leave();
            return false;
        }
        true
    }

    /// Count a call out, and take the heap down if that was the last call
    /// of an incarnation that is over.
    fn leave(&self) {
        if self.calls.fetch_sub(1, Ordering::SeqCst) == 1 && self.over.load(Ordering::SeqCst) {
            self.heap.destroy();
        }
    }

    /// End the incarnation. Its heap goes now if nobody is inside, and
    /// with the last call to leave otherwise.
    fn end(&self) {
        self.over.store(true, Ordering::SeqCst);
        if self.calls.load(Ordering::SeqCst) == 0 {
            self.heap.destroy();
        }
    }
}

/// A unit of fault containment.
pub struct Domain {
    name: String,
    alive: AtomicBool,
    /// Counts restarts. Callers can use it to tell that state they cached
    /// about the domain belongs to an earlier incarnation.
    generation: AtomicU64,
    faults: AtomicU64,
    last_fault: SpinLock<Option<String>>,
    memory_limit: usize,
    current: SpinLock<Arc<Incarnation>>,
}

impl Domain {
    /// Create a domain. It starts alive, with an empty heap that may grow
    /// to [`DEFAULT_MEMORY_LIMIT`].
    pub fn new(name: &str) -> Arc<Domain> {
        Self::with_memory_limit(name, DEFAULT_MEMORY_LIMIT)
    }

    /// Create a domain whose heap may hold at most `limit` bytes. A call
    /// that needs more than that faults.
    pub fn with_memory_limit(name: &str, limit: usize) -> Arc<Domain> {
        // A domain is the kernel's object, whoever creates it.
        in_kernel_heap(|| {
            Arc::new(Domain {
                name: String::from(name),
                alive: AtomicBool::new(true),
                generation: AtomicU64::new(0),
                faults: AtomicU64::new(0),
                last_fault: SpinLock::new(None),
                memory_limit: limit,
                current: SpinLock::new(Incarnation::new(limit)),
            })
        })
    }

    /// The name given at creation.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether calls are accepted.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    /// How many times the domain has been restarted.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// How many calls have faulted.
    pub fn fault_count(&self) -> u64 {
        self.faults.load(Ordering::Acquire)
    }

    /// The message of the most recent fault.
    pub fn last_fault(&self) -> Option<String> {
        self.last_fault.lock().clone()
    }

    /// Memory use of the current incarnation's heap.
    pub fn memory(&self) -> DomainMemory {
        let incarnation = self.current.lock().clone();
        incarnation.heap.stats()
    }

    /// Run `action` inside the domain: on a stack of its own, allocating
    /// from the domain's heap.
    ///
    /// `action` must own what it uses (`'static`): a call that is abandoned
    /// halfway must not leave borrowed data of the caller half-updated.
    /// What it returns must not point into the domain's heap if it is to
    /// be used after the domain's next fault or restart.
    pub fn call<R>(&self, action: impl FnOnce() -> R + 'static) -> Result<R, DomainError> {
        if !self.is_alive() {
            return Err(DomainError::Dead);
        }
        let incarnation = self.current.lock().clone();
        if !incarnation.enter() {
            return Err(DomainError::Dead);
        }
        let inside = incarnation.clone();
        let outcome = recover::catch(move || inside.heap.run(action));
        if let Err(fault) = &outcome {
            // Calls already running elsewhere carry on, in a heap that
            // lasts until the last of them leaves; new ones are refused
            // from here until a restart.
            self.alive.store(false, Ordering::Release);
            incarnation.over.store(true, Ordering::SeqCst);
            self.faults.fetch_add(1, Ordering::AcqRel);
            let message = in_kernel_heap(|| String::from(fault.message()));
            *self.last_fault.lock() = Some(message);
        }
        incarnation.leave();
        outcome.map_err(DomainError::Fault)
    }

    /// Call `action` inside the domain with `argument`, and get its
    /// result back, where both are values that may cross a domain
    /// boundary ([`Exchangeable`]).
    ///
    /// This is the way to hand data to a domain and take data from it.
    /// `action` is a plain function, so nothing gets in except the
    /// argument; the bound keeps out what points into a heap that could
    /// die. Exchange values (`RRef`) in the argument become the domain's
    /// on the way in, so that they are freed if the domain faults while
    /// it has them, and those in the result become the caller's on the
    /// way out, so that they survive the domain.
    pub fn call_with<A, R>(&self, argument: A, action: fn(A) -> R) -> Result<R, DomainError>
    where
        A: Exchangeable,
        R: Exchangeable,
    {
        let mut result = self.call(move || {
            let mut argument = argument;
            argument.adopt();
            action(argument)
        })?;
        result.adopt();
        Ok(result)
    }

    /// Accept calls again, as a new incarnation of the domain with an
    /// empty heap. Whoever calls this is responsible for having rebuilt
    /// the domain's state. Everything the previous incarnation allocated
    /// is gone, or goes when the last call still inside it leaves.
    pub fn restart(&self) -> u64 {
        let fresh = Incarnation::new(self.memory_limit);
        let previous = core::mem::replace(&mut *self.current.lock(), fresh);
        previous.end();
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.alive.store(true, Ordering::Release);
        generation
    }
}
