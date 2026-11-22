// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Interrupt numbers and controllers as the generic code sees them.
//!
//! On x86-64 an interrupt is identified by its vector. Device lines arrive
//! through the I/O APICs on vectors chosen here; the timer and the
//! inter-processor interrupts come from the local APIC.

use super::iommu::{self, Remap};
use super::{apic, ioapic};
use crate::acpi;
use crate::irq::Interrupt;
use crate::mm::PAGE_SIZE;

/// First vector of the remapped legacy interrupt controllers. Their lines
/// are masked; only spurious interrupts can arrive here.
pub(crate) const LEGACY_BASE: u32 = 32;
/// First vector available to devices.
const DEVICE_BASE: u32 = 48;
/// Local APIC timer.
pub(crate) const TIMER: u32 = 0xF0;
/// Wakes a halted CPU so that it looks at its run queue.
pub(crate) const RESCHEDULE: u32 = 0xF1;
/// Asks a CPU to flush its translation cache.
pub(crate) const TLB_FLUSH: u32 = 0xF2;
/// Stops a CPU for good; sent on panic.
pub(crate) const HALT: u32 = 0xF3;
/// Local APIC spurious interrupt.
pub(crate) const SPURIOUS: u32 = 0xFF;

/// Number of device lines that can be in use at once.
pub(crate) const DEVICE_LINES: usize = (TIMER - DEVICE_BASE) as usize;

/// Classify the interrupt on vector `id`.
pub(crate) fn classify(id: u32) -> Interrupt {
    match id {
        TIMER => Interrupt::Timer,
        RESCHEDULE => Interrupt::Reschedule,
        TLB_FLUSH => Interrupt::TlbFlush,
        HALT => Interrupt::Halt,
        // The local APIC's spurious vector is not acknowledged; neither is
        // a stray interrupt from the masked legacy controllers.
        SPURIOUS => Interrupt::Spurious,
        LEGACY_BASE..DEVICE_BASE => Interrupt::Spurious,
        DEVICE_BASE..TIMER => Interrupt::Device((id - DEVICE_BASE) as usize),
        _ => Interrupt::Unknown,
    }
}

/// Signal the end of the interrupt being handled.
pub(crate) fn end_of_interrupt(_id: u32) {
    apic::end_of_interrupt();
}

/// Send interrupt `id` to the CPU whose local APIC is `hardware_id`.
pub(crate) fn send_ipi(hardware_id: u64, id: u32) {
    apic::send_ipi(hardware_id as u32, id as u8);
}

/// Send a non-maskable interrupt to the CPU with this local APIC ID.
pub(crate) fn send_nmi(hardware_id: u64) -> bool {
    apic::send_nmi(hardware_id as u32);
    true
}

/// Stop every other CPU for good. Used on panic.
pub(crate) fn stop_other_cpus() {
    apic::halt_other_cpus();
}

/// Bring up the interrupt controllers. Runs once, on the boot CPU.
pub(crate) fn init_boot() {
    apic::init_bsp();
    ioapic::init(acpi::madt());
}

/// Enable the calling CPU's local interrupt controller and return the
/// CPU's hardware identifier.
pub(crate) fn init_cpu() -> u64 {
    apic::init_local() as u64
}

/// Whether physical range `start..end` contains registers of an interrupt
/// controller, which no driver may claim.
pub(crate) fn owns_memory(start: usize, end: usize) -> bool {
    let madt = acpi::madt();
    core::iter::once(madt.local_apic)
        .chain(madt.io_apics.iter().map(|entry| entry.address))
        .map(|address| address as usize)
        .any(|page| page < end && start < page + PAGE_SIZE)
}

/// How a legacy (ISA) interrupt is wired.
pub(crate) struct IsaRoute {
    /// The global system interrupt it arrives on.
    pub(crate) source: u32,
    pub(crate) level_triggered: bool,
    pub(crate) active_low: bool,
}

/// Look up how ISA interrupt `irq` is wired, from the firmware tables.
pub(crate) fn isa_route(irq: u8) -> IsaRoute {
    let route = acpi::madt().isa_route(irq);
    IsaRoute {
        source: route.gsi,
        level_triggered: route.level_triggered(),
        active_low: route.active_low(),
    }
}

/// Deliver device line `source` to the CPU with `hardware_id`, as the
/// interrupt that [`classify`] reports as `Device(slot)`. The line starts
/// masked. Returns `false` if no controller serves it.
pub(crate) fn route(
    source: u32,
    slot: usize,
    hardware_id: u64,
    level_triggered: bool,
    active_low: bool,
) -> bool {
    ioapic::route(
        source,
        (DEVICE_BASE as usize + slot) as u8,
        hardware_id as u32,
        level_triggered,
        active_low,
    )
}

/// Mask or unmask device line `source`.
pub(crate) fn set_line_masked(source: u32, masked: bool) {
    ioapic::set_masked(source, masked);
}

/// What a function's MSI capability is programmed with, and what to give
/// back when the interrupt goes.
pub(crate) struct MsiMessage {
    pub(crate) address: u64,
    pub(crate) data: u16,
    pub(crate) handle: usize,
}

/// The message that delivers device line `slot` to the CPU with
/// `hardware_id`, accepted only from PCI requester `requester`. It needs
/// interrupt remapping: without it a message names its vector itself, and
/// nothing ties it to the device.
pub(crate) fn msi_compose(slot: usize, hardware_id: u64, requester: u16) -> Option<MsiMessage> {
    if !iommu::remapping() {
        return None;
    }
    let index = iommu::allocate_entry()?;
    iommu::set_entry(
        index,
        Some(Remap {
            vector: (DEVICE_BASE as usize + slot) as u8,
            apic_id: hardware_id as u32,
            level_triggered: false,
            source: Some(requester),
        }),
    );
    // Remappable format (bit 4), the entry's index in bits 19:5 and 2,
    // no subhandle: the data is not looked at.
    let index64 = index as u64;
    let address = 0xFEE0_0000 | (index64 & 0x7FFF) << 5 | 1 << 4 | (index64 >> 15 & 1) << 2;
    Some(MsiMessage {
        address,
        data: 0,
        handle: index,
    })
}

/// Give back what [`msi_compose`] took for a message.
pub(crate) fn msi_release(handle: usize) {
    iommu::free_entry(handle);
}
