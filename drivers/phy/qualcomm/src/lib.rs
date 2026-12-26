// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Qualcomm PHY drivers, translated from Linux 7.3.5's
//! `drivers/phy/qualcomm` onto `kestrel-rfl`, one module per Linux file.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

mod common;
pub mod phy_qcom_qmp_ufs;
pub mod phy_qcom_qusb2;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] =
    &[&phy_qcom_qmp_ufs::THIS_MODULE, &phy_qcom_qusb2::THIS_MODULE];
