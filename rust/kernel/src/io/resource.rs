// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Resources: the ranges of addresses a device decodes.

use crate::str::{CStr, CString};

/// A size or address of a resource.
pub type ResourceSize = u64;

/// A physical address.
pub type PhysAddr = u64;

/// What kind of resource it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Flags(u32);

impl Flags {
    /// Memory-mapped registers or memory.
    pub const IORESOURCE_MEM: Flags = Flags(0x200);
    /// I/O ports.
    pub const IORESOURCE_IO: Flags = Flags(0x100);
    /// An interrupt.
    pub const IORESOURCE_IRQ: Flags = Flags(0x400);
    /// Memory that must be mapped non-posted.
    pub const IORESOURCE_MEM_NONPOSTED: Flags = Flags(0x0040_0000);

    /// Whether all of `flags` are set.
    pub fn contains(self, flags: Flags) -> bool {
        self.0 & flags.0 == flags.0
    }
}

impl core::ops::BitOr for Flags {
    type Output = Flags;
    fn bitor(self, other: Flags) -> Flags {
        Flags(self.0 | other.0)
    }
}

/// A range a device decodes.
#[derive(Clone)]
pub struct Resource {
    start: ResourceSize,
    size: ResourceSize,
    name: Option<CString>,
    flags: Flags,
}

impl Resource {
    pub(crate) fn memory(
        start: ResourceSize,
        size: ResourceSize,
        name: Option<CString>,
    ) -> Resource {
        Resource {
            start,
            size,
            name,
            flags: Flags::IORESOURCE_MEM,
        }
    }

    /// A range of I/O ports.
    pub fn ports(start: ResourceSize, size: ResourceSize, name: Option<CString>) -> Resource {
        Resource {
            start,
            size,
            name,
            flags: Flags::IORESOURCE_IO,
        }
    }

    /// The first address.
    pub fn start(&self) -> ResourceSize {
        self.start
    }

    /// How many addresses.
    pub fn size(&self) -> ResourceSize {
        self.size
    }

    /// Its name, from `reg-names`.
    pub fn name(&self) -> Option<&CStr> {
        self.name.as_deref()
    }

    /// What kind of resource it is.
    pub fn flags(&self) -> Flags {
        self.flags
    }
}

impl core::fmt::Debug for Resource {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "[mem {:#x}-{:#x}]",
            self.start,
            self.start + self.size.saturating_sub(1)
        )
    }
}
