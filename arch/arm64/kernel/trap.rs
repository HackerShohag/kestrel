// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Trap entry: exceptions and interrupts.
//!
//! The CPU enters the vector table at one of sixteen slots, chosen by where
//! the exception came from (kernel or user mode) and what it is
//! (synchronous exception, interrupt, and two kinds the kernel does not
//! use). Four of them matter:
//!
//! - an interrupt in kernel mode is handled on the interrupted stack, since
//!   it may end in a switch to another task;
//! - a synchronous exception in kernel mode is a breakpoint or a bug. It is
//!   handled on the CPU's exception stack, so that it can be reported even
//!   when the cause is the kernel stack running out;
//! - both kinds from user mode go to `user.rs`, which hands them to the
//!   task that entered user mode.

use core::arch::global_asm;
use core::sync::atomic::{AtomicUsize, Ordering};

use super::{intc, regs, timer};

/// Register state saved on a trap in kernel mode, lowest address first.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct TrapFrame {
    /// `x0` to `x30`.
    pub x: [u64; 31],
    /// Stack pointer of the interrupted code.
    pub sp: u64,
    /// Address to return to.
    pub pc: u64,
    /// Processor state to return with.
    pub pstate: u64,
}

// The frame is 272 bytes: x0..x29 in pairs, then x30 with the interrupted
// stack pointer, then the return address with the saved processor state.
//
// `EXCEPTION_STACK_ENTRY` needs two scratch registers before it has a
// stack to save anything on. It uses the two user thread-pointer
// registers, which hold nothing while the CPU is in kernel mode: the
// user's values are in its `UserContext` and are loaded on the way out.
//
// The assembly text itself carries no comments because comment syntax
// differs between assembler dialects.
global_asm!(
    r#"
.macro SAVE_X2_TO_X29
    stp x2, x3, [sp, #16]
    stp x4, x5, [sp, #32]
    stp x6, x7, [sp, #48]
    stp x8, x9, [sp, #64]
    stp x10, x11, [sp, #80]
    stp x12, x13, [sp, #96]
    stp x14, x15, [sp, #112]
    stp x16, x17, [sp, #128]
    stp x18, x19, [sp, #144]
    stp x20, x21, [sp, #160]
    stp x22, x23, [sp, #176]
    stp x24, x25, [sp, #192]
    stp x26, x27, [sp, #208]
    stp x28, x29, [sp, #224]
.endm

.macro RESTORE_X2_TO_X29
    ldp x2, x3, [sp, #16]
    ldp x4, x5, [sp, #32]
    ldp x6, x7, [sp, #48]
    ldp x8, x9, [sp, #64]
    ldp x10, x11, [sp, #80]
    ldp x12, x13, [sp, #96]
    ldp x14, x15, [sp, #112]
    ldp x16, x17, [sp, #128]
    ldp x18, x19, [sp, #144]
    ldp x20, x21, [sp, #160]
    ldp x22, x23, [sp, #176]
    ldp x24, x25, [sp, #192]
    ldp x26, x27, [sp, #208]
    ldp x28, x29, [sp, #224]
.endm

.macro EXCEPTION_STACK_ENTRY kind
    msr tpidr_el0, x0
    mov x0, sp
    msr tpidrro_el0, x0
    mrs x0, tpidr_el1
    ldr x0, [x0, #{exception_stack}]
    mov sp, x0
    mrs x0, tpidr_el0
    sub sp, sp, #272
    stp x0, x1, [sp, #0]
    SAVE_X2_TO_X29
    mrs x0, tpidrro_el0
    stp x30, x0, [sp, #240]
    mrs x0, elr_el1
    mrs x1, spsr_el1
    stp x0, x1, [sp, #256]
    mov x0, sp
    mov x1, #\kind
    bl {exception_dispatch}
    ldp x0, x1, [sp, #256]
    msr elr_el1, x0
    msr spsr_el1, x1
    ldp x30, x0, [sp, #240]
    msr tpidrro_el0, x0
    RESTORE_X2_TO_X29
    ldp x0, x1, [sp, #0]
    msr tpidr_el0, x0
    mrs x0, tpidrro_el0
    mov sp, x0
    mrs x0, tpidr_el0
    eret
.endm

.section .text.vectors, "ax"
.balign 2048
.global exception_vectors
exception_vectors:
    b unexpected_exception
.balign 128
    b unexpected_exception
.balign 128
    b unexpected_exception
.balign 128
    b unexpected_exception

.balign 128
    b kernel_exception
.balign 128
    b kernel_interrupt
.balign 128
    b unexpected_exception
.balign 128
    b unexpected_exception

.balign 128
    b user_exception
.balign 128
    b user_interrupt
.balign 128
    b unexpected_exception
.balign 128
    b unexpected_exception

.balign 128
    b unexpected_exception
.balign 128
    b unexpected_exception
.balign 128
    b unexpected_exception
.balign 128
    b unexpected_exception

.balign 128
kernel_exception:
    EXCEPTION_STACK_ENTRY 0

unexpected_exception:
    EXCEPTION_STACK_ENTRY 1

kernel_interrupt:
    sub sp, sp, #272
    stp x0, x1, [sp, #0]
    SAVE_X2_TO_X29
    add x0, sp, #272
    stp x30, x0, [sp, #240]
    mrs x0, elr_el1
    mrs x1, spsr_el1
    stp x0, x1, [sp, #256]
    mov x0, sp
    bl {interrupt_dispatch}
    ldp x0, x1, [sp, #256]
    msr elr_el1, x0
    msr spsr_el1, x1
    ldr x30, [sp, #240]
    RESTORE_X2_TO_X29
    ldp x0, x1, [sp, #0]
    add sp, sp, #272
    eret
.text
"#,
    exception_stack = const super::cpu::OFFSET_EXCEPTION_STACK,
    exception_dispatch = sym exception_dispatch,
    interrupt_dispatch = sym interrupt_dispatch,
);

unsafe extern "C" {
    static exception_vectors: u8;
}

/// Address of the vector table, for `VBAR_EL1`.
pub(crate) fn vectors() -> u64 {
    &raw const exception_vectors as u64
}

static BREAKPOINTS: AtomicUsize = AtomicUsize::new(0);

/// Number of breakpoint exceptions handled since boot.
pub fn breakpoint_count() -> usize {
    BREAKPOINTS.load(Ordering::Relaxed)
}

/// Exception class of a syndrome value: what kind of exception it was.
pub(crate) const fn exception_class(syndrome: u64) -> u8 {
    ((syndrome >> 26) & 0x3F) as u8
}

/// The interrupt mask bit in a saved processor state.
const PSTATE_IRQ_MASKED: u64 = 1 << 7;
const CLASS_INSTRUCTION_ABORT: u8 = 0x21;
const CLASS_DATA_ABORT: u8 = 0x25;
const CLASS_BREAKPOINT: u8 = 0x3C;

/// Called by the entry assembly for a synchronous exception taken in
/// kernel mode (`kind` 0) and for the vectors the kernel does not expect
/// to be entered at all (`kind` 1).
extern "C" fn exception_dispatch(frame: &mut TrapFrame, kind: u64) {
    let syndrome = regs::read_esr_el1();
    let address = regs::read_far_el1();
    if kind != 0 {
        panic!(
            "unexpected exception (syndrome {:#x}, address {:#x})\n{:#x?}",
            syndrome, address, frame
        );
    }
    match exception_class(syndrome) {
        CLASS_BREAKPOINT => {
            BREAKPOINTS.fetch_add(1, Ordering::Relaxed);
            // Unlike on x86-64 the saved address is that of the breakpoint
            // instruction itself.
            frame.pc += 4;
        }
        class @ (CLASS_DATA_ABORT | CLASS_INSTRUCTION_ABORT) => {
            // Every kernel stack has an unmapped page below it. A fault
            // right at the stack pointer means the stack ran into it.
            let overflow = class == CLASS_DATA_ABORT
                && address.abs_diff(frame.sp) < 2 * crate::mm::PAGE_SIZE as u64;
            // Any other fault in code that ran with interrupts enabled,
            // inside a recovery gate, is that call's fault: continue in a
            // function that panics there, with the address as its
            // argument.
            let recoverable = !overflow && frame.pstate & PSTATE_IRQ_MASKED == 0;
            match crate::recover::landing_for_fault() {
                Some(landing) if recoverable => {
                    frame.x[0] = address;
                    frame.pc = landing as u64;
                }
                _ => panic!(
                    "{}{} abort at {:#x} (syndrome {:#x})\n{:#x?}",
                    if overflow {
                        "kernel stack overflow: "
                    } else {
                        ""
                    },
                    if class == CLASS_DATA_ABORT {
                        "data"
                    } else {
                        "instruction"
                    },
                    address,
                    syndrome,
                    frame
                ),
            }
        }
        class => panic!(
            "unhandled exception class {:#x} (syndrome {:#x}, address {:#x})\n{:#x?}",
            class, syndrome, address, frame
        ),
    }
}

/// Take the pending interrupt from the interrupt controller and handle it.
/// Interrupts must be masked.
pub(crate) fn handle_interrupt() {
    let id = intc::acknowledge();
    if id == intc::timer_interrupt() {
        // The timer's line stays asserted until the timer is re-armed or
        // switched off, which has to happen before the interrupt is
        // signalled as handled.
        timer::on_interrupt();
    }
    crate::irq::handle(id);
}

/// Called by the entry assembly for an interrupt taken in kernel mode.
extern "C" fn interrupt_dispatch(frame: &mut TrapFrame) {
    handle_interrupt();
    // The interrupted code ran with interrupts enabled, so it holds no
    // spin lock and may be switched away from here. It resumes by
    // returning from this function.
    crate::task::preempt_if_needed();
    // If a call it is in has been stopped meanwhile, it resumes in a
    // function that panics there instead (see `recover::catch_abortable`).
    if let Some(landing) = crate::recover::abort_landing() {
        frame.x[0] = 0;
        frame.pc = landing as u64;
    }
}
