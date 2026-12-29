// SPDX-License-Identifier: GPL-2.0-only

// Copyright(c) 1999 - 2018 Intel Corporation.

// Translated in part from Linux 7.3.5's drivers/net/ethernet/intel/e1000e
// (GPL-2.0-only), onto kestrel-rfl.

//! Intel's gigabit Ethernet cards on PCI Express: the 82571, 82572, 82573,
//! 82574 (what QEMU's `e1000e` is) and 82583 with copper ports.
//!
//! - `regs`: the registers and descriptors;
//! - `hw`: a card's state and its variants;
//! - `nvm`: the memory with its address and settings, only ever read;
//! - `phy`: the transceiver;
//! - `mac`: reset, address filters, link and flow control;
//! - `ring`: the descriptor rings;
//! - `netdev`: the interface;
//! - `pci`: the driver.
//!
//! Not translated: fibre and backplane ports, checksums and segmentation by
//! the card, frames longer than standard, time stamps, waking the machine.

mod hw;
mod mac;
mod netdev;
mod nvm;
pub mod pci;
mod phy;
pub(crate) mod regs;
mod ring;

kernel::module_pci_driver! {
    type: pci::E1000e,
    name: "e1000e",
    authors: ["Intel Corporation"],
    description: "Intel(R) PRO/1000 Network Driver",
    license: "GPL v2",
}
