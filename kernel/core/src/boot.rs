// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Kernel entry and boot-time information.

use core::{slice, str};

use kestrel_bootinfo::{BOOT_MAGIC, BOOT_VERSION, BootInfo, MemoryKind, MemoryRegion};

use crate::fdt::Fdt;
use crate::mm::phys_to_virt;
use crate::sync::Once;
use crate::{arch, console, cpu, mm, task, time};

unsafe extern "Rust" {
    /// Defined by the kernel binary through `kernel_main!`.
    fn __kestrel_main();
}

static BOOT_INFO: Once<BootInfo> = Once::new();

/// First Rust code of the kernel. The architecture's entry code calls it on
/// the boot CPU with interrupts masked, a stack, and the boot information.
pub(crate) extern "C" fn rust_entry(info: *const BootInfo) -> ! {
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
    arch::init_platform();
    crate::pci::init();
    crate::dma::init();
    time::init();
    time::start_tick();
    {
        let guard = crate::sync::IrqGuard::new();
        cpu::mark_online(cpu::local(&guard));
    }
    arch::smp::boot_secondaries();
    crate::info!(
        "{} of {} CPUs online",
        cpu::online_count(),
        cpu::present_count()
    );

    // Kernel main runs as the first task, on a guarded stack.
    task::start(|| {
        // SAFETY: `kernel_main!` defines this symbol as a safe Rust function
        // with exactly this signature.
        unsafe { __kestrel_main() };
        crate::warn!("kernel main returned");
    })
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

/// The device tree that describes the machine, on machines that have one.
pub fn device_tree() -> Option<Fdt<'static>> {
    let info = boot_info();
    if info.dtb == 0 {
        return None;
    }
    // SAFETY: as for `memory_regions`: `dtb_len` bytes in `LOADER` memory
    // that is never reused. The parser treats the bytes as untrusted.
    let blob = unsafe {
        slice::from_raw_parts(
            phys_to_virt(info.dtb as usize) as *const u8,
            info.dtb_len as usize,
        )
    };
    Fdt::new(blob)
}

/// The initial RAM disk the boot loader loaded, if any: on x86-64 the
/// file `\kestrel\initrd` next to the kernel, elsewhere what the device
/// tree's `chosen` node names.
pub fn initrd() -> Option<&'static [u8]> {
    let info = boot_info();
    let (start, len) = (info.initrd, info.initrd_len);
    let end = start.checked_add(len)?;
    // Only memory the map says the loader kept, which is never reused.
    let kept = memory_regions().iter().any(|region| {
        region.kind == MemoryKind::LOADER && region.start <= start && end <= region.end()
    });
    if start == 0 || len == 0 || !kept {
        return None;
    }
    // SAFETY: the bytes lie in one `LOADER` region of the memory map,
    // which the kernel never reuses or writes, and RAM is in the direct
    // map. The contents are untrusted data to the caller.
    Some(unsafe { slice::from_raw_parts(phys_to_virt(start as usize) as *const u8, len as usize) })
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
