// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `kestrel-core`: the trusted core of the Kestrel framekernel.
//!
//! This is the only kernel crate that may contain `unsafe`. It provides
//! mechanism and no policy: boot, memory primitives, traps, context switching,
//! device access handles, isolation primitives and synchronisation. Everything
//! built on top of it is safe Rust under `#![forbid(unsafe_code)]`.
//!
//! Modules that are pure logic (`mm::buddy`, `mm::page_table`, `sync`) also
//! build for the host so they can be unit tested and run under Miri. The
//! machine-facing modules exist only when building for the bare-metal target.

#![cfg_attr(not(test), no_std)]
#![deny(unsafe_op_in_unsafe_fn)]
// A host build that is not a test build is the build tooling using the
// parsers; much of the rest then has no caller.
#![cfg_attr(not(any(test, target_os = "none")), allow(dead_code))]

extern crate alloc;

pub use kestrel_bootinfo as bootinfo;

pub mod acpi;
pub mod fdt;
pub mod logring;
pub mod mm;
pub mod pci;
pub mod streams;
pub mod sync;

#[cfg(target_os = "none")]
pub mod arch;
#[cfg(target_os = "none")]
pub mod boot;
#[cfg(target_os = "none")]
pub mod console;
#[cfg(target_os = "none")]
pub mod cpu;
#[cfg(target_os = "none")]
pub mod dma;
#[cfg_attr(not(target_os = "none"), path = "exchange_host.rs")]
pub mod exchange;
#[cfg(target_os = "none")]
pub mod io;
#[cfg(target_os = "none")]
pub mod irq;
#[cfg(target_os = "none")]
mod panic;
#[cfg(target_os = "none")]
pub mod power;
#[cfg(target_os = "none")]
pub mod recover;
#[cfg(target_os = "none")]
pub mod task;
#[cfg(target_os = "none")]
pub mod time;
#[cfg(all(target_os = "none", target_arch = "aarch64"))]
pub mod usbcon;

/// Declare the kernel's main function.
///
/// The core's boot code calls it once on the boot CPU after the core itself
/// is initialised. The macro expands to the one exported symbol the core
/// looks for, so the crate that uses it can stay under
/// `#![forbid(unsafe_code)]`.
///
/// ```ignore
/// kestrel_core::kernel_main!(main);
/// fn main() { /* ... */ }
/// ```
#[macro_export]
macro_rules! kernel_main {
    ($main:path) => {
        #[unsafe(no_mangle)]
        pub extern "Rust" fn __kestrel_main() {
            let main: fn() = $main;
            main()
        }
    };
}
