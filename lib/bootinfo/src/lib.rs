// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Boot protocol between the Kestrel loader and the kernel.
//!
//! The loader fills one [`BootInfo`] and passes its address (in the direct
//! map) to the kernel entry point in `rdi`. Every address stored inside the
//! structure is physical; the kernel reaches it through the direct map at
//! [`PHYS_MAP_BASE`].
//!
//! All types here are plain data for which every bit pattern is valid, so the
//! kernel can read them from loader-provided memory without further checks
//! beyond [`BOOT_MAGIC`].

#![no_std]
#![forbid(unsafe_code)]

/// "KESTREL1" in ASCII.
pub const BOOT_MAGIC: u64 = 0x4B45_5354_5245_4C31;

/// Bumped whenever [`BootInfo`] changes layout.
pub const BOOT_VERSION: u64 = 2;

/// Start of the direct map of physical memory.
pub const PHYS_MAP_BASE: u64 = 0xFFFF_8000_0000_0000;

/// Lowest address the kernel image may be linked at (top 2 GiB).
pub const KERNEL_BASE: u64 = 0xFFFF_FFFF_8000_0000;

/// What a range of physical memory is used for at hand-over.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MemoryKind(pub u32);

impl MemoryKind {
    /// Not usable, for a reason the kernel does not need to know.
    pub const RESERVED: Self = Self(0);
    /// Free RAM.
    pub const USABLE: Self = Self(1);
    /// Allocated by the loader and still in use: kernel image, boot page
    /// tables, boot stack, boot info, initrd, command line.
    pub const LOADER: Self = Self(2);
    /// ACPI tables; reclaimable once they have been parsed.
    pub const ACPI_RECLAIMABLE: Self = Self(3);
    /// ACPI non-volatile storage; must be preserved.
    pub const ACPI_NVS: Self = Self(4);
    /// Firmware runtime services code and data.
    pub const FIRMWARE: Self = Self(5);
    /// Memory-mapped device registers.
    pub const MMIO: Self = Self(6);
    /// RAM the firmware reported as faulty.
    pub const BAD: Self = Self(7);
}

/// One entry of the physical memory map. Entries are sorted by `start`, do not
/// overlap, and adjacent entries of the same kind are merged.
#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MemoryRegion {
    /// First byte of the range (physical, page aligned).
    pub start: u64,
    /// Length in bytes (a multiple of the page size).
    pub len: u64,
    /// Use of the range.
    pub kind: MemoryKind,
    /// Zero.
    pub reserved: u32,
}

impl MemoryRegion {
    /// One past the last byte of the range.
    pub const fn end(&self) -> u64 {
        self.start + self.len
    }
}

/// Everything the kernel learns from the loader.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BootInfo {
    /// Must equal [`BOOT_MAGIC`].
    pub magic: u64,
    /// Must equal [`BOOT_VERSION`].
    pub version: u64,
    /// Virtual address at which physical address 0 is mapped.
    pub phys_map_base: u64,
    /// Number of bytes of physical address space covered by the direct map.
    pub phys_map_len: u64,
    /// Physical address of an array of [`MemoryRegion`].
    pub memory_map: u64,
    /// Number of entries in that array.
    pub memory_map_count: u64,
    /// Lowest virtual address of the loaded kernel image.
    pub kernel_virt_base: u64,
    /// Physical address backing `kernel_virt_base`; the image is contiguous.
    pub kernel_phys_base: u64,
    /// Size of the loaded image in bytes.
    pub kernel_len: u64,
    /// Physical address of the ACPI RSDP, or 0.
    pub rsdp: u64,
    /// Physical address of the initial RAM disk, or 0.
    pub initrd: u64,
    /// Length of the initial RAM disk in bytes.
    pub initrd_len: u64,
    /// Physical address of the kernel command line (UTF-8, no terminator), or 0.
    pub cmdline: u64,
    /// Length of the command line in bytes.
    pub cmdline_len: u64,
    /// Physical address of the lowest byte of the boot stack.
    pub boot_stack: u64,
    /// Size of the boot stack in bytes.
    pub boot_stack_len: u64,
    /// Physical address of the device tree blob that describes the
    /// machine, or 0 on machines described by ACPI.
    pub dtb: u64,
    /// Length of the device tree blob in bytes.
    pub dtb_len: u64,
}
