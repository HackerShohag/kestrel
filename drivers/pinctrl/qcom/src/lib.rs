// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Qualcomm pin controller drivers, translated from Linux 7.3.5's
//! `drivers/pinctrl/qcom` onto `kestrel-rfl`, one module per Linux file.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod pinctrl_msm;
pub mod pinctrl_sdm845;
pub mod pinctrl_spmi_gpio;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[
    &pinctrl_sdm845::THIS_MODULE,
    &pinctrl_spmi_gpio::THIS_MODULE,
];

#[cfg(test)]
mod spmi_gpio_tests;
#[cfg(test)]
mod tests;
