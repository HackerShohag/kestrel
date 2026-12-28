// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `kestrel-rfl`: the API of Linux's Rust `kernel` crate, implemented on
//! Kestrel.
//!
//! Linux's Rust drivers are written against the `kernel` crate, which
//! wraps Linux's C internals. This crate offers the same names and
//! signatures on top of Kestrel's own services, so that those drivers
//! build here with small patches, and so that drivers translated from C
//! look like Linux's Rust drivers. The reference is the `kernel` crate of
//! Linux 7.3.5 (`cargo xtask linux-source`).
//!
//! Where Kestrel differs, the difference is on the safe side:
//!
//! - No `unsafe` outside Kestrel's core, so the functions that are
//!   `unsafe` in Linux (requesting an interrupt, for example) are safe
//!   here, and drivers drop the `unsafe` blocks around them.
//! - Initialisers (`PinInit`, `pin_init!`) build a value and pin it
//!   afterwards instead of writing it into place (see [`init`]).
//! - A bound device's driver data lives in the bus's own future, which
//!   lets it borrow from the device for as long as it is bound (see
//!   [`platform`]).
//! - Interrupt handlers own what they use (`'static`), because they run
//!   in their own task (see [`irq`]).
//!
//! What a driver may do is still decided by Kestrel's core: which
//! registers it may claim, which interrupts and which memory a device
//! reaches.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

// Linux's crate has its own `alloc` module, so Rust's is renamed.
extern crate alloc as rust_alloc;
// The macros name items as `::kernel::...`, which has to work inside this
// crate as well.
extern crate self as kernel;

/// The procedural macros, as Linux's crate offers them.
pub use macros;

pub mod acpi;
pub mod alloc;
pub mod block;
pub mod clk;
pub mod configfs;
pub mod cpu;
pub mod cpufreq;
pub mod cpumask;
pub mod device;
pub mod device_id;
pub mod devres;
pub mod dma;
pub mod driver;
pub mod error;
pub mod firmware;
pub mod fmt;
pub mod gpio;
pub mod i2c;
pub mod ida;
pub mod init;
pub mod input;
pub mod io;
pub mod irq;
pub mod isolation;
pub mod module;
pub mod net;
pub mod nvmem;
pub mod of;
pub mod opp;
pub mod page;
pub mod pci;
pub mod phy;
pub mod pinctrl;
pub mod platform;
pub mod pm_domain;
pub mod power_supply;
pub mod prelude;
pub mod print;
pub mod reboot;
pub mod regmap;
pub mod regulator;
pub mod reset;
pub mod revocable;
pub mod rtc;
pub mod scsi;
pub mod serial;
pub mod sizes;
pub mod spmi;
pub mod str;
pub mod sync;
pub mod sysfs;
#[cfg(not(target_os = "none"))]
pub mod testing;
pub mod thermal;
pub mod time;
pub mod transmute;
pub mod types;
pub mod uapi;
pub mod usb;
pub mod virtio;
pub mod workqueue;

pub use module::{InPlaceModule, Module, ThisModule};

/// What Linux's `build_assert!` checks while compiling; here it is
/// checked when the code runs, and a failure is a panic.
#[macro_export]
macro_rules! build_assert {
    ($condition:expr $(,)?) => {
        assert!($condition)
    };
    ($condition:expr, $message:expr $(,)?) => {
        assert!($condition, "{}", $message)
    };
}

/// Linux's `build_error!`: code that must never be reached.
#[macro_export]
macro_rules! build_error {
    () => {
        panic!("build_error! reached")
    };
    ($message:expr) => {
        panic!("{}", $message)
    };
}
