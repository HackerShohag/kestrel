// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The user test program for x86-64 and how to read its registers.
//!
//! The user program is machine code assembled by hand from this source
//! (GNU `as`, Intel syntax). The offsets of its labels are the constants
//! below.
//!
//! ```text
//! start:      mov eax, 1
//!             mov edi, 0x1234
//!             mov esi, 0x5678
//!             syscall
//!             mov rdi, rax
//!             mov eax, 2
//!             syscall
//!             movabs rax, 0x1122334455667788
//!             push rax
//!             pop rdi
//!             mov eax, 3
//!             syscall
//!             movq xmm0, rdi
//!             pxor xmm1, xmm1
//!             paddq xmm1, xmm0
//!             movq rdi, xmm1
//!             mov eax, 4
//!             syscall
//! fault:      mov rax, [0x7000000]
//! halt:       hlt
//!             mov eax, 5
//!             syscall
//! spin:       jmp spin
//!             .balign 16
//! fpu_start:  movq xmm0, rdi
//! fpu_spin:   jmp fpu_spin
//! fpu_report: movq rdi, xmm0
//!             mov eax, 6
//!             syscall
//!             jmp $
//!             .balign 16
//! touch:      mov rax, [0x7000000]
//!             jmp touch
//! ```

use alloc::string::String;

use kestrel_core::arch::user::{ReturnReason, UserContext};
use kestrel_core::mm::vm::VmSpace;

use super::{context, run};

#[rustfmt::skip]
pub const PROGRAM: [u8; 138] = [
    0xB8, 0x01, 0x00, 0x00, 0x00, 0xBF, 0x34, 0x12, 0x00, 0x00, 0xBE, 0x78,
    0x56, 0x00, 0x00, 0x0F, 0x05, 0x48, 0x89, 0xC7, 0xB8, 0x02, 0x00, 0x00,
    0x00, 0x0F, 0x05, 0x48, 0xB8, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22,
    0x11, 0x50, 0x5F, 0xB8, 0x03, 0x00, 0x00, 0x00, 0x0F, 0x05, 0x66, 0x48,
    0x0F, 0x6E, 0xC7, 0x66, 0x0F, 0xEF, 0xC9, 0x66, 0x0F, 0xD4, 0xC8, 0x66,
    0x48, 0x0F, 0x7E, 0xCF, 0xB8, 0x04, 0x00, 0x00, 0x00, 0x0F, 0x05, 0x48,
    0x8B, 0x04, 0x25, 0x00, 0x00, 0x00, 0x07, 0xF4, 0xB8, 0x05, 0x00, 0x00,
    0x00, 0x0F, 0x05, 0xEB, 0xFE, 0x0F, 0x1F, 0x80, 0x00, 0x00, 0x00, 0x00,
    0x66, 0x48, 0x0F, 0x6E, 0xC7, 0xEB, 0xFE, 0x66, 0x48, 0x0F, 0x7E, 0xC7,
    0xB8, 0x06, 0x00, 0x00, 0x00, 0x0F, 0x05, 0xEB, 0xFE, 0x66, 0x66, 0x2E,
    0x0F, 0x1F, 0x84, 0x00, 0x00, 0x00, 0x00, 0x00, 0x48, 0x8B, 0x04, 0x25,
    0x00, 0x00, 0x00, 0x07, 0xEB, 0xF6,
];

pub const FAULT: u64 = 0x47;
pub const PRIVILEGED: u64 = 0x4F;
pub const SPIN: u64 = 0x57;
pub const FPU_START: u64 = 0x60;
pub const FPU_REPORT: u64 = 0x67;
pub const TOUCH: u64 = 0x80;

/// Length of the privileged instruction at [`PRIVILEGED`].
pub const PRIVILEGED_LEN: u64 = 1;

const PAGE_FAULT: u8 = 14;
const GENERAL_PROTECTION: u8 = 13;
/// Page-fault error code of a user-mode read of a page that is not present.
const USER_READ_NOT_PRESENT: u64 = 0b100;

/// The register the program reports values in.
pub fn reported(context: &UserContext) -> u64 {
    context.rdi
}

/// Set the register the program takes its input from.
pub fn set_input(context: &mut UserContext, value: u64) {
    context.rdi = value;
}

/// The register the program loads from memory into.
pub fn loaded(context: &UserContext) -> u64 {
    context.rax
}

/// Whether `reason` is a read of the unmapped page at `address`.
pub fn is_unmapped_read(reason: ReturnReason, address: usize) -> bool {
    reason
        == ReturnReason::Exception {
            vector: PAGE_FAULT,
            error_code: USER_READ_NOT_PRESENT,
            fault_address: address,
        }
}

/// Whether `reason` is the refusal of a privileged instruction.
pub fn is_privilege_fault(reason: ReturnReason) -> bool {
    matches!(
        reason,
        ReturnReason::Exception {
            vector: GENERAL_PROTECTION,
            ..
        }
    )
}

/// Give `context` a thread-pointer base the kernel must not use: the
/// program's choice, here 0, which is no per-CPU area.
pub fn set_hostile_thread_base(context: &mut UserContext) {
    context.gs_base = 0;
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

/// Contexts the CPU must never be asked to enter, and privileged state a
/// program must not get.
pub fn hostile_contexts(vm: &VmSpace) -> Result<(), String> {
    let refused =
        |context: &mut UserContext| is_privilege_fault(execute_past_interrupts(context, vm));

    let mut kernel_rip = context(0);
    kernel_rip.rip = hostile_contexts as *const () as u64;
    check!(
        refused(&mut kernel_rip),
        "a kernel instruction pointer was accepted"
    );
    let mut bad_rip = context(0);
    bad_rip.rip = 0x0000_8000_0000_0000;
    check!(
        refused(&mut bad_rip),
        "a non-canonical instruction pointer was accepted"
    );
    let mut bad_rsp = context(0);
    bad_rsp.rsp = 0x8000_0000_0000_0000;
    check!(
        refused(&mut bad_rsp),
        "a non-canonical stack pointer was accepted"
    );
    let mut bad_fs = context(0);
    bad_fs.fs_base = 0x0000_8000_0000_0000;
    check!(refused(&mut bad_fs), "a non-canonical FS base was accepted");

    // Privileged flag bits are dropped: with the I/O privilege level a
    // program could mask interrupts.
    let mut flags = context(0);
    flags.rflags = 0x3000;
    let _ = run(&mut flags, vm);
    check!(
        flags.rflags & 0x3000 == 0,
        "IOPL survived: rflags={:#x}",
        flags.rflags
    );
    check!(flags.rflags & 0x200 != 0, "interrupts are off in user mode");
    Ok(())
}
