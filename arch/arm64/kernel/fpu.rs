// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Floating-point and vector register state of user programs.
//!
//! Kernel code is built without floating-point or vector instructions, so
//! these registers only ever hold user state. A task's state is restored
//! before the task enters user mode and saved when the task is switched out
//! while its state is in the registers.

use alloc::boxed::Box;
use core::arch::global_asm;
use core::cell::UnsafeCell;

use super::regs;

/// The 32 vector registers, 16 bytes each, then the status and the control
/// register.
const AREA_SIZE: usize = 32 * 16 + 16;

/// Saved floating-point and vector registers of one task.
#[repr(C, align(16))]
pub(crate) struct FpuState(UnsafeCell<[u8; AREA_SIZE]>);

// SAFETY: the contents are only read and written by the save and restore
// routines, on the CPU that is running or switching out the owning task
// (see `save` and `restore`), never by two CPUs at once.
unsafe impl Sync for FpuState {}

impl FpuState {
    /// The state of a program that has not touched the registers yet: all
    /// registers zero, default rounding, no exception flags.
    pub(crate) fn new() -> Box<FpuState> {
        Box::new(FpuState(UnsafeCell::new([0; AREA_SIZE])))
    }
}

// The kernel is built for a target without floating point, so the
// assembler has to be told that these two routines may name the vector
// registers. The status and control registers (FPSR, FPCR) are named by
// their encodings.
global_asm!(
    r#"
.text
.arch_extension fp
.arch_extension simd
.global fpu_save_registers
fpu_save_registers:
    stp q0, q1, [x0, #0]
    stp q2, q3, [x0, #32]
    stp q4, q5, [x0, #64]
    stp q6, q7, [x0, #96]
    stp q8, q9, [x0, #128]
    stp q10, q11, [x0, #160]
    stp q12, q13, [x0, #192]
    stp q14, q15, [x0, #224]
    stp q16, q17, [x0, #256]
    stp q18, q19, [x0, #288]
    stp q20, q21, [x0, #320]
    stp q22, q23, [x0, #352]
    stp q24, q25, [x0, #384]
    stp q26, q27, [x0, #416]
    stp q28, q29, [x0, #448]
    stp q30, q31, [x0, #480]
    mrs x1, S3_3_C4_C4_1
    mrs x2, S3_3_C4_C4_0
    str x1, [x0, #512]
    str x2, [x0, #520]
    ret

.global fpu_restore_registers
fpu_restore_registers:
    ldp q0, q1, [x0, #0]
    ldp q2, q3, [x0, #32]
    ldp q4, q5, [x0, #64]
    ldp q6, q7, [x0, #96]
    ldp q8, q9, [x0, #128]
    ldp q10, q11, [x0, #160]
    ldp q12, q13, [x0, #192]
    ldp q14, q15, [x0, #224]
    ldp q16, q17, [x0, #256]
    ldp q18, q19, [x0, #288]
    ldp q20, q21, [x0, #320]
    ldp q22, q23, [x0, #352]
    ldp q24, q25, [x0, #384]
    ldp q26, q27, [x0, #416]
    ldp q28, q29, [x0, #448]
    ldp q30, q31, [x0, #480]
    ldr x1, [x0, #512]
    ldr x2, [x0, #520]
    msr S3_3_C4_C4_1, x1
    msr S3_3_C4_C4_0, x2
    ret
.arch_extension nosimd
.arch_extension nofp
"#
);

unsafe extern "C" {
    fn fpu_save_registers(area: *mut u8);
    fn fpu_restore_registers(area: *const u8);
}

/// Let user programs (and the two routines above) use the floating-point
/// and vector registers on the calling CPU.
pub(crate) fn init_cpu() {
    /// No trapping of floating-point use, in kernel or user mode.
    const CPACR_FPEN: u64 = 0b11 << 20;
    // SAFETY: every ARMv8-A CPU the kernel runs on has these registers.
    // The kernel itself uses none of them, so enabling them changes
    // nothing for kernel code.
    unsafe { regs::write_cpacr_el1(regs::read_cpacr_el1() | CPACR_FPEN) };
    regs::isb();
}

/// Store the CPU's floating-point and vector registers into `state`.
///
/// # Safety
/// No other CPU may be saving to or restoring from `state`.
pub(crate) unsafe fn save(state: &FpuState) {
    // SAFETY: the area is large enough and 16-byte aligned; the caller
    // guarantees exclusive use.
    unsafe { fpu_save_registers(state.0.get().cast()) }
}

/// Load the CPU's floating-point and vector registers from `state`.
///
/// # Safety
/// No other CPU may be using `state`.
pub(crate) unsafe fn restore(state: &FpuState) {
    // SAFETY: as for `save`. Every bit pattern is a valid register value;
    // reserved bits of the control register read as zero whatever is
    // written.
    unsafe { fpu_restore_registers(state.0.get().cast()) }
}
