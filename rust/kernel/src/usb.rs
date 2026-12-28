// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! USB, the device side: a machine that is plugged into a host, as a
//! phone into a computer.
//!
//! [`ch9`] has what both sides agree on (chapter 9 of the USB 2.0
//! specification), [`gadget`] the interface between the drivers of
//! device controllers and those of what the device is to its host.
//!
//! The other side, devices plugged into this machine, is being added:
//! [`config`] reads what such a device says about itself.

pub mod ch9;
pub mod config;
pub mod gadget;
