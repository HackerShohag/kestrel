//! x86-64 support.

use core::arch::asm;

pub(crate) mod gdt;
pub(crate) mod idt;
pub(crate) mod io;
pub(crate) mod regs;
pub(crate) mod serial;
pub mod trap;

/// Set up the descriptor tables and trap entry of the boot CPU.
pub(crate) fn init_bsp() {
    gdt::init_bsp();
    idt::init();
}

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
