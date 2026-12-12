// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The IOMMU of an Arm machine: an SMMUv3 (QEMU's `virt`, servers), which
//! translates PCI functions, or an SMMUv2, Arm's MMU-500 (Qualcomm's
//! phones), which translates the streams the device tree names. The core
//! drives at most one; each call goes to it.

use alloc::vec::Vec;

use super::{smmuv2, smmuv3};
use crate::dma::{BootMaster, DmaFault, Stream};

/// IO page-table entries are in the CPU's stage-1 format on both.
pub(crate) const ADDRESS_MASK: u64 = 0x0000_FFFF_FFFF_F000;

pub(crate) fn table_entry(paddr: usize) -> u64 {
    paddr as u64 | 0b11
}

/// A leaf entry: the memory attributes depend on whether the IOMMU's
/// devices are coherent with the CPU's caches.
pub(crate) fn leaf_entry(paddr: usize, writable: bool) -> u64 {
    if smmuv2::active() {
        smmuv2::leaf_entry(paddr, writable)
    } else {
        smmuv3::leaf_entry(paddr, writable)
    }
}

/// A DMA space as the IOMMU knows it.
#[derive(Clone, Copy)]
pub(crate) enum Space {
    V3(smmuv3::Space),
    V2(smmuv2::Space),
}

/// Find the IOMMU and switch it on with every device blocked.
pub(crate) fn init() {
    if !smmuv3::init() {
        smmuv2::init();
    }
}

/// The depth of the IO page tables, or 0 without an IOMMU.
pub(crate) fn levels() -> usize {
    smmuv3::levels().max(smmuv2::levels())
}

/// How many DMA spaces there can be at once.
pub(crate) fn max_spaces() -> usize {
    if smmuv2::active() {
        smmuv2::max_spaces()
    } else {
        smmuv3::max_spaces()
    }
}

/// Whether the IOMMU's devices snoop the CPU caches. If not, the memory
/// they share with the CPU has to be reached through an uncached mapping.
pub(crate) fn coherent() -> bool {
    !smmuv2::active() || smmuv2::coherent()
}

/// Make CPU writes at `vaddr` (page tables, zeroed buffers) visible to the
/// IOMMU and its devices.
pub(crate) fn sync(vaddr: usize, len: usize) {
    if smmuv2::active() {
        smmuv2::sync(vaddr, len);
    }
}

/// A space with tables at `root`; `id` names it on an SMMUv3.
pub(crate) fn create(id: u16, root: usize) -> Option<Space> {
    if smmuv2::active() {
        smmuv2::create(root).map(Space::V2)
    } else {
        smmuv3::create(id, root).map(Space::V3)
    }
}

/// Let go of a space no device uses any more.
pub(crate) fn destroy(space: Space) {
    match space {
        Space::V3(space) => smmuv3::destroy(space),
        Space::V2(space) => smmuv2::destroy(space),
    }
}

/// Translate PCI function `requester`'s requests through `space`.
pub(crate) fn attach(space: Space, segment: u16, requester: u16) -> bool {
    match space {
        Space::V3(space) => smmuv3::attach(space, segment, requester),
        Space::V2(_) => false,
    }
}

/// Block PCI function `requester`'s requests again.
pub(crate) fn detach(segment: u16, requester: u16) {
    smmuv3::detach(segment, requester);
}

/// Drop what the IOMMU caches of `space`'s tables.
pub(crate) fn flush(space: Space) {
    match space {
        Space::V3(space) => smmuv3::flush(space),
        Space::V2(space) => smmuv2::flush(space),
    }
}

/// Move the IOMMU's fault records to `out`.
pub(crate) fn take_faults(out: &mut Vec<DmaFault>) {
    smmuv3::take_faults(out);
    smmuv2::take_faults(out);
}

/// The device tree phandle of the IOMMU whose streams the core drives.
pub(crate) fn phandle() -> Option<u32> {
    smmuv2::phandle()
}

/// Translate `streams` through `space`. False, and nothing changed, if
/// the IOMMU cannot.
pub(crate) fn attach_streams(space: Space, streams: &[Stream]) -> bool {
    match space {
        Space::V2(space) => smmuv2::attach_streams(space, streams),
        Space::V3(_) => false,
    }
}

/// Block `streams` again.
pub(crate) fn detach_streams(streams: &[Stream]) {
    smmuv2::detach_streams(streams);
}

/// Devices the boot loader left reaching memory that must keep doing so
/// (a display scanning out the framebuffer): their streams and the
/// physical ranges they read.
pub(crate) fn boot_masters() -> Vec<BootMaster> {
    smmuv2::boot_masters()
}

/// Block every stream the boot loader left reaching memory that is not
/// attached by now.
pub(crate) fn seal() {
    smmuv2::seal();
}
