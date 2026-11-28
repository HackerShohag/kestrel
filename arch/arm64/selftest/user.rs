// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The user test program for AArch64 and how to read its registers.
//!
//! The user program is machine code assembled from this source. The
//! offsets of its labels are the constants below.
//!
//! ```text
//! start:      mov x8, #1
//!             mov x0, #0x1234
//!             mov x1, #0x5678
//!             svc #0
//!             mov x1, x0
//!             mov x8, #2
//!             svc #0
//!             movz x1, #0x7788
//!             movk x1, #0x5566, lsl #16
//!             movk x1, #0x3344, lsl #32
//!             movk x1, #0x1122, lsl #48
//!             stp x1, x1, [sp, #-16]!
//!             mov x1, xzr
//!             ldp x2, x1, [sp], #16
//!             mov x8, #3
//!             svc #0
//!             fmov d0, x1
//!             movi d1, #0
//!             add d1, d1, d0
//!             fmov x1, d1
//!             mov x8, #4
//!             svc #0
//!             mov x2, #0x7000000
//! fault:      ldr x3, [x2]
//! privileged: mrs x4, ttbr0_el1
//!             mov x8, #5
//!             svc #0
//! spin:       b spin
//!             .balign 16
//! fpu_start:  fmov d0, x1
//! fpu_spin:   b fpu_spin
//! fpu_report: fmov x1, d0
//!             mov x8, #6
//!             svc #0
//!             b .
//!             .balign 16
//! touch:      mov x2, #0x7000000
//! touch_loop: ldr x3, [x2]
//!             b touch_loop
//! ```

use alloc::string::String;

use kestrel_core::arch::user::{ReturnReason, UserContext};
use kestrel_core::mm::vm::VmSpace;

use super::{CODE, context, run};

#[rustfmt::skip]
pub const PROGRAM: [u8; 156] = [
    0x28, 0x00, 0x80, 0xD2, 0x80, 0x46, 0x82, 0xD2, 0x01, 0xCF, 0x8A, 0xD2,
    0x01, 0x00, 0x00, 0xD4, 0xE1, 0x03, 0x00, 0xAA, 0x48, 0x00, 0x80, 0xD2,
    0x01, 0x00, 0x00, 0xD4, 0x01, 0xF1, 0x8E, 0xD2, 0xC1, 0xAC, 0xAA, 0xF2,
    0x81, 0x68, 0xC6, 0xF2, 0x41, 0x24, 0xE2, 0xF2, 0xE1, 0x07, 0xBF, 0xA9,
    0xE1, 0x03, 0x1F, 0xAA, 0xE2, 0x07, 0xC1, 0xA8, 0x68, 0x00, 0x80, 0xD2,
    0x01, 0x00, 0x00, 0xD4, 0x20, 0x00, 0x67, 0x9E, 0x01, 0xE4, 0x00, 0x2F,
    0x21, 0x84, 0xE0, 0x5E, 0x21, 0x00, 0x66, 0x9E, 0x88, 0x00, 0x80, 0xD2,
    0x01, 0x00, 0x00, 0xD4, 0x02, 0xE0, 0xA0, 0xD2, 0x43, 0x00, 0x40, 0xF9,
    0x04, 0x20, 0x38, 0xD5, 0xA8, 0x00, 0x80, 0xD2, 0x01, 0x00, 0x00, 0xD4,
    0x00, 0x00, 0x00, 0x14, 0x20, 0x00, 0x67, 0x9E, 0x00, 0x00, 0x00, 0x14,
    0x01, 0x00, 0x66, 0x9E, 0xC8, 0x00, 0x80, 0xD2, 0x01, 0x00, 0x00, 0xD4,
    0x00, 0x00, 0x00, 0x14, 0x1F, 0x20, 0x03, 0xD5, 0x1F, 0x20, 0x03, 0xD5,
    0x02, 0xE0, 0xA0, 0xD2, 0x43, 0x00, 0x40, 0xF9, 0xFF, 0xFF, 0xFF, 0x17,
];

pub const FAULT: u64 = 0x5C;
pub const PRIVILEGED: u64 = 0x60;
pub const SPIN: u64 = 0x6C;
pub const FPU_START: u64 = 0x70;
pub const FPU_REPORT: u64 = 0x78;
pub const TOUCH: u64 = 0x90;

/// Length of the privileged instruction at [`PRIVILEGED`].
pub const PRIVILEGED_LEN: u64 = 4;

/// Exception classes: an instruction the program may not execute, an
/// instruction fetch and a data access that the page tables refuse, and
/// a program counter that is not a multiple of four.
const CLASS_UNDEFINED: u8 = 0x00;
const CLASS_INSTRUCTION_ABORT: u8 = 0x20;
const CLASS_PC_ALIGNMENT: u8 = 0x22;
const CLASS_DATA_ABORT: u8 = 0x24;
/// Syndrome bit of a data abort: the access was a write.
const SYNDROME_WRITE: u64 = 1 << 6;

/// The register the program reports values in.
pub fn reported(context: &UserContext) -> u64 {
    context.x[1]
}

/// Set the register the program takes its input from.
pub fn set_input(context: &mut UserContext, value: u64) {
    context.x[1] = value;
}

/// The register the program loads from memory into.
pub fn loaded(context: &UserContext) -> u64 {
    context.x[3]
}

/// Whether `reason` is a read of the unmapped page at `address`.
pub fn is_unmapped_read(reason: ReturnReason, address: usize) -> bool {
    matches!(
        reason,
        ReturnReason::Exception { class: CLASS_DATA_ABORT, syndrome, fault_address }
            if fault_address == address && syndrome & SYNDROME_WRITE == 0
    )
}

/// Give `context` a thread-pointer base the kernel must not use. The
/// kernel keeps its per-CPU pointer in a register programs cannot reach,
/// so there is nothing to set.
pub fn set_hostile_thread_base(_context: &mut UserContext) {}

/// Whether `reason` is the refusal of a privileged instruction.
pub fn is_privilege_fault(reason: ReturnReason) -> bool {
    matches!(
        reason,
        ReturnReason::Exception {
            class: CLASS_UNDEFINED,
            ..
        }
    )
}

/// Run `context` until it stops for something other than an interrupt:
/// one that was pending as the program was entered is taken before its
/// first instruction, and says nothing about the context.
fn execute_past_interrupts(context: &mut UserContext, vm: &VmSpace) -> ReturnReason {
    loop {
        let reason = context.execute(vm);
        if !matches!(reason, ReturnReason::Interrupted) {
            return reason;
        }
    }
}

/// Contexts that would be dangerous if the kernel took them at face
/// value, and privileged state a program must not get.
pub fn hostile_contexts(vm: &VmSpace) -> Result<(), String> {
    // Kernel code is not executable from user mode: the attempt is an
    // exception of the program, not a jump.
    let mut kernel_pc = context(0);
    kernel_pc.pc = hostile_contexts as *const () as u64;
    let reason = execute_past_interrupts(&mut kernel_pc, vm);
    check!(
        matches!(
            reason,
            ReturnReason::Exception {
                class: CLASS_INSTRUCTION_ABORT,
                ..
            }
        ),
        "a kernel program counter gave {:?}",
        reason
    );
    let mut odd_pc = context(0);
    odd_pc.pc = CODE + 2;
    let reason = execute_past_interrupts(&mut odd_pc, vm);
    check!(
        matches!(
            reason,
            ReturnReason::Exception {
                class: CLASS_PC_ALIGNMENT,
                ..
            }
        ),
        "a misaligned program counter gave {:?}",
        reason
    );

    // A processor state that asks for kernel mode with interrupts masked
    // is not honoured: the program runs in user mode like any other.
    let mut state = context(0);
    state.pstate = 0x3C5;
    let reason = run(&mut state, vm);
    check!(
        reason == ReturnReason::Syscall,
        "the program did not run: {:?}",
        reason
    );
    check!(
        state.pstate & 0x3CF == 0,
        "privileged state survived: pstate={:#x}",
        state.pstate
    );
    Ok(())
}
