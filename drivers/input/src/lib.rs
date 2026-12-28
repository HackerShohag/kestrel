// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Input drivers, translated from Linux 7.3.5's `drivers/input` onto
//! `kestrel-rfl`, one module per Linux file: keys, buttons, switches
//! and touch screens, reported through `kernel::input`.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod evbug;
pub mod gpio_keys;
pub mod pm8941_pwrkey;
pub mod rmi4;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[
    &gpio_keys::THIS_MODULE,
    &pm8941_pwrkey::THIS_MODULE,
    &rmi4::THIS_MODULE,
];

/// Held by each test: the simulated clock and interrupts are global.
#[cfg(test)]
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod gpio_keys_tests;
#[cfg(test)]
mod tests;
