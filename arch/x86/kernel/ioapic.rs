// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! I/O APICs: routing of device interrupt lines to vectors.
//!
//! When the IOMMU remaps interrupts, an entry says which entry of the
//! remapping table its interrupts name (the remappable format), and the
//! remapping entry holds the vector and the destination. Those remapping
//! entries accept requests from any source: the I/O APIC's requester
//! identifier is not taken from the firmware, and an entry delivers only
//! the vector the core put in it.

use alloc::vec::Vec;

use super::iommu::{self, Remap};
use crate::acpi::Madt;
use crate::mm::phys_to_virt;
use crate::sync::SpinLock;

const REG_VERSION: u32 = 0x01;
const REG_REDIRECTION: u32 = 0x10;

const ENTRY_ACTIVE_LOW: u32 = 1 << 13;
const ENTRY_LEVEL: u32 = 1 << 15;
const ENTRY_MASKED: u32 = 1 << 16;
/// The high word's remappable-format bit (bit 48 of the entry).
const ENTRY_REMAPPABLE: u32 = 1 << 16;

struct IoApic {
    /// Virtual address of the register window.
    base: usize,
    gsi_base: u32,
    lines: u32,
    /// The remapping entry of each line, once it has one.
    remap: Vec<Option<usize>>,
}

impl IoApic {
    fn read(&self, register: u32) -> u32 {
        // SAFETY: `base` is the address of an I/O APIC taken from the MADT,
        // inside the direct map. Offset 0 selects a register and offset 0x10
        // accesses it; the lock around `IOAPICS` keeps the pair atomic.
        unsafe {
            (self.base as *mut u32).write_volatile(register);
            ((self.base + 0x10) as *const u32).read_volatile()
        }
    }

    fn write(&self, register: u32, value: u32) {
        // SAFETY: as in `read`.
        unsafe {
            (self.base as *mut u32).write_volatile(register);
            ((self.base + 0x10) as *mut u32).write_volatile(value);
        }
    }

    fn serves(&self, gsi: u32) -> bool {
        (self.gsi_base..self.gsi_base + self.lines).contains(&gsi)
    }
}

static IOAPICS: SpinLock<Vec<IoApic>> = SpinLock::new(Vec::new());

/// Register every I/O APIC from the MADT and mask all of their lines.
pub(crate) fn init(madt: &Madt) {
    let mut ioapics = IOAPICS.lock();
    for entry in &madt.io_apics {
        let mut ioapic = IoApic {
            base: phys_to_virt(entry.address as usize),
            gsi_base: entry.gsi_base,
            lines: 0,
            remap: Vec::new(),
        };
        ioapic.lines = ((ioapic.read(REG_VERSION) >> 16) & 0xFF) + 1;
        ioapic.remap = alloc::vec![None; ioapic.lines as usize];
        for line in 0..ioapic.lines {
            ioapic.write(REG_REDIRECTION + 2 * line, ENTRY_MASKED);
            ioapic.write(REG_REDIRECTION + 2 * line + 1, 0);
        }
        ioapics.push(ioapic);
    }
}

/// Deliver global system interrupt `gsi` as `vector` to the CPU with local
/// APIC `apic_id`. The line starts masked. Returns `false` if no I/O APIC
/// serves `gsi`.
pub(crate) fn route(gsi: u32, vector: u8, apic_id: u32, level: bool, active_low: bool) -> bool {
    let mut ioapics = IOAPICS.lock();
    let Some(ioapic) = ioapics.iter_mut().find(|ioapic| ioapic.serves(gsi)) else {
        return false;
    };
    let line = (gsi - ioapic.gsi_base) as usize;
    let register = REG_REDIRECTION + 2 * line as u32;
    // The vector stays in the entry when remapped too: the end of a
    // level-triggered interrupt reaches the I/O APIC by vector.
    let mut low = vector as u32 | ENTRY_MASKED;
    if level {
        low |= ENTRY_LEVEL;
    }
    if active_low {
        low |= ENTRY_ACTIVE_LOW;
    }
    let high = if iommu::remapping() {
        let Some(index) = ioapic.remap[line].or_else(iommu::allocate_entry) else {
            return false;
        };
        ioapic.remap[line] = Some(index);
        // Masked while the remapping entry changes.
        ioapic.write(register, ENTRY_MASKED);
        iommu::set_entry(
            index,
            Some(Remap {
                vector,
                apic_id,
                level_triggered: level,
                source: None,
            }),
        );
        low |= (index as u32 >> 15 & 1) << 11;
        ENTRY_REMAPPABLE | (index as u32 & 0x7FFF) << 17
    } else {
        apic_id << 24
    };
    ioapic.write(register + 1, high);
    ioapic.write(register, low);
    true
}

/// Mask or unmask global system interrupt `gsi`.
pub(crate) fn set_masked(gsi: u32, masked: bool) {
    let ioapics = IOAPICS.lock();
    if let Some(ioapic) = ioapics.iter().find(|ioapic| ioapic.serves(gsi)) {
        let register = REG_REDIRECTION + 2 * (gsi - ioapic.gsi_base);
        let low = ioapic.read(register);
        ioapic.write(
            register,
            if masked {
                low | ENTRY_MASKED
            } else {
                low & !ENTRY_MASKED
            },
        );
    }
}
