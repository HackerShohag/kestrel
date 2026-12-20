// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Network drivers from Linux 7.3.5's `drivers/net` on `kestrel-rfl`, one
//! module per Linux driver: virtio's network device (translated from C),
//! on `kernel::net`.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod virtio_net;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[&virtio_net::THIS_MODULE];

#[cfg(test)]
mod tests;
