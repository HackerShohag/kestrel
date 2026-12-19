// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Block drivers from Linux 7.3.5's `drivers/block` on `kestrel-rfl`,
//! one module per Linux driver: virtio's block device (translated from
//! C), and `rnull`, Linux's Rust null block driver (unchanged). Both use
//! `kernel::block::mq`, Linux's Rust blk-mq API.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod virtio_blk;
// Linux's formatting, not this tree's, so that the files stay identical
// to Linux's.
#[rustfmt::skip]
pub mod rnull;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[&virtio_blk::THIS_MODULE, &rnull::THIS_MODULE];

#[cfg(test)]
mod tests;
