// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Running user-mode code.
//!
//! Safe code drives a user program with a loop around
//! [`UserContext::execute`], which enters EL0 and returns when the program
//! makes a system call, raises an exception or is interrupted.
//!
//! Entering: `user_enter` pushes the callee-saved registers and the context
//! pointer on the task's kernel stack, loads the user registers and leaves
//! with `eret`. The kernel stack pointer stays where it is, and that is
//! where the CPU finds it again on the next exception from EL0.
//!
//! Coming back: the two vectors for exceptions from EL0 find the context
//! pointer on top of the stack, store the user registers and what the CPU
//! says about the exception into the context, pop the callee-saved
//! registers and return from `user_enter`, with 0 for a synchronous
//! exception (system calls included) and 1 for an interrupt.

use core::arch::global_asm;
use core::mem::offset_of;

use super::trap;
use crate::cpu;
use crate::mm::vm::VmSpace;
use crate::sync::IrqGuard;
use crate::task;

/// The condition flags, which are all of the processor state a user
/// program may choose. Everything else is zero in EL0: 64-bit state,
/// interrupts enabled.
const PSTATE_USER: u64 = 0xF000_0000;

const CLASS_SYSTEM_CALL: u8 = 0x15;
const CLASS_INSTRUCTION_ABORT: u8 = 0x20;
const CLASS_PC_ALIGNMENT: u8 = 0x22;
const CLASS_DATA_ABORT: u8 = 0x24;

/// The register state of a user program.
#[repr(C)]
#[derive(Clone, Debug, Default)]
pub struct UserContext {
    /// `x0` to `x30`.
    pub x: [u64; 31],
    /// Stack pointer.
    pub sp: u64,
    /// Address of the next instruction.
    pub pc: u64,
    /// Processor state. Only the condition flags are honoured.
    pub pstate: u64,
    /// The thread pointer (`TPIDR_EL0`), for thread-local storage.
    pub tpidr: u64,
    /// Why the last run ended, as the CPU reports it. Written by entry
    /// code.
    syndrome: u64,
    /// The address involved, for exceptions that have one.
    fault_address: u64,
}

/// Why [`UserContext::execute`] returned.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReturnReason {
    /// The program executed `svc`. Number and arguments are in the
    /// context's registers.
    Syscall,
    /// The program raised a CPU exception.
    Exception {
        /// Exception class, for example 0x24 for a data abort.
        class: u8,
        /// The full syndrome value, which includes the class.
        syndrome: u64,
        /// For aborts, the address that was accessed.
        fault_address: usize,
    },
    /// An interrupt arrived and was handled; the program can be resumed.
    Interrupted,
}

impl ReturnReason {
    /// If the program touched memory it may not touch in that way, the
    /// address it touched.
    pub fn memory_fault(&self) -> Option<usize> {
        match *self {
            ReturnReason::Exception {
                class: CLASS_INSTRUCTION_ABORT | CLASS_DATA_ABORT,
                fault_address,
                ..
            } => Some(fault_address),
            _ => None,
        }
    }

    /// For a memory fault, what the access was: an instruction abort is a
    /// fetch; a data abort says in its syndrome (WnR, bit 6) whether it
    /// wrote.
    pub fn fault_access(&self) -> crate::mm::vm::Access {
        use crate::mm::vm::Access;
        match *self {
            ReturnReason::Exception {
                class: CLASS_INSTRUCTION_ABORT,
                ..
            } => Access::Execute,
            ReturnReason::Exception {
                class: CLASS_DATA_ABORT,
                syndrome,
                ..
            } if syndrome & (1 << 6) != 0 => Access::Write,
            _ => Access::Read,
        }
    }
}

// See the module documentation. The frame `user_enter` leaves on the
// kernel stack is, from the top: the context pointer and a word of
// padding, then x19 to x30 in pairs. `tpidrro_el0` is cleared on the way
// out because kernel exception entry uses it as a scratch register and a
// user program can read it.
global_asm!(
    r#"
.text
.global user_enter
user_enter:
    stp x29, x30, [sp, #-16]!
    stp x27, x28, [sp, #-16]!
    stp x25, x26, [sp, #-16]!
    stp x23, x24, [sp, #-16]!
    stp x21, x22, [sp, #-16]!
    stp x19, x20, [sp, #-16]!
    stp x0, xzr, [sp, #-16]!
    ldr x1, [x0, #{sp}]
    msr sp_el0, x1
    ldp x1, x2, [x0, #{pc}]
    msr elr_el1, x1
    msr spsr_el1, x2
    ldr x1, [x0, #{tpidr}]
    msr tpidr_el0, x1
    msr tpidrro_el0, xzr
    ldp x2, x3, [x0, #16]
    ldp x4, x5, [x0, #32]
    ldp x6, x7, [x0, #48]
    ldp x8, x9, [x0, #64]
    ldp x10, x11, [x0, #80]
    ldp x12, x13, [x0, #96]
    ldp x14, x15, [x0, #112]
    ldp x16, x17, [x0, #128]
    ldp x18, x19, [x0, #144]
    ldp x20, x21, [x0, #160]
    ldp x22, x23, [x0, #176]
    ldp x24, x25, [x0, #192]
    ldp x26, x27, [x0, #208]
    ldp x28, x29, [x0, #224]
    ldr x30, [x0, #240]
    ldp x0, x1, [x0, #0]
    eret

.macro USER_EXIT kind
    str x0, [sp, #-16]!
    ldr x0, [sp, #16]
    stp x1, x2, [x0, #8]
    stp x3, x4, [x0, #24]
    stp x5, x6, [x0, #40]
    stp x7, x8, [x0, #56]
    stp x9, x10, [x0, #72]
    stp x11, x12, [x0, #88]
    stp x13, x14, [x0, #104]
    stp x15, x16, [x0, #120]
    stp x17, x18, [x0, #136]
    stp x19, x20, [x0, #152]
    stp x21, x22, [x0, #168]
    stp x23, x24, [x0, #184]
    stp x25, x26, [x0, #200]
    stp x27, x28, [x0, #216]
    stp x29, x30, [x0, #232]
    ldr x1, [sp], #16
    str x1, [x0, #0]
    mrs x1, sp_el0
    str x1, [x0, #{sp}]
    mrs x1, elr_el1
    mrs x2, spsr_el1
    stp x1, x2, [x0, #{pc}]
    mrs x1, tpidr_el0
    str x1, [x0, #{tpidr}]
    mrs x1, esr_el1
    mrs x2, far_el1
    stp x1, x2, [x0, #{syndrome}]
    mov x0, #\kind
    b user_return
.endm

.global user_exception
user_exception:
    USER_EXIT 0

.global user_interrupt
user_interrupt:
    USER_EXIT 1

user_return:
    add sp, sp, #16
    ldp x19, x20, [sp], #16
    ldp x21, x22, [sp], #16
    ldp x23, x24, [sp], #16
    ldp x25, x26, [sp], #16
    ldp x27, x28, [sp], #16
    ldp x29, x30, [sp], #16
    ret
"#,
    sp = const offset_of!(UserContext, sp),
    pc = const offset_of!(UserContext, pc),
    tpidr = const offset_of!(UserContext, tpidr),
    syndrome = const offset_of!(UserContext, syndrome),
);

// The entry code stores pairs: the processor state follows the program
// counter and the fault address follows the syndrome.
const _: () = assert!(
    offset_of!(UserContext, pstate) == offset_of!(UserContext, pc) + 8
        && offset_of!(UserContext, fault_address) == offset_of!(UserContext, syndrome) + 8
        && offset_of!(UserContext, x) == 0
);

unsafe extern "C" {
    /// Run user code with the registers in `context` until it raises an
    /// exception or is interrupted, then store its registers back.
    /// Returns 0 for an exception and 1 for an interrupt.
    ///
    /// # Safety
    /// Interrupts must be masked. `context.pstate` must select EL0, and
    /// the user half of the address space must hold a user address space
    /// or nothing.
    fn user_enter(context: *mut UserContext) -> u64;
}

/// The `AT_HWCAP2` bits a program is told about: none.
pub fn hwcap2() -> u64 {
    0
}

impl UserContext {
    /// A context with all registers zero.
    pub fn new() -> Self {
        Self::default()
    }

    /// Address of the next instruction.
    pub fn pc(&self) -> u64 {
        self.pc
    }

    /// Set the address of the next instruction.
    pub fn set_pc(&mut self, pc: u64) {
        self.pc = pc;
    }

    /// The stack pointer.
    pub fn stack_pointer(&self) -> u64 {
        self.sp
    }

    /// Set the stack pointer.
    pub fn set_stack_pointer(&mut self, sp: u64) {
        self.sp = sp;
    }

    /// The system call number, by the architecture's convention (`x8`).
    pub fn syscall_number(&self) -> u64 {
        self.x[8]
    }

    /// The system call arguments, by the architecture's convention (`x0`
    /// to `x5`).
    pub fn syscall_arguments(&self) -> [u64; 6] {
        [
            self.x[0], self.x[1], self.x[2], self.x[3], self.x[4], self.x[5],
        ]
    }

    /// Set what the system call returns (`x0`).
    pub fn set_syscall_result(&mut self, value: u64) {
        self.x[0] = value;
    }

    /// Set the registers that carry system call arguments, for a system
    /// call that hands values back in them. On this architecture the
    /// first of them is also the result register.
    pub fn set_syscall_arguments(&mut self, values: [u64; 6]) {
        self.x[..6].copy_from_slice(&values);
    }

    /// Run the program in address space `vm` until it comes back to the
    /// kernel, and say why it did.
    ///
    /// No register value can harm the kernel: whatever the program
    /// counter, the stack pointer and the thread pointer hold, the worst
    /// that follows is an exception in EL0, which is reported like any
    /// other. The processor state is reduced to what a program may set.
    pub fn execute(&mut self, vm: &VmSpace) -> ReturnReason {
        self.pstate &= PSTATE_USER;

        let irq = IrqGuard::new();
        let cpu = cpu::local(&irq);
        vm.activate(cpu);
        task::load_user_fpu(cpu);

        // SAFETY: interrupts are masked (`irq`), the processor state was
        // sanitised above and selects EL0, and `vm`, a user address
        // space, was just activated.
        let interrupted = unsafe { user_enter(self) } != 0;

        // Still with interrupts masked, on whatever CPU the program ran.
        let reason = if interrupted {
            trap::handle_interrupt();
            ReturnReason::Interrupted
        } else {
            match trap::exception_class(self.syndrome) {
                CLASS_SYSTEM_CALL => ReturnReason::Syscall,
                class => ReturnReason::Exception {
                    class,
                    syndrome: self.syndrome,
                    fault_address: match class {
                        CLASS_INSTRUCTION_ABORT | CLASS_DATA_ABORT | CLASS_PC_ALIGNMENT => {
                            self.fault_address as usize
                        }
                        _ => 0,
                    },
                },
            }
        };
        task::preempt_if_needed();
        drop(irq);
        // A call stopped while its task ran a user program ends here.
        crate::recover::check_abort();
        reason
    }
}
