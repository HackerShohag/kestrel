// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! A text console on a framebuffer.
//!
//! On a phone there is no serial port to watch, but the boot loader leaves
//! the display on and describes it in the device tree as a
//! `simple-framebuffer`: an area of memory whose contents are what the
//! screen shows. This crate draws the kernel console there.
//!
//! - `font`: a 5 by 9 bitmap font for printable ASCII.
//! - `text`: laying text out on any [`Surface`]; pure logic with host tests.
//! - `simplefb`: the surface that is the boot loader's framebuffer,
//!   registering the console with the core, and the console's history,
//!   which [`replay`] pages through on the screen when nothing else is
//!   going on (there is no input to scroll with).
//!
//! Everything here is safe code. The framebuffer's memory is reached
//! through the core's `IoMem` handle, which checks every access.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

mod font;
mod text;

#[cfg(target_os = "none")]
mod simplefb;

pub use text::{Color, Surface, TextConsole, lines};

#[cfg(target_os = "none")]
pub use simplefb::{Error, Replay, init, replay};
