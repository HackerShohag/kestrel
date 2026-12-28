// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Battery and charger drivers, translated from Linux 7.3.5's
//! `drivers/power/supply` onto `kestrel-rfl`, one module per Linux file.
//!
//! A fuel gauge keeps its battery's data in registers a wrong write
//! spoils, and a wrong charging limit can damage the battery. So each
//! driver reaches its chip through a type that cannot write (the gauge),
//! or only the few registers and values that are meant (the charger).

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod bq27xxx_battery;
pub mod qcom_smbx;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] =
    &[&bq27xxx_battery::THIS_MODULE, &qcom_smbx::THIS_MODULE];

#[cfg(test)]
mod tests;
