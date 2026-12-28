// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2011-2014, Intel Corporation.

// Translated in part from Linux 7.3.5's drivers/nvme/host (GPL-2.0-only),
// onto kestrel-rfl.

//! NVM Express over PCI Express: solid state disks on PCI.
//!
//! - [`spec`]: registers, commands and the data a controller describes
//!   itself with (Linux's `include/linux/nvme.h`).
//! - [`queue`]: a submission queue with its completion queue, and their
//!   doorbells (the queue half of `pci.c`).
//! - [`admin`]: the admin queue and its commands.
//! - [`io`]: the queues for reads and writes, and the disks' requests.
//! - [`ctrl`]: bringing a controller up, finding its namespaces and making
//!   disks of them (`core.c`).
//! - [`pci`]: the PCI driver.
//!
//! What Linux does with its request timeouts, aborting the command and
//! then resetting the controller, the supervisor of Kestrel's drivers does
//! here: it restarts the driver, whose probe resets the controller, and
//! the block layer gives it the unfinished requests again.
//!
//! Left out: fabrics and multipath, metadata and protection information,
//! zoned namespaces, controller and host memory buffers, power states and
//! suspend, polled queues and separate read queues, character devices and
//! passthrough, temperature sensors.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod admin;
pub mod ctrl;
pub mod io;
pub mod pci;
pub mod queue;
pub mod spec;

/// The modules of this crate, for the kernel to start.
pub static MODULES: &[&kernel::ThisModule] = &[&pci::THIS_MODULE];

#[cfg(test)]
mod tests;
