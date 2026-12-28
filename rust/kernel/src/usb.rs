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
//! [`hcd`] is the border to the drivers of host controllers, [`hub`]
//! notices devices and sets them up, [`device`] is one of them,
//! [`config`] reads what it says about itself, and [`Driver`] is what drives
//! a part of it.

pub mod ch9;
pub mod config;
pub mod device;
mod driver;
#[cfg(not(target_os = "none"))]
pub mod fake;
pub mod gadget;
pub mod hcd;
pub mod hub;

pub use driver::{
    Adapter, BUS, Bus, Complete, DeviceId, Driver, IdTable, Interface, Urb, Usb, UsbBase, UsbFamily,
};
