// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Framebuffer device drivers, translated from Linux 7.3.5's
//! `drivers/video/fbdev` onto `kestrel-rfl`, one module per Linux file.
//! The console drawn on a framebuffer is `kestrel-fbcon`'s.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod simplefb;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[&simplefb::THIS_MODULE];

#[cfg(test)]
mod tests;
