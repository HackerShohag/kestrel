//! x86-64 support.

use core::arch::asm;

pub(crate) mod apic;
pub(crate) mod context;
pub(crate) mod gdt;
pub(crate) mod idt;
pub(crate) mod io;
pub(crate) mod ioapic;
pub(crate) mod regs;
pub(crate) mod serial;
pub(crate) mod smp;
pub(crate) mod timer;
pub mod trap;

/// Stop this CPU for good.
pub fn halt_loop() -> ! {
    loop {
        // SAFETY: masking interrupts and halting touches no memory.
        unsafe { asm!("cli", "hlt", options(nomem, nostack)) }
    }
}

/// Raise a breakpoint exception. The trap handler counts it and returns.
pub fn breakpoint() {
    // SAFETY: vector 3 is handled by `trap::trap_dispatch`, which returns to
    // the instruction after `int3` with all registers restored.
    unsafe { asm!("int3", options(nomem, nostack)) }
}
