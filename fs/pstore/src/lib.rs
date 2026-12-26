// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Persistent storage for the kernel's log, translated from Linux 7.3.5's
//! `fs/pstore` onto `kestrel-rfl`: what the console showed until the
//! machine restarted, for the boot after it.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod ram;
pub mod ram_core;
pub mod reed_solomon;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[&ram::THIS_MODULE];

#[cfg(test)]
mod tests;
