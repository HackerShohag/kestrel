// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2008 Intel Corp.

// Translated in part from Linux 7.3.5's drivers/usb/host (GPL-2.0-only), onto
// kestrel-rfl.

//! USB host controllers with the eXtensible Host Controller Interface.
//!
//! - [`trb`]: transfer request blocks, the entries of all rings (`xhci.h`).
//! - [`ring`]: the rings the driver and the controller pass them through
//!   (the ring half of `xhci-ring.c`).

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod ring;
pub mod trb;

#[cfg(test)]
mod tests;
