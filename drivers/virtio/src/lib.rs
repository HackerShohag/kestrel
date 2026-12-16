// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Virtio transports, translated from Linux 7.3.5's `drivers/virtio` onto
//! `kestrel-rfl`, one module per Linux file: the modern (virtio 1.0) PCI
//! transport. The virtio bus and ring are `kernel::virtio` in
//! `kestrel-rfl`, as in Linux they are the API drivers use.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod virtio_pci_common;
mod virtio_pci_modern;
pub mod virtio_pci_modern_dev;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[&virtio_pci_common::THIS_MODULE];

#[cfg(test)]
mod tests;
