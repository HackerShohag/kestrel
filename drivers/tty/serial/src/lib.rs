// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Serial (UART) drivers, translated from Linux 7.3.5's
//! `drivers/tty/serial` onto `kestrel-rfl`, one module per Linux file.
//! The serial core itself is `kernel::serial`; the terminals on top are
//! `kestrel-linux`'s. [`console`] is Kestrel's own: the kernel console on a
//! port.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod console;
pub mod qcom_geni_serial;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[&qcom_geni_serial::THIS_MODULE];

#[cfg(test)]
mod geni_tests;
