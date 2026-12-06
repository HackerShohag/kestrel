// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! SPMI controller drivers, translated from Linux 7.3.5's `drivers/spmi`
//! onto `kestrel-rfl`, one module per Linux file. The bus itself is
//! `kernel::spmi`.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod spmi_pmic_arb;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[&spmi_pmic_arb::THIS_MODULE];

#[cfg(test)]
mod tests;
