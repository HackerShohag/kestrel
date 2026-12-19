// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Synchronisation primitives of the core.

pub mod irq;
#[cfg(target_os = "none")]
pub mod lockdep;
#[cfg(target_os = "none")]
mod mutex;
mod once;
#[cfg(target_os = "none")]
pub mod rcu;
mod spin;
pub mod spsc;

pub use irq::IrqGuard;
#[cfg(target_os = "none")]
pub use mutex::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
pub use once::Once;
/// Host builds have no tasks to block, so the sleeping lock is a spin lock
/// there: crates that wait for devices under a lock can then be tested on
/// the host with devices that finish at once.
#[cfg(not(target_os = "none"))]
pub use spin::{SpinLock as Mutex, SpinLockGuard as MutexGuard};
pub use spin::{SpinLock, SpinLockGuard};
