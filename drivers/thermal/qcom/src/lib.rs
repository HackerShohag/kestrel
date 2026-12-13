// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Qualcomm thermal drivers, translated from Linux 7.3.5's
//! `drivers/thermal/qcom` onto `kestrel-rfl`, one module per Linux file.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod tsens;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[&tsens::THIS_MODULE];

#[cfg(test)]
mod tests;
