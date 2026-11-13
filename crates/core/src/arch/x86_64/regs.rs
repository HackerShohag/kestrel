//! Control registers.

use core::arch::asm;

pub(crate) const CR0_WRITE_PROTECT: usize = 1 << 16;
pub(crate) const CR4_GLOBAL_PAGES: usize = 1 << 7;

pub(crate) fn read_cr0() -> usize {
    let value: usize;
    // SAFETY: reading a control register has no side effect.
    unsafe { asm!("mov {}, cr0", out(reg) value, options(nomem, nostack, preserves_flags)) }
    value
}

/// # Safety
/// The new value must keep the kernel's execution environment valid.
pub(crate) unsafe fn write_cr0(value: usize) {
    // SAFETY: the caller vouches for the value.
    unsafe { asm!("mov cr0, {}", in(reg) value, options(nomem, nostack, preserves_flags)) }
}

/// The faulting address of the most recent page fault.
pub(crate) fn read_cr2() -> usize {
    let value: usize;
    // SAFETY: reading a control register has no side effect.
    unsafe { asm!("mov {}, cr2", out(reg) value, options(nomem, nostack, preserves_flags)) }
    value
}

/// # Safety
/// `root` must be the physical address of a top-level page table that maps
/// everything the kernel is using at the addresses it is using it.
pub(crate) unsafe fn write_cr3(root: usize) {
    // SAFETY: the caller vouches for the page table.
    unsafe { asm!("mov cr3, {}", in(reg) root, options(nostack, preserves_flags)) }
}

pub(crate) fn read_cr4() -> usize {
    let value: usize;
    // SAFETY: reading a control register has no side effect.
    unsafe { asm!("mov {}, cr4", out(reg) value, options(nomem, nostack, preserves_flags)) }
    value
}

/// # Safety
/// The new value must keep the kernel's execution environment valid.
pub(crate) unsafe fn write_cr4(value: usize) {
    // SAFETY: the caller vouches for the value.
    unsafe { asm!("mov cr4, {}", in(reg) value, options(nomem, nostack, preserves_flags)) }
}
