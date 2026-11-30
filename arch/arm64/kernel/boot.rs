// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Kernel entry on AArch64, and what the generic boot code asks of the
//! platform.
//!
//! The image is loaded the way a Linux arm64 `Image` is: a boot loader
//! puts it anywhere in RAM at a 2 MiB boundary plus 0x80000 and jumps to
//! its first byte with the MMU off and the address of a device tree in
//! `x0`. QEMU does that for `-kernel`, and so do the boot loaders of
//! phones. There is no loader of our own in between, so what the UEFI
//! loader does on x86-64 happens here: page tables to get the kernel to
//! its link address, and a [`BootInfo`] with the memory map.

use core::arch::global_asm;
use core::cell::UnsafeCell;
use core::slice;
use core::sync::atomic::Ordering;

use kestrel_bootinfo::{
    BOOT_MAGIC, BOOT_VERSION, BootInfo, MemoryKind, MemoryRegion, PHYS_MAP_BASE,
};

use super::{cpu, fpu, intc, serial, smp};
use crate::fdt::{self, Fdt};
use crate::mm::{align_up, phys_to_virt};
use crate::sync::IrqGuard;

// `_start` begins with the 64-byte header boot loaders look for: a branch
// over it, the offset from a 2 MiB boundary the image wants to be loaded
// at, its size in memory, flags (little endian, 4 KiB pages, load
// anywhere) and the magic number.
//
// Then, on the boot processor:
// - mask everything and keep the device tree address (x19) and the
//   address `_start` was loaded at (x20);
// - if entered in EL2, configure it to stay out of the way (64-bit EL1,
//   timers and the interrupt controller's system registers accessible, no
//   traps) and drop to EL1;
// - clear `.bss`;
// - build the entry tables. User half: one 1 GiB block that maps the
//   image's surroundings onto themselves, needed only for the moment the
//   MMU comes on. Kernel half: the image at its link address in 2 MiB
//   blocks, and the direct map of the lowest 512 GiB in 1 GiB blocks,
//   device memory below the gigabyte the image is in (that is where the
//   machines this runs on keep their devices) and ordinary memory from
//   there on. These tables serve until `mm::kspace` builds the real ones;
// - turn the MMU on, jump to the link address, load the boot stack and
//   call `early_entry`.
//
// Another processor enters at `secondary_start`: the same drop to EL1 and
// the same tables, then straight to the kernel's own tables, the stack
// prepared for it, and `secondary_entry`.
//
// Before the MMU is on, only position-independent instructions are used,
// and no data is read: caches are off and another processor's writes may
// not have reached memory.
//
// Constants: 0x30d00800 is the reset value of SCTLR_EL1 with the MMU off.
// Block entries: 0x701 is valid, accessed, inner shareable, kernel
// read-write, memory attribute 0; 0x405 the same for device memory
// (attribute 1, not shareable); 0x60 in the top 16 bits forbids execution.
// MAIR 0x4404ff: attribute 0 is write-back cached memory, attribute 1 device
// memory, attribute 2 normal memory that is not cached (write-combining).
// TCR 0xb5103510: 48-bit halves, 4 KiB pages, cached and inner shareable
// table walks, 8-bit address-space identifiers taken from TTBR0 (A1 and AS
// clear); the physical address size is copied in from the feature
// register, capped at 48 bits. SCTLR 0x100d: MMU, data and instruction
// caches, stack alignment checking.
global_asm!(
    r#"
.section .text.entry, "ax"
.global _start
_start:
    b 10f
    .long 0
    .quad 0x80000
    .quad __image_size
    .quad 0xa
    .quad 0
    .quad 0
    .quad 0
    .long 0x644d5241
    .long 0
10:
    msr daifset, #0xf
    mov x19, x0
    adr x20, _start
    bl boot_enter_el1

    adrp x0, __bss_start
    add x0, x0, :lo12:__bss_start
    adrp x1, __bss_end
    add x1, x1, :lo12:__bss_end
11:
    cmp x0, x1
    b.hs 12f
    str xzr, [x0], #8
    b 11b
12:
    sub x21, x20, #0x80000
    tst x21, #0x1fffff
    b.ne boot_hang

    adrp x0, boot_user_l0
    add x0, x0, :lo12:boot_user_l0
    adrp x1, boot_user_l1
    add x1, x1, :lo12:boot_user_l1
    lsr x2, x20, #39
    and x2, x2, #511
    orr x3, x1, #3
    str x3, [x0, x2, lsl #3]
    lsr x2, x20, #30
    and x2, x2, #511
    and x3, x20, #0xffffffffc0000000
    mov x4, #0x701
    orr x3, x3, x4
    str x3, [x1, x2, lsl #3]

    adrp x0, boot_kernel_l0
    add x0, x0, :lo12:boot_kernel_l0
    adrp x1, boot_direct_l1
    add x1, x1, :lo12:boot_direct_l1
    orr x3, x1, #3
    str x3, [x0, #2048]
    lsr x5, x20, #30
    mov x2, #0
13:
    lsl x3, x2, #30
    mov x4, #0x701
    cmp x2, x5
    b.hs 14f
    mov x4, #0x405
14:
    movk x4, #0x60, lsl #48
    orr x3, x3, x4
    str x3, [x1, x2, lsl #3]
    add x2, x2, #1
    cmp x2, #512
    b.lo 13b

    adrp x1, boot_image_l1
    add x1, x1, :lo12:boot_image_l1
    orr x3, x1, #3
    str x3, [x0, #4088]
    adrp x2, boot_image_l2
    add x2, x2, :lo12:boot_image_l2
    orr x3, x2, #3
    str x3, [x1, #4080]
    mov x4, #0
    mov x5, #0x701
15:
    add x3, x21, x4, lsl #21
    orr x3, x3, x5
    str x3, [x2, x4, lsl #3]
    add x4, x4, #1
    cmp x4, #32
    b.lo 15b

    bl boot_enable_mmu
    ldr x8, =16f
    br x8
16:
    msr spsel, #1
    adrp x0, boot_stack_top
    add x0, x0, :lo12:boot_stack_top
    mov sp, x0
    mov x29, xzr
    mov x30, xzr
    mov x0, x19
    mov x1, x20
    bl {early_entry}
boot_hang:
    wfi
    b boot_hang

.global secondary_start
secondary_start:
    msr daifset, #0xf
    bl boot_enter_el1
    bl boot_enable_mmu
    ldr x8, =17f
    br x8
17:
    msr spsel, #1
    adrp x0, {kernel_root}
    ldr x0, [x0, :lo12:{kernel_root}]
    msr ttbr1_el1, x0
    isb
    tlbi vmalle1
    dsb nsh
    isb
    adrp x0, {secondary_stack}
    ldr x0, [x0, :lo12:{secondary_stack}]
    mov sp, x0
    adrp x0, {secondary_arg}
    ldr x0, [x0, :lo12:{secondary_arg}]
    mov x29, xzr
    mov x30, xzr
    bl {secondary_entry}
    b boot_hang

boot_enter_el1:
    mrs x0, CurrentEL
    lsr x0, x0, #2
    cmp x0, #2
    b.eq 20f
    mov x0, #0x0800
    movk x0, #0x30d0, lsl #16
    msr sctlr_el1, x0
    isb
    ret
20:
    mov x0, #0x80000000
    msr hcr_el2, x0
    mov x0, #3
    msr cnthctl_el2, x0
    msr cntvoff_el2, xzr
    mov x0, #0x33ff
    msr cptr_el2, x0
    msr hstr_el2, xzr
    mrs x0, id_aa64pfr0_el1
    ubfx x0, x0, #24, #4
    cbz x0, 21f
    mrs x0, S3_4_C12_C9_5
    orr x0, x0, #0xf
    msr S3_4_C12_C9_5, x0
    isb
21:
    mrs x0, midr_el1
    msr vpidr_el2, x0
    mrs x0, mpidr_el1
    msr vmpidr_el2, x0
    msr vttbr_el2, xzr
    mov x0, #0x0800
    movk x0, #0x30d0, lsl #16
    msr sctlr_el1, x0
    mov x0, #0x3c5
    msr spsr_el2, x0
    msr elr_el2, x30
    eret

boot_enable_mmu:
    mov x0, #0x04ff
    movk x0, #0x44, lsl #16
    msr mair_el1, x0
    mrs x0, id_aa64mmfr0_el1
    and x0, x0, #0xf
    mov x1, #5
    cmp x0, x1
    csel x0, x0, x1, lo
    mov x1, #0x3510
    movk x1, #0xb510, lsl #16
    orr x1, x1, x0, lsl #32
    msr tcr_el1, x1
    adrp x0, boot_user_l0
    add x0, x0, :lo12:boot_user_l0
    msr ttbr0_el1, x0
    adrp x0, boot_kernel_l0
    add x0, x0, :lo12:boot_kernel_l0
    msr ttbr1_el1, x0
    isb
    tlbi vmalle1
    dsb nsh
    isb
    mrs x0, sctlr_el1
    mov x1, #0x100d
    orr x0, x0, x1
    msr sctlr_el1, x0
    isb
    ret
.ltorg

.section .bss.boot, "aw", %nobits
.balign 4096
boot_user_l0:
    .space 4096
boot_user_l1:
    .space 4096
boot_kernel_l0:
    .space 4096
boot_direct_l1:
    .space 4096
boot_image_l1:
    .space 4096
boot_image_l2:
    .space 4096
boot_stack:
    .space 65536
boot_stack_top:
.text
"#,
    early_entry = sym early_entry,
    secondary_entry = sym smp::secondary_entry,
    kernel_root = sym smp::KERNEL_ROOT,
    secondary_stack = sym smp::SECONDARY_STACK,
    secondary_arg = sym smp::SECONDARY_ARG,
);

unsafe extern "C" {
    static __image_start: u8;
    static __image_end: u8;
    static boot_stack: u8;
    static boot_stack_top: u8;
}

/// The entry tables map this much physical address space.
const ENTRY_MAP_LEN: u64 = 512 << 30;
const GIB: usize = 1 << 30;
const MAX_REGIONS: usize = 128;

/// The memory map handed to the generic boot code. It lives in the kernel
/// image because nothing can be allocated yet.
struct MapStorage(UnsafeCell<[MemoryRegion; MAX_REGIONS]>);

// SAFETY: written once by the boot processor in `early_entry`, before any
// other code runs, and only read afterwards.
unsafe impl Sync for MapStorage {}

static MEMORY_MAP: MapStorage = MapStorage(UnsafeCell::new(
    [MemoryRegion {
        start: 0,
        len: 0,
        kind: MemoryKind::RESERVED,
        reserved: 0,
    }; MAX_REGIONS],
));

/// The device tree blob at physical address `paddr`, if there is one.
///
/// # Safety
/// The direct map in force must cover the blob, and the memory must not
/// be written while the returned slice is in use.
unsafe fn device_tree_at(paddr: usize) -> Option<&'static [u8]> {
    if paddr == 0 || paddr as u64 >= ENTRY_MAP_LEN {
        return None;
    }
    let start = phys_to_virt(paddr) as *const u8;
    // SAFETY: the boot loader passes the address of a device tree in RAM,
    // which the direct map covers. The header says how long the blob is;
    // a wrong address shows as a bad magic number.
    unsafe {
        let size = fdt::blob_size(slice::from_raw_parts(start, 8))?;
        Some(slice::from_raw_parts(start, size))
    }
}

/// A property that holds an address in one or two cells.
fn address_property(node: &fdt::Node<'_>, name: &str) -> Option<u64> {
    let value = node.property(name)?;
    match value.len() {
        4 => Some(u32::from_be_bytes(value.try_into().ok()?) as u64),
        8 => Some(u64::from_be_bytes(value.try_into().ok()?)),
        _ => None,
    }
}

/// First Rust code on the boot processor: describe the machine to the
/// generic boot code the way a loader would, and enter it. Runs on the
/// entry tables with interrupts masked.
extern "C" fn early_entry(dtb: usize, kernel_phys: usize) -> ! {
    // The linker script and the entry code define these symbols; only
    // their addresses are used.
    let (image_start, image_end, stack, stack_top) = (
        &raw const __image_start as usize,
        &raw const __image_end as usize,
        &raw const boot_stack as usize,
        &raw const boot_stack_top as usize,
    );
    let image_len = image_end - image_start;
    let image_phys = |vaddr: usize| (kernel_phys + (vaddr - image_start)) as u64;

    // SAFETY: this is the only reference to the storage that ever writes,
    // and it is gone before anything reads the map.
    let regions = unsafe { &mut *MEMORY_MAP.0.get() };
    let mut info = BootInfo {
        magic: BOOT_MAGIC,
        version: BOOT_VERSION,
        phys_map_base: PHYS_MAP_BASE,
        phys_map_len: 0,
        memory_map: image_phys(regions.as_ptr() as usize),
        memory_map_count: 0,
        kernel_virt_base: image_start as u64,
        kernel_phys_base: kernel_phys as u64,
        kernel_len: image_len as u64,
        rsdp: 0,
        initrd: 0,
        initrd_len: 0,
        cmdline: 0,
        cmdline_len: 0,
        boot_stack: image_phys(stack),
        boot_stack_len: (stack_top - stack) as u64,
        dtb: 0,
        dtb_len: 0,
    };

    // SAFETY: the entry tables map all of RAM, and nothing writes to the
    // blob: its memory is marked as in use below.
    let blob = unsafe { device_tree_at(dtb) };
    if let Some((blob, tree)) = blob.and_then(|blob| Some((blob, Fdt::new(blob)?))) {
        // SAFETY: the entry tables map everything below the kernel as
        // device memory, and the tree comes from the boot loader.
        unsafe { serial::discover(&tree) };
        info.dtb = dtb as u64;
        info.dtb_len = blob.len() as u64;

        let mut loaded = [
            (kernel_phys as u64, image_len as u64),
            (dtb as u64, blob.len() as u64),
            (0, 0),
        ];
        if let Some(chosen) = tree.find("/chosen") {
            if let Some(arguments) = chosen.string("bootargs") {
                // The string lies inside the blob; say where in physical
                // terms.
                let offset = arguments.as_ptr() as usize - blob.as_ptr() as usize;
                info.cmdline = (dtb + offset) as u64;
                info.cmdline_len = arguments.len() as u64;
            }
            let start = address_property(&chosen, "linux,initrd-start");
            let end = address_property(&chosen, "linux,initrd-end");
            if let (Some(start), Some(end)) = (start, end)
                && start < end
            {
                info.initrd = start;
                info.initrd_len = end - start;
                loaded[2] = (start, end - start);
            }
        }
        if let Some(count) = fdt::memory_map(&tree, &loaded, regions) {
            info.memory_map_count = count as u64;
        }
        super::EMULATED.store(
            tree.root()
                .is_some_and(|root| root.is_compatible("linux,dummy-virt")),
            Ordering::Relaxed,
        );
    }

    let regions = &regions[..info.memory_map_count as usize];
    let top = regions
        .iter()
        .filter(|region| region.kind == MemoryKind::USABLE || region.kind == MemoryKind::LOADER)
        .map(|region| region.end())
        .max();
    let Some(top) = top else {
        // Without a memory map there is nothing to run on. Say so, if
        // there is a console to say it on.
        crate::console::emergency_print(format_args!(
            "kestrel: the boot loader passed no usable device tree; stopping\n"
        ));
        super::halt_loop()
    };
    info.phys_map_len = (align_up(top as usize, GIB) as u64).min(ENTRY_MAP_LEN);

    crate::boot::rust_entry(&raw const info)
}

/// Bring up what the rest of the core needs from the machine, once memory
/// management works: CPU features and the interrupt controller.
pub(crate) fn init_platform() {
    cpu::enable_protections();
    fpu::init_cpu();
    intc::init_boot();
    let hardware_id = intc::init_cpu();
    let irq = IrqGuard::new();
    crate::cpu::local(&irq)
        .hw_id
        .store(hardware_id, Ordering::Release);
    let model = crate::boot::device_tree()
        .and_then(|tree| tree.root())
        .and_then(|root| root.string("model").or(root.string("compatible")))
        .unwrap_or("unknown machine");
    crate::info!(
        "{}: {} CPUs, boot CPU has affinity {:#x}",
        model,
        platform_cpu_count(),
        hardware_id
    );
}

/// Number of CPUs the device tree lists as usable.
pub(crate) fn platform_cpu_count() -> usize {
    crate::boot::device_tree()
        .and_then(|tree| tree.find("/cpus"))
        .map(|cpus| {
            cpus.children()
                .filter(|node| node.string("device_type") == Some("cpu") && node.is_enabled())
                .count()
        })
        .unwrap_or(0)
        .max(1)
}
