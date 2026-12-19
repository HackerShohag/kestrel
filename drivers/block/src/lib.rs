// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Block drivers, translated from Linux 7.3.5's `drivers/block` onto
//! `kestrel-rfl`, one module per Linux file: virtio's block device. They
//! use `kernel::block::mq`, Linux's Rust blk-mq API.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod virtio_blk;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[&virtio_blk::THIS_MODULE];

#[cfg(test)]
mod tests;
