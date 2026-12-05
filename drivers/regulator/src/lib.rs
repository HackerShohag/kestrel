// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Voltage and current regulator drivers, translated from Linux 7.3.5's
//! `drivers/regulator` onto `kestrel-rfl`, one module per Linux file.
//! The framework they register with is `kernel::regulator`.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod fixed;
pub mod qcom_rpmh_regulator;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] =
    &[&fixed::THIS_MODULE, &qcom_rpmh_regulator::THIS_MODULE];

#[cfg(test)]
mod tests;
