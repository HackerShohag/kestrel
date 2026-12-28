// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2008 Intel Corp.

// Translated in part from Linux 7.3.5's drivers/usb/host (GPL-2.0-only), onto
// kestrel-rfl.

//! USB host controllers with the eXtensible Host Controller Interface.
//!
//! - [`trb`]: transfer request blocks, the entries of all rings (`xhci.h`).
//! - [`ring`]: the rings the driver and the controller pass them through
//!   (the ring half of `xhci-ring.c`).
//! - [`regs`]: the registers, and where the controller says they are.
//! - [`context`]: what the controller knows of a device and its endpoints
//!   (the context half of `xhci-mem.c`).
//! - [`ctrl`]: the controller: starting and stopping it, commands, events
//!   (`xhci.c`).
//! - [`device`]: devices, their slots, addresses and endpoints (`xhci.c`).
//! - [`hub`]: the ports of the controller (`xhci-hub.c`).
//! - [`transfer`]: transfers on an endpoint's ring, and getting it going
//!   again after an error (the rest of `xhci-ring.c`).
//! - [`host`]: what the USB core asks for, answered with all of these.
//! - [`pci`]: the PCI driver (`xhci-pci.c`, and the hand-over from the
//!   firmware of `pci-quirks.c`).

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod context;
pub mod ctrl;
pub mod device;
pub mod host;
pub mod hub;
pub mod pci;
pub mod regs;
pub mod ring;
pub mod transfer;
pub mod trb;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[&pci::THIS_MODULE];

#[cfg(test)]
mod tests;
