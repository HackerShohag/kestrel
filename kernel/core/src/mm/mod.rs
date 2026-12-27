// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Memory mechanism: physical frames, page tables, the kernel address space
//! and the boot heap.

pub mod buddy;
pub mod iova;
pub mod page_table;
mod pages;
mod slab;
#[cfg_attr(not(target_os = "none"), allow(dead_code))]
mod slots;

#[cfg(target_os = "none")]
pub(crate) mod domain_heap;
#[cfg(target_os = "none")]
pub mod frame;
#[cfg(target_os = "none")]
pub(crate) mod heap;
#[cfg(target_os = "none")]
pub mod kspace;
#[cfg(target_os = "none")]
mod large;
#[cfg_attr(not(target_os = "none"), path = "pinned_host.rs")]
pub mod pinned;
#[cfg(target_os = "none")]
pub(crate) mod shared;
#[cfg(target_os = "none")]
pub mod vm;

#[cfg(target_os = "none")]
pub use domain_heap::{DomainHeap, DomainHeapStats, current_heap_id, in_kernel_heap};
#[cfg(target_os = "none")]
pub use heap::{HEAP_CACHE_MAX, HeapStats, MemoryPolicy, heap_stats, set_memory_policy};

/// Size of a base page and of a physical frame.
pub const PAGE_SIZE: usize = 4096;

/// Round `value` up to a multiple of `align`, which must be a power of two.
pub const fn align_up(value: usize, align: usize) -> usize {
    (value + align - 1) & !(align - 1)
}

/// Round `value` down to a multiple of `align`, which must be a power of two.
pub const fn align_down(value: usize, align: usize) -> usize {
    value & !(align - 1)
}

/// Virtual address of physical address `paddr` in the direct map.
#[cfg(target_os = "none")]
pub(crate) const fn phys_to_virt(paddr: usize) -> usize {
    kestrel_bootinfo::PHYS_MAP_BASE as usize + paddr
}

/// Physical address behind a direct-map virtual address.
#[cfg(target_os = "none")]
pub(crate) const fn virt_to_phys(vaddr: usize) -> usize {
    vaddr - kestrel_bootinfo::PHYS_MAP_BASE as usize
}

/// Bring up memory management on the boot CPU.
#[cfg(target_os = "none")]
pub(crate) fn init(info: &kestrel_bootinfo::BootInfo) {
    frame::init(crate::boot::memory_regions(), info.phys_map_len as usize);
    kspace::init(info);
}
