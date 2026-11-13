//! Synchronisation primitives of the core.

pub mod irq;
mod once;
mod spin;

pub use irq::IrqGuard;
pub use once::Once;
pub use spin::{SpinLock, SpinLockGuard};
