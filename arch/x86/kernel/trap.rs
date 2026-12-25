// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Trap entry: exceptions and interrupts.
//!
//! Every vector has a small stub that makes the stack uniform (the CPU pushes
//! an error code for some exceptions only), then jumps to a common path that
//! saves the general registers into a [`TrapFrame`] and calls
//! [`trap_dispatch`].

use core::arch::global_asm;
use core::sync::atomic::{AtomicUsize, Ordering};

use super::regs;

/// Register state saved on a trap, lowest address first.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct TrapFrame {
    pub rax: u64,
    pub rbx: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub rbp: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    /// Interrupt vector number.
    pub vector: u64,
    /// Error code pushed by the CPU, or 0.
    pub error_code: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

// Vectors 8, 10..=14 come with a CPU-pushed error code. The other stubs
// push a zero so that every frame has the same shape. Vectors 17, 21, 29 and
// 30 would have one too, as exceptions, but the kernel never enables what
// raises them (see `STRAY`), so they only arrive as interrupts, without.
//
// `trap_common` runs with the stack holding: vector, error code, rip, cs,
// rflags, rsp, ss. The saved CS (at rsp + 24) tells whether the trap came
// from user mode. Those traps do not return here: `trap_from_user` (in
// `user.rs`) hands them to the task that entered user mode.
//
// The three that run on their own stacks (2, 8, 18: NMI, double fault,
// machine check) can arrive anywhere, also in user mode or in the few
// instructions on the way in and out of it where `GS` still has the
// program's base, which the program chooses. So they never trust `GS`:
// they save `MSR_GS_BASE`, load the CPU's own area from the word above the
// top of their stack (written by `gdt::CpuTables::load`; at entry it is
// 56 bytes up, 192 once the registers and the saved base are pushed),
// call the handler, and put the saved base back before `iretq`. Two words
// are pushed for the saved base so that the stack stays 16-byte aligned
// for the call.
// The assembly text itself carries no comments because comment syntax
// differs between assembler dialects.
global_asm!(
    r#"
.section .text.traps, "ax"

.macro TRAP_NOERR num
trap_stub_\num:
    push 0
    push \num
    jmp trap_common
.endm

.macro TRAP_ERR num
trap_stub_\num:
    push \num
    jmp trap_common
.endm

TRAP_NOERR 0
TRAP_NOERR 1
TRAP_NOERR 2
TRAP_NOERR 3
TRAP_NOERR 4
TRAP_NOERR 5
TRAP_NOERR 6
TRAP_NOERR 7
TRAP_ERR 8
TRAP_NOERR 9
TRAP_ERR 10
TRAP_ERR 11
TRAP_ERR 12
TRAP_ERR 13
TRAP_ERR 14
TRAP_NOERR 15
TRAP_NOERR 16
TRAP_NOERR 17
TRAP_NOERR 18
TRAP_NOERR 19
TRAP_NOERR 20
TRAP_NOERR 21
TRAP_NOERR 22
TRAP_NOERR 23
TRAP_NOERR 24
TRAP_NOERR 25
TRAP_NOERR 26
TRAP_NOERR 27
TRAP_NOERR 28
TRAP_NOERR 29
TRAP_NOERR 30
TRAP_NOERR 31

.altmacro
.set trap_index, 32
.rept 224
    TRAP_NOERR %trap_index
    .set trap_index, trap_index + 1
.endr
.noaltmacro

trap_common:
    cmp qword ptr [rsp], 2
    je 3f
    cmp qword ptr [rsp], 8
    je 3f
    cmp qword ptr [rsp], 18
    je 3f
    test qword ptr [rsp + 24], 3
    jnz trap_from_user
2:
    push r15
    push r14
    push r13
    push r12
    push r11
    push r10
    push r9
    push r8
    push rbp
    push rdi
    push rsi
    push rdx
    push rcx
    push rbx
    push rax
    mov rdi, rsp
    cld
    call {dispatch}
    pop rax
    pop rbx
    pop rcx
    pop rdx
    pop rsi
    pop rdi
    pop rbp
    pop r8
    pop r9
    pop r10
    pop r11
    pop r12
    pop r13
    pop r14
    pop r15
    add rsp, 16
    iretq

3:
    push r15
    push r14
    push r13
    push r12
    push r11
    push r10
    push r9
    push r8
    push rbp
    push rdi
    push rsi
    push rdx
    push rcx
    push rbx
    push rax
    mov ecx, {gs_base}
    rdmsr
    shl rdx, 32
    or rax, rdx
    push rax
    push rax
    mov rax, [rsp + 192]
    mov rdx, rax
    shr rdx, 32
    wrmsr
    lea rdi, [rsp + 16]
    cld
    call {dispatch}
    pop rax
    pop rax
    mov rdx, rax
    shr rdx, 32
    mov ecx, {gs_base}
    wrmsr
    pop rax
    pop rbx
    pop rcx
    pop rdx
    pop rsi
    pop rdi
    pop rbp
    pop r8
    pop r9
    pop r10
    pop r11
    pop r12
    pop r13
    pop r14
    pop r15
    add rsp, 16
    iretq

.section .rodata.traps, "a"
.balign 8
.global trap_stub_table
trap_stub_table:
.macro TRAP_ENTRY num
    .quad trap_stub_\num
.endm
.altmacro
.set trap_index, 0
.rept 256
    TRAP_ENTRY %trap_index
    .set trap_index, trap_index + 1
.endr
.noaltmacro

.text
"#,
    dispatch = sym trap_dispatch,
    gs_base = const regs::MSR_GS_BASE,
);

static BREAKPOINTS: AtomicUsize = AtomicUsize::new(0);

/// Number of breakpoint exceptions handled since boot.
pub fn breakpoint_count() -> usize {
    BREAKPOINTS.load(Ordering::Relaxed)
}

const EXCEPTION_NAMES: [&str; 32] = [
    "divide error",
    "debug",
    "non-maskable interrupt",
    "breakpoint",
    "overflow",
    "bound range exceeded",
    "invalid opcode",
    "device not available",
    "double fault",
    "coprocessor segment overrun",
    "invalid TSS",
    "segment not present",
    "stack-segment fault",
    "general protection fault",
    "page fault",
    "reserved",
    "x87 floating-point error",
    "alignment check",
    "machine check",
    "SIMD floating-point error",
    "virtualization exception",
    "control protection exception",
    "reserved",
    "reserved",
    "reserved",
    "reserved",
    "reserved",
    "reserved",
    "hypervisor injection exception",
    "VMM communication exception",
    "security exception",
    "reserved",
];

/// Exception vectors that, as exceptions, come with an error code, and that
/// the kernel never lets happen: alignment check (needs `CR0.AM`), control
/// protection (CET), VMM communication (SEV-ES guests) and security
/// exception (SVM). A device can still send them as interrupts (an MSI
/// with that vector, where the IOMMU does not block it), which push no
/// error code: their stubs push none either, and they are handled as the
/// unexpected interrupts they are. The other exceptions with an error code
/// have vectors below 16, which an interrupt cannot carry.
pub(crate) const STRAY: [u64; 4] = [17, 21, 29, 30];

/// The interrupt flag in a saved `RFLAGS`.
const RFLAGS_INTERRUPTS: u64 = 1 << 9;
const NMI: u64 = 2;
const BREAKPOINT: u64 = 3;
const PAGE_FAULT: u64 = 14;

/// Called by the entry assembly with the saved state of the interrupted code.
extern "sysv64" fn trap_dispatch(frame: &mut TrapFrame) {
    match frame.vector {
        // Another CPU asked where this one is: it answers no maskable
        // interrupt, so it may hold a spin lock, the console's too. Print
        // without the lock, and go on.
        NMI => {
            let cpu = crate::cpu::current_id();
            if crate::cpu::take_report_request() {
                crate::console::emergency_print(format_args!(
                    "CPU {cpu} answers no interrupts; it is at {:#x}\n{:#x?}\n",
                    frame.rip, frame
                ));
            } else {
                crate::console::emergency_print(format_args!(
                    "CPU {cpu}: non-maskable interrupt at {:#x}\n",
                    frame.rip
                ));
            }
        }
        BREAKPOINT => {
            BREAKPOINTS.fetch_add(1, Ordering::Relaxed);
        }
        PAGE_FAULT => {
            let address = regs::read_cr2();
            // A fault in code that ran with interrupts enabled, inside a
            // recovery gate, is that call's fault: continue in a function
            // that panics there. It gets the address as its argument and a
            // stack pointer as if it had been called.
            let recoverable = frame.rflags & RFLAGS_INTERRUPTS != 0;
            match crate::recover::landing_for_fault() {
                Some(landing) if recoverable => {
                    frame.rdi = address as u64;
                    frame.rip = landing as u64;
                    frame.rsp = (frame.rsp & !0xF) - 8;
                }
                _ => panic!(
                    "page fault at {:#x} (error code {:#x})\n{:#x?}",
                    address, frame.error_code, frame
                ),
            }
        }
        vector @ 0..32 if !STRAY.contains(&vector) => panic!(
            "unhandled exception {}: {} (error code {:#x})\n{:#x?}",
            vector, EXCEPTION_NAMES[vector as usize], frame.error_code, frame
        ),
        vector => {
            crate::irq::handle(vector as u32);
            // The interrupted code ran with interrupts enabled, so it holds
            // no spin lock of the kernel's (one in a domain's heap comes
            // with a preemption guard) and may be switched away from here.
            // It resumes by returning from this function.
            crate::task::preempt_if_needed();
            // If a call it is in has been stopped meanwhile, it resumes in
            // a function that panics there instead (see
            // `recover::catch_abortable`), called as if from the
            // interrupted instruction.
            if let Some(landing) = crate::recover::abort_landing() {
                frame.rdi = 0;
                frame.rip = landing as u64;
                frame.rsp = (frame.rsp & !0xF) - 8;
            }
        }
    }
}
