// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! I2C bus (controller) drivers, translated from Linux 7.3.5's
//! `drivers/i2c/busses` onto `kestrel-rfl`, one module per Linux file,
//! and its SMBus chip emulator `drivers/i2c/i2c-stub.c`.
//! The I2C core itself is `kernel::i2c`.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod i2c_qcom_geni;
pub mod i2c_stub;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[&i2c_qcom_geni::THIS_MODULE];

#[cfg(test)]
mod geni_tests;
#[cfg(test)]
mod stub_tests;
