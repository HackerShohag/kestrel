// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Kestrel's driver model, in safe Rust.
//!
//! A driver never touches a raw offset or a raw byte of DMA memory:
//!
//! - [`registers!`] declares a device's register block: each register's
//!   offset, width and whether it may be read, written or both. The block
//!   is checked against the size of the claimed range once, when it is
//!   made; afterwards every access is a named, typed method.
//! - [`dma_layout!`] declares a structure as the device lays it out in
//!   memory (little-endian, fields in order, no padding), and
//!   [`DmaArray`] reads and writes an array of them in a DMA buffer.
//! - [`pci`] (in the kernel only): drivers say which functions they drive,
//!   [`pci::probe`] claims the functions that match and hands them over,
//!   and [`pci::interrupt`] gives a function's interrupt, MSI where the
//!   machine delivers it safely and the legacy pin otherwise.
//!
//! The core decides what is safe: which ranges may be claimed, which
//! memory a device reaches, which interrupts it may send. This crate only
//! makes the core's handles convenient and hard to misuse.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod dma;
#[cfg(target_os = "none")]
pub mod pci;
pub mod registers;

pub use dma::{DmaArray, DmaMemory, Layout};
pub use registers::{Io, ReadOnly, ReadWrite, Register, Width, WriteOnly};
