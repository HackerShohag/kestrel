// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Qualcomm SoC drivers, translated from Linux 7.3.5's
//! `drivers/soc/qcom` onto `kestrel-rfl`, one module per Linux file.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod cmd_db;
pub mod qcom_geni_se;
pub mod rpmh;
pub mod rpmh_rsc;
#[cfg(not(target_os = "none"))]
pub mod testing;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[
    &cmd_db::THIS_MODULE,
    &rpmh_rsc::THIS_MODULE,
    &qcom_geni_se::THIS_MODULE,
];

#[cfg(test)]
mod geni_se_tests;
#[cfg(test)]
mod tests;
