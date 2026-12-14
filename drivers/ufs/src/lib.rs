// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! UFS (Universal Flash Storage) host controller drivers, translated from
//! Linux 7.3.5's `drivers/ufs` onto `kestrel-rfl`, one module per Linux
//! file. The disks behind them are SCSI disks (`kernel::scsi::sd`).

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod ufs_qcom;
pub mod ufs_quirks;
pub mod ufshcd;
pub mod ufshcd_pci;
pub mod ufshcd_pltfrm;
pub mod ufshci;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[&ufshcd_pci::THIS_MODULE, &ufs_qcom::THIS_MODULE];

#[cfg(test)]
mod tests;
