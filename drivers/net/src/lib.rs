// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Network drivers from Linux 7.3.5's `drivers/net` on `kestrel-rfl`, one
//! module per Linux driver: virtio's network device and Intel's gigabit
//! cards (translated from C), on `kernel::net`, and Linux's Rust PHY
//! drivers (unchanged), on `kernel::net::phy`.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod e1000e;
pub mod virtio_net;

/// PHY drivers (`drivers/net/phy`).
pub mod phy {
    pub mod ax88796b_rust;
    pub mod qt2025;
}

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[
    &virtio_net::THIS_MODULE,
    &e1000e::THIS_MODULE,
    &phy::ax88796b_rust::THIS_MODULE,
    &phy::qt2025::THIS_MODULE,
];

#[cfg(test)]
mod phy_tests;
#[cfg(test)]
mod tests;
