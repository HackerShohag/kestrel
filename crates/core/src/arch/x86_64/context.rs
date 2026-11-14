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

// `gate_enter(save, stack_top, entry, data)`: push the callee-saved
// registers, store the stack pointer through `save`, switch to the stack
// ending at `stack_top` and call `entry(data)` there. When `entry` returns,
// switch back, pop and return 0.
//
// `gate_abort(saved)`: resume the caller of the `gate_enter` whose stack
// pointer is `saved`, making that call return 1. The stack `entry` was
// running on is left as it is.
global_asm!(
    r#"
.text
.global gate_enter
gate_enter:
    push rbp
    push rbx
    push r12
    push r13
    push r14
    push r15
    mov [rdi], rsp
    mov rbx, rdi
    mov rsp, rsi
    mov rdi, rcx
    call rdx
    mov rsp, [rbx]
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbx
    pop rbp
    xor eax, eax
    ret

.global gate_abort
gate_abort:
    mov rsp, rdi
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbx
    pop rbp
    mov eax, 1
    ret
"#
);

unsafe extern "sysv64" {
    /// Run `entry(data)` on the stack that ends at `stack_top`. Returns 0
    /// when `entry` returned, and 1 when the call was ended from inside by
    /// [`gate_abort`].
    ///
    /// # Safety
    /// `stack_top` must be the 16-byte-aligned top of a mapped stack that
    /// nothing else uses. `save` must stay valid until this function
    /// returns. If the call is ended by `gate_abort`, the frames on the
    /// other stack are never resumed and their destructors never run, so
    /// that stack must never be used again and nothing outside it may rely
    /// on those destructors.
    pub(crate) fn gate_enter(
        save: *mut usize,
        stack_top: usize,
        entry: extern "sysv64" fn(*mut u8),
        data: *mut u8,
    ) -> u64;

    /// End the `gate_enter` call that stored `saved`, from code running
    /// inside it on the same task.
    ///
    /// # Safety
    /// `saved` must be the value a `gate_enter` call on the current task
    /// stored and that call must not have returned yet. Everything said
    /// about abandoned frames at [`gate_enter`] applies.
    pub(crate) fn gate_abort(saved: usize) -> !;
}
