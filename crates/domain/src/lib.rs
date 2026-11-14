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
//! What a fault leaves behind (see `kestrel_core::recover`): memory owned
//! by the abandoned call is leaked, and locks it held stay locked. Domains
//! should therefore keep their state to themselves and exchange owned
//! values with the outside, not share locked state with it.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use kestrel_core::recover::{self, Fault};
use kestrel_core::sync::SpinLock;

/// Why a call into a domain did not produce a result.
#[derive(Debug)]
pub enum DomainError {
    /// The domain faulted earlier and has not been restarted. The call was
    /// not made.
    Dead,
    /// The call panicked. The domain is now faulted.
    Fault(Fault),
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
}

impl Domain {
    /// Create a domain. It starts alive.
    pub fn new(name: &str) -> Arc<Domain> {
        Arc::new(Domain {
            name: String::from(name),
            alive: AtomicBool::new(true),
            generation: AtomicU64::new(0),
            faults: AtomicU64::new(0),
            last_fault: SpinLock::new(None),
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

    /// Run `action` inside the domain.
    ///
    /// `action` must own what it uses (`'static`): a call that is abandoned
    /// halfway must not leave borrowed data of the caller half-updated.
    pub fn call<R>(&self, action: impl FnOnce() -> R + 'static) -> Result<R, DomainError> {
        if !self.is_alive() {
            return Err(DomainError::Dead);
        }
        recover::catch(action).map_err(|fault| {
            // Calls already running elsewhere carry on; new ones are
            // refused from here until a restart.
            self.alive.store(false, Ordering::Release);
            self.faults.fetch_add(1, Ordering::AcqRel);
            *self.last_fault.lock() = Some(String::from(fault.message()));
            DomainError::Fault(fault)
        })
    }

    /// Accept calls again, as a new incarnation of the domain. Whoever
    /// calls this is responsible for having rebuilt the domain's state.
    pub fn restart(&self) -> u64 {
        let generation = self.generation.fetch_add(1, Ordering::AcqRel) + 1;
        self.alive.store(true, Ordering::Release);
        generation
    }
}
