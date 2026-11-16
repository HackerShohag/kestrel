// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Kernel entry on x86-64, and what the generic boot code asks of the
//! platform.

use core::arch::global_asm;
use core::sync::atomic::Ordering;

use super::{cpu, fpu, intc};
use crate::acpi;
use crate::sync::IrqGuard;

// The UEFI loader jumps here with a valid stack, interrupts off, paging on
// and the address of the boot info in `rdi`, which is passed through.
global_asm!(
    r#"
.section .text.entry, "ax"
.global _start
_start:
    xor ebp, ebp
    call {entry}
    ud2
.text
"#,
    entry = sym crate::boot::rust_entry,
);

/// Bring up what the rest of the core needs from the machine, once memory
/// management works: CPU features, firmware tables, interrupt controllers.
pub(crate) fn init_platform() {
    cpu::enable_protections();
    fpu::init_cpu();
    acpi::init();
    intc::init_boot();
    let hardware_id = intc::init_cpu();
    let irq = IrqGuard::new();
    crate::cpu::local(&irq)
        .hw_id
        .store(hardware_id, Ordering::Release);
    let madt = acpi::madt();
    crate::info!(
        "ACPI: {} CPUs, {} I/O APICs, boot CPU has APIC id {}",
        madt.cpus.len(),
        madt.io_apics.len(),
        hardware_id
    );
}

/// Number of CPUs the firmware lists as usable.
pub(crate) fn platform_cpu_count() -> usize {
    acpi::madt().cpus.len()
}
