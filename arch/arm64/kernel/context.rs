// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Switching between kernel stacks.

use core::arch::global_asm;

// `context_switch(save, load)`: push the callee-saved registers (x19 to
// x28, the frame pointer and the return address) in one 96-byte frame,
// store the stack pointer through `save`, load the one behind `load`, pop
// that stack's frame and return on it. Everything else is caller-saved by
// the calling convention.
//
// `gate_enter(save, stack_top, entry, data)`: push the same frame, store
// the stack pointer through `save`, switch to the stack ending at
// `stack_top` and call `entry(data)` there. When `entry` returns, switch
// back, pop and return 0.
//
// `gate_abort(saved)`: resume the caller of the `gate_enter` whose stack
// pointer is `saved`, making that call return 1. The stack `entry` was
// running on is left as it is.
global_asm!(
    r#"
.text
.macro PUSH_CALLEE_SAVED
    stp x29, x30, [sp, #-96]!
    stp x19, x20, [sp, #16]
    stp x21, x22, [sp, #32]
    stp x23, x24, [sp, #48]
    stp x25, x26, [sp, #64]
    stp x27, x28, [sp, #80]
.endm

.macro POP_CALLEE_SAVED
    ldp x19, x20, [sp, #16]
    ldp x21, x22, [sp, #32]
    ldp x23, x24, [sp, #48]
    ldp x25, x26, [sp, #64]
    ldp x27, x28, [sp, #80]
    ldp x29, x30, [sp], #96
.endm

.global context_switch
context_switch:
    PUSH_CALLEE_SAVED
    mov x9, sp
    str x9, [x0]
    ldr x9, [x1]
    mov sp, x9
    POP_CALLEE_SAVED
    ret

.global gate_enter
gate_enter:
    PUSH_CALLEE_SAVED
    mov x9, sp
    str x9, [x0]
    mov x19, x0
    mov sp, x1
    mov x0, x3
    blr x2
    ldr x9, [x19]
    mov sp, x9
    POP_CALLEE_SAVED
    mov x0, #0
    ret

.global gate_abort
gate_abort:
    mov sp, x0
    POP_CALLEE_SAVED
    mov x0, #1
    ret
"#
);

unsafe extern "C" {
    /// Suspend the caller, storing its stack pointer in `*save`, and resume
    /// the context whose stack pointer is `*load`.
    ///
    /// # Safety
    /// `*load` must be a stack pointer stored by an earlier call or produced
    /// by [`initial_stack_pointer`], and that context must not be running
    /// or resumed anywhere else. Interrupts must be masked.
    pub(crate) fn context_switch(save: *mut usize, load: *const usize);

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
        entry: extern "C" fn(*mut u8),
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

/// Size of the frame `context_switch` pops.
const INITIAL_FRAME: usize = 96;

/// Prepare a fresh stack so that switching to it starts `entry`.
///
/// The frame holds a null frame pointer, the address of `entry` as the
/// return address and ten zeroed callee-saved registers. Popping it leaves
/// the stack pointer at `top`, where the calling convention expects it.
///
/// # Safety
/// `top` must be the 16-byte-aligned top of a mapped, writable stack that
/// nothing else is using.
pub(crate) unsafe fn initial_stack_pointer(top: usize, entry: extern "C" fn() -> !) -> usize {
    let frame = (top - INITIAL_FRAME) as *mut usize;
    // SAFETY: the frame lies inside the stack the caller owns.
    unsafe {
        for slot in 0..INITIAL_FRAME / size_of::<usize>() {
            frame.add(slot).write(0);
        }
        frame.add(1).write(entry as *const () as usize);
    }
    frame as usize
}
