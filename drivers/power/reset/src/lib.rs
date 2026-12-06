// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Restart and power-off drivers, translated from Linux 7.3.5's
//! `drivers/power/reset` onto `kestrel-rfl`, one module per Linux file:
//! what a machine needs done before it restarts, such as leaving the
//! boot loader the reason.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod qcom_pon;
pub mod reboot_mode;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[&qcom_pon::THIS_MODULE];

#[cfg(test)]
mod tests;
