// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! GPIO controllers, translated from Linux 7.3.5's `drivers/gpio` onto
//! `kestrel-rfl`, one module per Linux file. Controllers that are part of
//! a pin controller (Qualcomm's TLMM, the PMIC GPIOs) live with it under
//! `drivers/pinctrl`.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod gpio_pl061;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[&gpio_pl061::THIS_MODULE];

#[cfg(test)]
mod pl061_tests;
