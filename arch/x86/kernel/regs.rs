// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Control registers.

use core::arch::asm;

pub(crate) const CR0_WRITE_PROTECT: usize = 1 << 16;
pub(crate) const CR0_ALIGNMENT_MASK: usize = 1 << 18;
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

/// Physical address of the active top-level page table, with PCIDs on its
/// tag in the low 12 bits.
pub(crate) fn read_cr3() -> usize {
    let value: usize;
    // SAFETY: reading a control register has no side effect.
    unsafe { asm!("mov {}, cr3", out(reg) value, options(nomem, nostack, preserves_flags)) }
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

pub(crate) const CR0_MONITOR_COPROCESSOR: usize = 1 << 1;
pub(crate) const CR0_EMULATION: usize = 1 << 2;
pub(crate) const CR0_TASK_SWITCHED: usize = 1 << 3;
pub(crate) const CR0_NUMERIC_ERROR: usize = 1 << 5;

pub(crate) const CR4_OSFXSR: usize = 1 << 9;
pub(crate) const CR4_OSXMMEXCPT: usize = 1 << 10;
pub(crate) const CR4_UMIP: usize = 1 << 11;
pub(crate) const CR4_FSGSBASE: usize = 1 << 16;
pub(crate) const CR4_PCIDE: usize = 1 << 17;
pub(crate) const CR4_OSXSAVE: usize = 1 << 18;
pub(crate) const CR4_SMEP: usize = 1 << 20;
pub(crate) const CR4_SMAP: usize = 1 << 21;
pub(crate) const CR4_CET: usize = 1 << 23;
pub(crate) const CR4_PKS: usize = 1 << 24;

pub(crate) const MSR_APIC_BASE: u32 = 0x1B;
/// Access rights of the protection keys of supervisor pages.
pub(crate) const MSR_PKRS: u32 = 0x6E1;
pub(crate) const MSR_X2APIC_BASE: u32 = 0x800;
pub(crate) const MSR_EFER: u32 = 0xC000_0080;
pub(crate) const MSR_STAR: u32 = 0xC000_0081;
pub(crate) const MSR_LSTAR: u32 = 0xC000_0082;
pub(crate) const MSR_SFMASK: u32 = 0xC000_0084;
pub(crate) const MSR_FS_BASE: u32 = 0xC000_0100;
pub(crate) const MSR_GS_BASE: u32 = 0xC000_0101;
pub(crate) const MSR_KERNEL_GS_BASE: u32 = 0xC000_0102;

pub(crate) const EFER_SYSCALL: u64 = 1 << 0;

/// Read a model-specific register.
///
/// # Safety
/// The register must exist on this CPU; reading a missing one faults.
pub(crate) unsafe fn rdmsr(msr: u32) -> u64 {
    let (low, high): (u32, u32);
    // SAFETY: the caller vouches for the register.
    unsafe {
        asm!("rdmsr", in("ecx") msr, out("eax") low, out("edx") high,
             options(nomem, nostack, preserves_flags));
    }
    (high as u64) << 32 | low as u64
}

/// Write a model-specific register.
///
/// # Safety
/// The register must exist and the value must keep the kernel's execution
/// environment valid.
pub(crate) unsafe fn wrmsr(msr: u32, value: u64) {
    // SAFETY: the caller vouches for the register and the value.
    unsafe {
        asm!("wrmsr", in("ecx") msr, in("eax") value as u32, in("edx") (value >> 32) as u32,
             options(nomem, nostack, preserves_flags));
    }
}

/// The `FS` base, by `RDFSBASE`.
///
/// # Safety
/// `CR4.FSGSBASE` must be on.
pub(crate) unsafe fn read_fs_base() -> u64 {
    let value: u64;
    // SAFETY: the caller vouches that the instruction is enabled.
    unsafe { asm!("rdfsbase {}", out(reg) value, options(nomem, nostack, preserves_flags)) }
    value
}

/// Set the `FS` base, by `WRFSBASE`.
///
/// # Safety
/// `CR4.FSGSBASE` must be on and `value` canonical. The kernel does not use
/// `FS`.
pub(crate) unsafe fn write_fs_base(value: u64) {
    // SAFETY: the caller vouches for the instruction and the value.
    unsafe { asm!("wrfsbase {}", in(reg) value, options(nomem, nostack, preserves_flags)) }
}

/// The user's `GS` base, which in kernel mode waits in the "kernel GS
/// base" register for `swapgs`: swapped in, read, swapped back.
///
/// # Safety
/// `CR4.FSGSBASE` must be on and interrupts masked: between the two
/// `swapgs` `GS` is the user's. Only the exceptions that do not trust `GS`
/// (see `trap.rs`) can arrive there.
pub(crate) unsafe fn read_user_gs_base() -> u64 {
    let value: u64;
    // SAFETY: as the caller vouches; `GS` is the kernel's again after.
    unsafe {
        asm!("swapgs", "rdgsbase {}", "swapgs", out(reg) value, options(nomem, nostack, preserves_flags));
    }
    value
}

/// Set the user's `GS` base, as [`read_user_gs_base`] reads it.
///
/// # Safety
/// As for [`read_user_gs_base`], and `value` canonical.
pub(crate) unsafe fn write_user_gs_base(value: u64) {
    // SAFETY: as the caller vouches; `GS` is the kernel's again after.
    unsafe {
        asm!("swapgs", "wrgsbase {}", "swapgs", in(reg) value, options(nomem, nostack, preserves_flags));
    }
}

/// The time-stamp counter.
pub(crate) fn rdtsc() -> u64 {
    let (low, high): (u32, u32);
    // SAFETY: RDTSC only reads a counter.
    unsafe {
        asm!("rdtsc", out("eax") low, out("edx") high, options(nomem, nostack, preserves_flags))
    }
    (high as u64) << 32 | low as u64
}

/// Registers returned by CPUID.
#[derive(Clone, Copy)]
pub(crate) struct Cpuid {
    pub(crate) eax: u32,
    pub(crate) ebx: u32,
    pub(crate) ecx: u32,
}

/// Run CPUID for `leaf` and `subleaf`.
pub(crate) fn cpuid(leaf: u32, subleaf: u32) -> Cpuid {
    let (eax, ebx, ecx): (u32, u64, u32);
    // SAFETY: CPUID exists on every x86-64 CPU and only writes the four
    // registers (EDX is not needed and discarded). RBX is reserved by the compiler, so it is swapped around
    // the instruction by hand.
    unsafe {
        asm!(
            "xchg {scratch}, rbx",
            "cpuid",
            "xchg {scratch}, rbx",
            scratch = inout(reg) 0u64 => ebx,
            inout("eax") leaf => eax,
            inout("ecx") subleaf => ecx,
            out("edx") _,
            options(nomem, nostack, preserves_flags),
        );
    }
    Cpuid {
        eax,
        ebx: ebx as u32,
        ecx,
    }
}

/// Highest basic CPUID leaf.
pub(crate) fn cpuid_max() -> u32 {
    cpuid(0, 0).eax
}

/// Write extended control register 0.
///
/// # Safety
/// `CR4.OSXSAVE` must be set and `value` must be a feature set the CPU
/// supports.
pub(crate) unsafe fn xsetbv0(value: u64) {
    // SAFETY: the caller vouches for the value.
    unsafe {
        asm!("xsetbv", in("ecx") 0u32, in("eax") value as u32, in("edx") (value >> 32) as u32,
             options(nomem, nostack, preserves_flags));
    }
}
