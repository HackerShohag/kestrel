// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Floating-point and vector register state of user programs.
//!
//! Kernel code is built without floating-point or vector instructions, so
//! these registers only ever hold user state. A task's state is restored
//! before the task enters user mode and saved when the task is switched out
//! while its state is in the registers.

use alloc::boxed::Box;
use core::arch::asm;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, Ordering};

use super::regs;
use crate::sync::Once;

/// Bytes reserved for one saved state: x87, SSE and AVX need 832.
const AREA_SIZE: usize = 1024;

const XCR0_X87: u64 = 1 << 0;
const XCR0_SSE: u64 = 1 << 1;
const XCR0_AVX: u64 = 1 << 2;
/// Default SSE control word: all exceptions masked, round to nearest.
const MXCSR_DEFAULT: u32 = 0x1F80;

/// Saved floating-point and vector registers of one task.
#[repr(C, align(64))]
pub(crate) struct FpuState(UnsafeCell<[u8; AREA_SIZE]>);

// SAFETY: the contents are only read and written by the save and restore
// instructions, on the CPU that is running or switching out the owning task
// (see `save` and `restore`), never by two CPUs at once.
unsafe impl Sync for FpuState {}

/// Whether the CPUs save state with XSAVE (otherwise FXSAVE).
static XSAVE: AtomicBool = AtomicBool::new(false);
/// The state of a program that has not touched the registers yet.
static CLEAN: Once<Box<FpuState>> = Once::new();

impl FpuState {
    /// A copy of the clean initial state.
    pub(crate) fn new() -> Box<FpuState> {
        let clean = CLEAN.get().expect("the FPU is initialised during boot");
        // SAFETY: the clean state is written once during boot, before any
        // task exists, and only read afterwards.
        Box::new(FpuState(UnsafeCell::new(unsafe { *clean.0.get() })))
    }
}

/// Enable the floating-point and vector extensions on the calling CPU.
pub(crate) fn init_cpu() {
    let features = regs::cpuid(1, 0);
    let xsave = features.ecx & (1 << 26) != 0;
    let avx = features.ecx & (1 << 28) != 0;

    let cr0 = (regs::read_cr0() | regs::CR0_MONITOR_COPROCESSOR | regs::CR0_NUMERIC_ERROR)
        & !(regs::CR0_EMULATION | regs::CR0_TASK_SWITCHED);
    let mut cr4 = regs::read_cr4() | regs::CR4_OSFXSR | regs::CR4_OSXMMEXCPT;
    if xsave {
        cr4 |= regs::CR4_OSXSAVE;
    }
    let mxcsr = MXCSR_DEFAULT;
    // SAFETY: every x86-64 CPU has an FPU and SSE; XSAVE and AVX are only
    // enabled when CPUID reports them. The kernel itself uses none of these
    // registers, so enabling them changes nothing for kernel code.
    unsafe {
        regs::write_cr0(cr0);
        regs::write_cr4(cr4);
        if xsave {
            regs::xsetbv0(XCR0_X87 | XCR0_SSE | if avx { XCR0_AVX } else { 0 });
        }
        asm!("fninit", "ldmxcsr [{mxcsr}]", mxcsr = in(reg) &raw const mxcsr, options(nostack));
    }
    if xsave {
        // Size of the save area for the features just enabled.
        let size = regs::cpuid(0xD, 0).ebx as usize;
        assert!(size <= AREA_SIZE, "the XSAVE area needs {size} bytes");
    }
    XSAVE.store(xsave, Ordering::Relaxed);

    CLEAN.call_once(|| {
        let clean = Box::new(FpuState(UnsafeCell::new([0; AREA_SIZE])));
        // SAFETY: the registers were just reset and the area is exclusively
        // owned here.
        unsafe { save(&clean) };
        clean
    });
}

/// Store the CPU's floating-point and vector registers into `state`.
///
/// # Safety
/// No other CPU may be saving to or restoring from `state`.
pub(crate) unsafe fn save(state: &FpuState) {
    let area = state.0.get();
    // SAFETY: the area is 64-byte aligned and large enough (checked in
    // `init_cpu`); the caller guarantees exclusive use.
    unsafe {
        if XSAVE.load(Ordering::Relaxed) {
            asm!("xsave64 [{}]", in(reg) area, in("eax") u32::MAX, in("edx") u32::MAX, options(nostack));
        } else {
            asm!("fxsave64 [{}]", in(reg) area, options(nostack));
        }
    }
}

/// Load the CPU's floating-point and vector registers from `state`.
///
/// # Safety
/// `state` must have been written by [`save`] (directly or by copying the
/// clean state), and no other CPU may be using it.
pub(crate) unsafe fn restore(state: &FpuState) {
    let area = state.0.get();
    // SAFETY: as for `save`; a state produced by the save instruction is
    // always accepted by the matching restore instruction.
    unsafe {
        if XSAVE.load(Ordering::Relaxed) {
            asm!("xrstor64 [{}]", in(reg) area, in("eax") u32::MAX, in("edx") u32::MAX, options(nostack));
        } else {
            asm!("fxrstor64 [{}]", in(reg) area, options(nostack));
        }
    }
}
