// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Multifunction device drivers, translated from Linux 7.3.5's
//! `drivers/mfd` onto `kestrel-rfl`, one module per Linux file: chips
//! whose functions (keys, clocks, regulators) each get a device of their
//! own below the chip's.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod qcom_spmi_pmic;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[&qcom_spmi_pmic::THIS_MODULE];

#[cfg(test)]
mod tests;
