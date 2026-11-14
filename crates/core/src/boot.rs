// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Kernel entry and boot-time information.

use core::arch::global_asm;
use core::{slice, str};

use kestrel_bootinfo::{BOOT_MAGIC, BOOT_VERSION, BootInfo, MemoryRegion};

use crate::mm::phys_to_virt;
use crate::sync::Once;
use crate::{acpi, arch, console, cpu, mm, task, time};

// The loader jumps here with a valid stack, interrupts off, and the address
// of the boot info in `rdi`, which is passed through to `rust_entry`.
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
    entry = sym rust_entry,
);

unsafe extern "Rust" {
    /// Defined by the kernel binary through `kernel_main!`.
    fn __kestrel_main();
}

static BOOT_INFO: Once<BootInfo> = Once::new();

extern "sysv64" fn rust_entry(info: *const BootInfo) -> ! {
    console::init();
    crate::kprintln!();
    crate::info!(
        "kestrel-core: entered at {:#x}",
        rust_entry as *const () as usize
    );

    // SAFETY: the loader passes the address of a `BootInfo` it wrote into
    // memory reserved for it, mapped in the direct map. Every bit pattern is
    // a valid `BootInfo`, and the magic is checked before it is trusted.
    let info = unsafe { info.read() };
    assert!(info.magic == BOOT_MAGIC, "boot info has a bad magic");
    assert!(
        info.version == BOOT_VERSION,
        "boot info has an unknown version"
    );
    let info = BOOT_INFO.call_once(|| info);

    cpu::init_bsp();
    mm::init(info);
    cpu::enable_protections();
    arch::fpu::init_cpu();
    acpi::init();
    init_interrupts();
    time::init();
    time::start_tick();
    {
        let guard = crate::sync::IrqGuard::new();
        cpu::mark_online(cpu::local(&guard));
    }
    arch::smp::boot_aps();
    crate::info!(
        "{} of {} CPUs online",
        cpu::online_count(),
        acpi::madt().cpus.len()
    );

    // Kernel main runs as the first task, on a guarded stack.
    task::start(|| {
        // SAFETY: `kernel_main!` defines this symbol as a safe Rust function
        // with exactly this signature.
        unsafe { __kestrel_main() };
        crate::warn!("kernel main returned");
    })
}

/// Bring up the interrupt controllers on the boot CPU.
fn init_interrupts() {
    let madt = acpi::madt();
    arch::apic::init_bsp();
    let apic_id = arch::apic::init_local();
    arch::ioapic::init(madt);
    let guard = crate::sync::IrqGuard::new();
    cpu::local(&guard)
        .apic_id
        .store(apic_id, core::sync::atomic::Ordering::Release);
    crate::info!(
        "ACPI: {} CPUs, {} I/O APICs, boot CPU has APIC id {}",
        madt.cpus.len(),
        madt.io_apics.len(),
        apic_id
    );
}

/// The information handed over by the loader.
pub fn boot_info() -> &'static BootInfo {
    BOOT_INFO
        .get()
        .expect("boot info is set first thing at entry")
}

/// The physical memory map at hand-over, sorted by address.
pub fn memory_regions() -> &'static [MemoryRegion] {
    let info = boot_info();
    // SAFETY: the loader stored `memory_map_count` regions at this physical
    // address in memory marked `LOADER`, which the kernel never reuses, and
    // which is mapped in the direct map. Any bit pattern is a valid region.
    unsafe {
        slice::from_raw_parts(
            phys_to_virt(info.memory_map as usize) as *const MemoryRegion,
            info.memory_map_count as usize,
        )
    }
}

/// The kernel command line, or an empty string.
pub fn cmdline() -> &'static str {
    let info = boot_info();
    if info.cmdline == 0 {
        return "";
    }
    // SAFETY: as for `memory_regions`: `cmdline_len` bytes in `LOADER`
    // memory that is never reused.
    let bytes = unsafe {
        slice::from_raw_parts(
            phys_to_virt(info.cmdline as usize) as *const u8,
            info.cmdline_len as usize,
        )
    };
    str::from_utf8(bytes).unwrap_or("").trim()
}
