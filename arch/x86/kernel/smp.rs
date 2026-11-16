// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Starting the application processors.
//!
//! A processor woken by a STARTUP interrupt begins in real mode at a page
//! below 1 MiB. The trampoline below takes it to long mode on temporary page
//! tables and calls [`ap_entry`] on a kernel stack. The trampoline is
//! assembled for a fixed address, [`TRAMPOLINE`], and copied there.
//!
//! Low physical pages used (the frame pool never hands out memory below
//! 1 MiB): the trampoline, and three page-table pages that map the first
//! 2 MiB onto itself and share the kernel half of the address space. The
//! tables must be below 4 GiB because 32-bit code loads their address.

use core::arch::global_asm;
use core::sync::atomic::Ordering;
use core::time::Duration;

use kestrel_bootinfo::MemoryKind;

use super::{apic, regs};
use crate::cpu::{self, CpuLocal};
use crate::mm::kspace;
use crate::mm::{PAGE_SIZE, phys_to_virt};
use crate::{acpi, boot, task, time};

const TRAMPOLINE: usize = 0x8000;
const TEMP_PML4: usize = 0x9000;
const TEMP_PDPT: usize = 0xA000;
const TEMP_PD: usize = 0xB000;
const LOW_END: usize = 0xC000;

// In order: real mode (load a GDT, enable protection), 32-bit mode (enable
// PAE, load the temporary tables, set EFER.LME, NXE and SCE, enable paging
// and write protection), 64-bit mode (load the stack, call the entry
// function with its argument). Addresses are written as offsets from the
// start plus the fixed load address. GDT: 0x08 32-bit code, 0x10 data,
// 0x18 64-bit code. The four data slots at the end are filled in by
// `start_cpu` before each processor is started.
global_asm!(
    r#"
.section .rodata.ap_trampoline, "a"
.balign 16
.global ap_trampoline_start
ap_trampoline_start:
.code16
    cli
    cld
    xorw %ax, %ax
    movw %ax, %ds
    lgdtl ap_trampoline_gdt_pointer - ap_trampoline_start + {base}
    movl %cr0, %eax
    orl $1, %eax
    movl %eax, %cr0
    ljmpl $0x08, $(ap_trampoline_32 - ap_trampoline_start + {base})
.code32
ap_trampoline_32:
    movw $0x10, %ax
    movw %ax, %ds
    movw %ax, %es
    movw %ax, %ss
    movl %cr4, %eax
    orl $0x20, %eax
    movl %eax, %cr4
    movl ap_trampoline_cr3 - ap_trampoline_start + {base}, %eax
    movl %eax, %cr3
    movl $0xC0000080, %ecx
    rdmsr
    orl $0x901, %eax
    wrmsr
    movl %cr0, %eax
    orl $0x80010000, %eax
    movl %eax, %cr0
    ljmpl $0x18, $(ap_trampoline_64 - ap_trampoline_start + {base})
.code64
ap_trampoline_64:
    movq ap_trampoline_stack - ap_trampoline_start + {base}, %rsp
    movq ap_trampoline_arg - ap_trampoline_start + {base}, %rdi
    movq ap_trampoline_entry - ap_trampoline_start + {base}, %rax
    xorl %ebp, %ebp
    callq *%rax
    ud2
.balign 8
ap_trampoline_gdt:
    .quad 0
    .quad 0x00CF9A000000FFFF
    .quad 0x00CF92000000FFFF
    .quad 0x00AF9A000000FFFF
ap_trampoline_gdt_pointer:
    .word 31
    .long ap_trampoline_gdt - ap_trampoline_start + {base}
.balign 8
.global ap_trampoline_cr3
ap_trampoline_cr3:
    .quad 0
.global ap_trampoline_stack
ap_trampoline_stack:
    .quad 0
.global ap_trampoline_arg
ap_trampoline_arg:
    .quad 0
.global ap_trampoline_entry
ap_trampoline_entry:
    .quad 0
.global ap_trampoline_end
ap_trampoline_end:
.text
"#,
    base = const TRAMPOLINE,
    options(att_syntax),
);

unsafe extern "C" {
    static ap_trampoline_start: u8;
    static ap_trampoline_end: u8;
    static ap_trampoline_cr3: u8;
    static ap_trampoline_stack: u8;
    static ap_trampoline_arg: u8;
    static ap_trampoline_entry: u8;
}

/// Offset of a trampoline symbol from the trampoline's start.
fn offset_of(symbol: &'static u8) -> usize {
    symbol as *const u8 as usize - &raw const ap_trampoline_start as usize
}

/// Write a 64-bit value into the copy of the trampoline in low memory.
///
/// # Safety
/// The low pages must be reserved for the trampoline (see [`prepare`]) and
/// no processor may be executing it.
unsafe fn write_slot(symbol: &'static u8, value: u64) {
    let address = phys_to_virt(TRAMPOLINE + offset_of(symbol)) as *mut u64;
    // SAFETY: the slot lies inside the trampoline copy, which the caller
    // owns; it is 8-byte aligned by the assembly.
    unsafe { address.write_volatile(value) }
}

/// Copy the trampoline to low memory and build its page tables. Returns
/// `false` if the low pages are not free to use.
fn prepare() -> bool {
    let usable = boot::memory_regions().iter().any(|region| {
        region.kind == MemoryKind::USABLE
            && region.start as usize <= TRAMPOLINE
            && region.end() as usize >= LOW_END
    });
    if !usable {
        return false;
    }

    // SAFETY: the symbols delimit the trampoline in the kernel's read-only
    // data. The destination pages are usable RAM that the frame pool never
    // manages (it skips everything below 1 MiB), are mapped by the direct
    // map, and nothing else uses them. The kernel root table is live and is
    // only read, entry by entry.
    unsafe {
        let start = &raw const ap_trampoline_start;
        let len = &raw const ap_trampoline_end as usize - start as usize;
        assert!(len <= PAGE_SIZE, "the trampoline must fit in one page");
        core::ptr::copy_nonoverlapping(start, phys_to_virt(TRAMPOLINE) as *mut u8, len);

        const PRESENT_WRITABLE: u64 = 0b11;
        const HUGE: u64 = 1 << 7;
        let pml4 = phys_to_virt(TEMP_PML4) as *mut u64;
        let pdpt = phys_to_virt(TEMP_PDPT) as *mut u64;
        let pd = phys_to_virt(TEMP_PD) as *mut u64;
        for table in [pml4, pdpt, pd] {
            table.write_bytes(0, 512);
        }
        pml4.write(TEMP_PDPT as u64 | PRESENT_WRITABLE);
        pdpt.write(TEMP_PD as u64 | PRESENT_WRITABLE);
        pd.write(PRESENT_WRITABLE | HUGE);
        let kernel_root = phys_to_virt(kspace::root()) as *const u64;
        for slot in 256..512 {
            pml4.add(slot).write(kernel_root.add(slot).read_volatile());
        }

        write_slot(&ap_trampoline_cr3, TEMP_PML4 as u64);
        write_slot(&ap_trampoline_entry, ap_entry as *const () as u64);
    }
    true
}

fn spin_for(duration: Duration) {
    let start = time::now();
    while time::now() - start < duration {
        core::hint::spin_loop();
    }
}

/// Start one processor and wait until it reports in.
fn start_cpu(apic_id: u32) -> bool {
    let Some(cpu) = cpu::allocate() else {
        return false;
    };
    cpu.hw_id.store(apic_id as u64, Ordering::Release);
    // The processor starts on the stack of its idle task.
    let Some(stack_top) = task::prepare_idle(cpu) else {
        return false;
    };
    // SAFETY: `prepare` succeeded, so the low pages are ours, and processors
    // are started one at a time: the previous one has left the trampoline
    // (it reported online from Rust code) or never ran it.
    unsafe {
        write_slot(&ap_trampoline_stack, stack_top as u64);
        write_slot(&ap_trampoline_arg, core::ptr::from_ref(cpu) as u64);
    }

    apic::send_init(apic_id);
    spin_for(Duration::from_millis(10));
    for _ in 0..2 {
        apic::send_startup(apic_id, (TRAMPOLINE / PAGE_SIZE) as u8);
        spin_for(Duration::from_micros(200));
        if cpu.online.load(Ordering::Acquire) {
            break;
        }
    }

    let start = time::now();
    while !cpu.online.load(Ordering::Acquire) {
        if time::now() - start > Duration::from_secs(1) {
            return false;
        }
        core::hint::spin_loop();
    }
    true
}

/// Start every processor listed by the firmware other than the caller.
pub(crate) fn boot_secondaries() {
    let boot_apic_id = apic::id();
    let others = acpi::madt()
        .cpus
        .iter()
        .filter(|entry| entry.apic_id != boot_apic_id);
    if others.clone().next().is_none() {
        return;
    }
    if !prepare() {
        crate::warn!("low memory is not available for starting processors; running on one CPU");
        return;
    }
    for entry in others {
        if !start_cpu(entry.apic_id) {
            crate::warn!("processor with APIC id {} did not start", entry.apic_id);
        }
    }
}

/// First Rust code of an application processor. Runs on the stack and with
/// the argument that `start_cpu` put into the trampoline, on the temporary
/// page tables, with interrupts masked.
extern "sysv64" fn ap_entry(cpu: &'static CpuLocal) -> ! {
    // SAFETY: the kernel root maps the kernel image, the direct map and this
    // stack at the addresses in use, and the trampoline already enabled
    // no-execute support, which those tables rely on.
    unsafe { regs::write_cr3(kspace::root()) };
    super::cpu::enable_protections();
    // SAFETY: this is the processor `cpu` was allocated for, running once,
    // with interrupts masked.
    unsafe { cpu::init_ap(cpu) };
    super::fpu::init_cpu();

    let apic_id = apic::init_local();
    assert!(
        apic_id as u64 == cpu.hw_id.load(Ordering::Acquire),
        "processor started with an unexpected APIC id"
    );
    time::start_tick();
    cpu::mark_online(cpu);
    task::run_idle(cpu)
}
