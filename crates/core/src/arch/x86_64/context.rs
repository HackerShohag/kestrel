// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Switching between kernel stacks.

use core::arch::global_asm;

// `context_switch(save, load)`: push the callee-saved registers, store the
// stack pointer through `save`, load the one behind `load`, pop that
// stack's callee-saved registers and return on it. Everything else is
// caller-saved by the calling convention.
global_asm!(
    r#"
.text
.global context_switch
context_switch:
    push rbp
    push rbx
    push r12
    push r13
    push r14
    push r15
    mov [rdi], rsp
    mov rsp, [rsi]
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbx
    pop rbp
    ret
"#
);

unsafe extern "sysv64" {
    /// Suspend the caller, storing its stack pointer in `*save`, and resume
    /// the context whose stack pointer is `*load`.
    ///
    /// # Safety
    /// `*load` must be a stack pointer stored by an earlier call or produced
    /// by [`initial_stack_pointer`], and that context must not be running
    /// or resumed anywhere else. Interrupts must be masked.
    pub(crate) fn context_switch(save: *mut usize, load: *const usize);
}

/// Number of bytes below the top of a new stack used by its first frame.
const INITIAL_FRAME: usize = 64;

/// Prepare a fresh stack so that switching to it starts `entry`.
///
/// The frame holds six zeroed callee-saved registers, the address of
/// `entry` as the return address, and one padding word, which leaves the
/// stack pointer where the calling convention expects it at function entry.
///
/// # Safety
/// `top` must be the 16-byte-aligned top of a mapped, writable stack that
/// nothing else is using.
pub(crate) unsafe fn initial_stack_pointer(top: usize, entry: extern "sysv64" fn() -> !) -> usize {
    let frame = (top - INITIAL_FRAME) as *mut usize;
    // SAFETY: the frame lies inside the stack the caller owns.
    unsafe {
        for slot in 0..6 {
            frame.add(slot).write(0);
        }
        frame.add(6).write(entry as *const () as usize);
        frame.add(7).write(0);
    }
    frame as usize
}
