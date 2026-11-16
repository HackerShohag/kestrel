// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Interrupt descriptor table. One table is shared by every CPU.

use core::arch::asm;
use core::cell::UnsafeCell;

use super::gdt;

const VECTORS: usize = 256;

#[repr(C)]
#[derive(Clone, Copy)]
struct Gate {
    offset_low: u16,
    selector: u16,
    ist: u8,
    attributes: u8,
    offset_mid: u16,
    offset_high: u32,
    reserved: u32,
}

impl Gate {
    const EMPTY: Self = Self {
        offset_low: 0,
        selector: 0,
        ist: 0,
        attributes: 0,
        offset_mid: 0,
        offset_high: 0,
        reserved: 0,
    };

    /// A present ring-0 interrupt gate: interrupts are masked on entry.
    fn interrupt(handler: usize, ist: u8) -> Self {
        Self {
            offset_low: handler as u16,
            selector: gdt::KERNEL_CODE,
            ist,
            attributes: 0x8E,
            offset_mid: (handler >> 16) as u16,
            offset_high: (handler >> 32) as u32,
            reserved: 0,
        }
    }
}

struct Table(UnsafeCell<[Gate; VECTORS]>);

// SAFETY: written only by `init`, once, on the boot CPU before interrupts
// are possible and before any other CPU runs; read only by CPUs afterwards.
unsafe impl Sync for Table {}

static IDT: Table = Table(UnsafeCell::new([Gate::EMPTY; VECTORS]));

unsafe extern "C" {
    /// Addresses of the per-vector entry stubs, defined in `trap.rs`.
    static trap_stub_table: [usize; VECTORS];
}

#[repr(C, packed)]
struct DescriptorPointer {
    limit: u16,
    base: u64,
}

/// Fill the table. Runs once, on the boot CPU, before anything can trap.
pub(crate) fn init() {
    // SAFETY: single-threaded boot (see `Table`); this is the only reference.
    let table = unsafe { &mut *IDT.0.get() };
    // SAFETY: the assembly in `trap.rs` defines the symbol as 256 addresses
    // in read-only data.
    let stubs = unsafe { &trap_stub_table };

    for (vector, gate) in table.iter_mut().enumerate() {
        // Faults that can strike with a broken stack get known-good stacks.
        let ist = match vector {
            2 => gdt::IST_NMI,
            8 => gdt::IST_DOUBLE_FAULT,
            18 => gdt::IST_MACHINE_CHECK,
            _ => 0,
        };
        *gate = Gate::interrupt(stubs[vector], ist);
    }
}

/// Load the table on the calling CPU.
pub(crate) fn load() {
    let pointer = DescriptorPointer {
        limit: (VECTORS * size_of::<Gate>() - 1) as u16,
        base: IDT.0.get() as u64,
    };
    // SAFETY: the table is a static that `init` filled before any CPU loads
    // it, and every gate points at an entry stub that saves state and calls
    // the Rust dispatcher.
    unsafe {
        asm!("lidt [{}]", in(reg) &raw const pointer, options(readonly, nostack, preserves_flags))
    }
}
