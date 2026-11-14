// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! x86-64 support.

use core::arch::asm;

pub(crate) mod apic;
pub(crate) mod context;
pub(crate) mod fpu;
pub(crate) mod gdt;
pub(crate) mod idt;
pub(crate) mod io;
pub(crate) mod ioapic;
pub(crate) mod regs;
pub(crate) mod serial;
pub(crate) mod smp;
pub(crate) mod timer;
pub mod trap;
pub mod user;

/// Stop this CPU for good.
pub fn halt_loop() -> ! {
    loop {
        // SAFETY: masking interrupts and halting touches no memory.
        unsafe { asm!("cli", "hlt", options(nomem, nostack)) }
    }
}

/// Copy `len` bytes from `source` to `target` with one string instruction.
///
/// The copy is opaque to the compiler, which makes it the right tool for
/// memory that something outside the kernel (user code) may be changing at
/// the same time.
///
/// # Safety
/// `source` must be readable and `target` writable for `len` bytes, and the
/// ranges must not overlap.
pub(crate) unsafe fn copy_bytes(target: *mut u8, source: *const u8, len: usize) {
    // SAFETY: the caller vouches for both ranges; the direction flag is
    // clear in Rust code, so the copy runs upwards.
    unsafe {
        asm!("rep movsb", inout("rcx") len => _, inout("rdi") target => _, inout("rsi") source => _,
             options(nostack, preserves_flags));
    }
}

/// Drop the cached translation of the page at `vaddr` on this CPU.
pub(crate) fn flush_page(vaddr: usize) {
    // SAFETY: invalidating a translation only makes the CPU walk the page
    // tables again.
    unsafe { asm!("invlpg [{}]", in(reg) vaddr, options(nostack, preserves_flags)) }
}

/// Drop every cached translation of user pages on this CPU. Kernel pages
/// are mapped global and stay cached.
pub(crate) fn flush_all() {
    // SAFETY: reloading the same table root changes no mapping.
    unsafe { regs::write_cr3(regs::read_cr3()) }
}

/// Raise a breakpoint exception. The trap handler counts it and returns.
pub fn breakpoint() {
    // SAFETY: vector 3 is handled by `trap::trap_dispatch`, which returns to
    // the instruction after `int3` with all registers restored.
    unsafe { asm!("int3", options(nomem, nostack)) }
}
