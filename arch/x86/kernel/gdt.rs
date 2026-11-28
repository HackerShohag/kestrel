// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Global descriptor table and task state segment. Each CPU has its own pair
//! because the TSS descriptor differs.
//!
//! Selector layout (the order of the user segments is what `SYSRET` needs):
//!
//! | selector | segment      |
//! |----------|--------------|
//! | `0x08`   | kernel code  |
//! | `0x10`   | kernel data  |
//! | `0x18`   | user data    |
//! | `0x20`   | user code    |
//! | `0x28`   | TSS (2 slots)|

use core::arch::asm;
use core::cell::UnsafeCell;

use crate::mm::{frame, phys_to_virt};

pub(crate) const KERNEL_CODE: u16 = 0x08;
pub(crate) const KERNEL_DATA: u16 = 0x10;
pub(crate) const USER_DATA: u16 = 0x18;
pub(crate) const USER_CODE: u16 = 0x20;
const TSS: u16 = 0x28;

/// Interrupt-stack-table slot (1-based) used by double faults.
pub(crate) const IST_DOUBLE_FAULT: u8 = 1;
/// Interrupt-stack-table slot used by non-maskable interrupts.
pub(crate) const IST_NMI: u8 = 2;
/// Interrupt-stack-table slot used by machine checks.
pub(crate) const IST_MACHINE_CHECK: u8 = 3;

const IST_STACKS: usize = 3;
/// Bytes kept above the top of each fatal-exception stack: the first word
/// holds the CPU's per-CPU area, for the handlers that cannot trust `GS`
/// (see `trap.rs`). 16 keeps the top aligned.
pub(crate) const IST_RESERVE: usize = 16;
const IST_STACK_ORDER: usize = 2;
const IST_STACK_SIZE: usize = 4096 << IST_STACK_ORDER;
const GDT_ENTRIES: usize = 7;
const TSS_BYTES: usize = 104;

/// Byte offset of `RSP0`, the stack loaded on a trap from user mode, inside
/// [`CpuTables`].
pub(crate) const TSS_RSP0_OFFSET: usize = 4;

/// The 104-byte TSS as 32-bit words. Its 64-bit fields sit at offsets that
/// are 4 but not 8 modulo 8, so they are stored as two words each.
#[repr(C, align(16))]
struct Tss([u32; TSS_BYTES / 4]);

impl Tss {
    const fn new() -> Self {
        let mut words = [0u32; TSS_BYTES / 4];
        // I/O permission bitmap offset = size of the TSS: no bitmap.
        words[25] = (TSS_BYTES as u32) << 16;
        Self(words)
    }

    /// Set interrupt stack `slot` (1..=7) to the stack ending at `top`.
    fn set_ist(&mut self, slot: u8, top: u64) {
        let word = 9 + 2 * (slot as usize - 1);
        self.0[word] = top as u32;
        self.0[word + 1] = (top >> 32) as u32;
    }
}

/// One CPU's TSS and GDT. The TSS comes first so that `RSP0` has a fixed
/// offset from the start.
#[repr(C, align(16))]
pub(crate) struct CpuTables {
    tss: Tss,
    gdt: [u64; GDT_ENTRIES],
}

impl CpuTables {
    pub(crate) const fn new() -> Self {
        Self {
            tss: Tss::new(),
            gdt: [0; GDT_ENTRIES],
        }
    }

    /// Fill the tables, install them on the calling CPU and reload every
    /// segment register. FS and GS are loaded with the null selector, which
    /// clears their bases.
    ///
    /// # Safety
    /// `tables` must point to tables that live forever, are not moved, and
    /// are used by no other CPU. `ist_tops` must be the tops of three stacks
    /// reserved for this CPU's fatal exceptions, each with `IST_RESERVE`
    /// bytes above it, where `cpu` (the CPU's per-CPU area) is written.
    pub(crate) unsafe fn load(tables: *mut CpuTables, ist_tops: [usize; IST_STACKS], cpu: u64) {
        // SAFETY: per the contract this CPU has exclusive use of the tables.
        let tables = unsafe { &mut *tables };
        for (slot, top) in [IST_DOUBLE_FAULT, IST_NMI, IST_MACHINE_CHECK]
            .into_iter()
            .zip(ist_tops)
        {
            tables.tss.set_ist(slot, top as u64);
            // SAFETY: the reserve above the top belongs to this CPU's stack
            // (contract), aligned and unused by anything else.
            unsafe { (top as *mut u64).write(cpu) };
        }

        let tss_base = &raw const tables.tss as u64;
        let tss_low = (TSS_BYTES as u64 - 1)
            | ((tss_base & 0xFF_FFFF) << 16)
            | (0x89 << 40) // present, 64-bit available TSS
            | (((tss_base >> 24) & 0xFF) << 56);
        tables.gdt = [
            0,
            0x00AF_9A00_0000_FFFF, // kernel code: long mode, ring 0
            0x00CF_9200_0000_FFFF, // kernel data
            0x00CF_F200_0000_FFFF, // user data
            0x00AF_FA00_0000_FFFF, // user code: long mode, ring 3
            tss_low,
            tss_base >> 32,
        ];

        let pointer = DescriptorPointer {
            limit: (GDT_ENTRIES * 8 - 1) as u16,
            base: tables.gdt.as_ptr() as u64,
        };

        // SAFETY: the tables live forever (contract), so they stay valid for
        // as long as the CPU uses them. The new code and data segments
        // describe the same flat address space as the old ones, so execution
        // continues unchanged after the far return.
        unsafe {
            asm!(
                "lgdt [{pointer}]",
                "push {code}",
                "lea {scratch}, [rip + 2f]",
                "push {scratch}",
                "retfq",
                "2:",
                "mov ds, {data:x}",
                "mov es, {data:x}",
                "mov ss, {data:x}",
                "xor {scratch:e}, {scratch:e}",
                "mov fs, {scratch:x}",
                "mov gs, {scratch:x}",
                "ltr {tss:x}",
                pointer = in(reg) &raw const pointer,
                code = in(reg) KERNEL_CODE as u64,
                data = in(reg) KERNEL_DATA as u64,
                tss = in(reg) TSS as u64,
                scratch = out(reg) _,
            );
        }
    }
}

#[repr(C, packed)]
struct DescriptorPointer {
    limit: u16,
    base: u64,
}

#[repr(C, align(16))]
struct IstStack([u8; IST_STACK_SIZE]);

struct BootStacks(UnsafeCell<[IstStack; IST_STACKS]>);

// SAFETY: Rust code never reads or writes the stacks; only the boot CPU uses
// them, as stacks for its fatal exception handlers.
unsafe impl Sync for BootStacks {}

static BSP_IST_STACKS: BootStacks = BootStacks(UnsafeCell::new([
    IstStack([0; IST_STACK_SIZE]),
    IstStack([0; IST_STACK_SIZE]),
    IstStack([0; IST_STACK_SIZE]),
]));

/// Tops of the boot CPU's fatal-exception stacks, which exist before the
/// frame pool does.
pub(crate) fn bsp_ist_tops() -> [usize; IST_STACKS] {
    let base = BSP_IST_STACKS.0.get() as usize;
    core::array::from_fn(|index| base + (index + 1) * IST_STACK_SIZE - IST_RESERVE)
}

/// Allocate fatal-exception stacks for another CPU. They are never freed.
pub(crate) fn alloc_ist_tops() -> Option<[usize; IST_STACKS]> {
    let mut tops = [0; IST_STACKS];
    for top in &mut tops {
        *top = phys_to_virt(frame::alloc(IST_STACK_ORDER)?) + IST_STACK_SIZE - IST_RESERVE;
    }
    Some(tops)
}
