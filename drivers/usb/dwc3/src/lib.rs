// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The DesignWare USB3 controller (DWC_usb3) as a USB device, translated
//! from Linux 7.3.5's `drivers/usb/dwc3` onto `kestrel-rfl`, one module
//! per Linux file:
//!
//! - [`dwc3`] (`core.c`, `core.h`): the registers, starting and stopping
//!   the controller, and the driver for `snps,dwc3`.
//! - [`gadget`] (`gadget.c`): endpoints, requests and the link's events.
//! - [`ep0`] (`ep0.c`): control transfers.
//! - [`dwc3_qcom`] (`dwc3-qcom-legacy.c`): what Qualcomm puts around it,
//!   `qcom,dwc3`.
//!
//! Left out: host mode and switching roles, SuperSpeed (a link comes up at
//! high speed at most), streams, isochronous endpoints, scatter lists,
//! resizing the transmit FIFOs, runtime power management, and the
//! workarounds for controllers other than DWC_usb3 2.50a and later, which
//! are refused.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod dwc3;
pub mod dwc3_qcom;
pub mod ep0;
pub mod gadget;
mod regs;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[&dwc3::THIS_MODULE, &dwc3_qcom::THIS_MODULE];

#[cfg(test)]
mod tests;
