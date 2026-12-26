// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! What the machine can be to a USB host, translated from Linux 7.3.5's
//! `drivers/usb/gadget` onto `kestrel-rfl`, one module per Linux file.
//!
//! [`composite`] is the framework for devices made of functions. The
//! functions are a serial port ([`f_acm`], with the port in [`u_serial`])
//! and a network interface ([`f_ncm`], with the interface in
//! [`u_ether`]). Devices with them are there from boot ([`serial`], Linux's
//! `g_serial`, and [`cdc2`], its `g_cdc`), or user space makes them
//! ([`configfs`]).
//!
//! The controllers' drivers are elsewhere (`kestrel-dwc3`); both sides
//! meet in `kernel::usb::gadget`.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod cdc2;
pub mod composite;
pub mod configfs;
pub mod f_acm;
pub mod f_ncm;
pub mod serial;
pub mod u_ether;
pub mod u_serial;

#[cfg(test)]
mod tests;
