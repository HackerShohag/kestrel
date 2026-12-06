// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Input drivers, translated from Linux 7.3.5's `drivers/input` onto
//! `kestrel-rfl`, one module per Linux file: keys, buttons and switches,
//! reported through `kernel::input`.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod pm8941_pwrkey;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[&pm8941_pwrkey::THIS_MODULE];

#[cfg(test)]
mod tests;
