// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Running user-mode code.
//!
//! Safe code drives a user program with a loop around
//! [`UserContext::execute`], which enters ring 3 and returns when the
//! program makes a system call, raises an exception or is interrupted.
//!
//! Entering: `user_enter` pushes the callee-saved registers and the context
//! pointer on the task's kernel stack (seven pushes, leaving the stack
//! pointer 16-byte aligned), records that stack pointer as the one to use on
//! the way back (for `syscall` in the per-CPU area, for traps in the TSS),
//! loads the user registers and leaves with `iretq`, or with `sysretq` when
//! `rcx` and `r11` already hold the instruction pointer and flags (as they
//! do after a system call, by the `syscall` instruction's convention).
//! `sysretq` is cheaper; it takes the instruction pointer from `rcx` and
//! the flags from `r11`, so it can only be used when the program would see
//! those values there anyway.
//!
//! Coming back: `syscall_entry` and `trap_from_user` both end up on that
//! recorded stack position, store the user registers into the context found
//! there, pop the callee-saved registers and return from `user_enter`, with
//! 0 for a system call and 1 for a trap.

use core::arch::global_asm;
use core::mem::offset_of;

use super::{gdt, regs};
use crate::cpu;
use crate::mm::vm::VmSpace;
use crate::sync::IrqGuard;
use crate::task;

/// First address that is not a user address.
const USER_END: u64 = 0x0000_8000_0000_0000;

const RFLAGS_RESERVED_ONE: u64 = 1 << 1;
const RFLAGS_INTERRUPTS: u64 = 1 << 9;
/// Flags a user program may set: the arithmetic flags, trap, direction,
/// alignment check and the CPUID-detection bit.
const RFLAGS_USER: u64 = 0x0024_0DD5;
/// Flags cleared on system-call entry: trap, interrupt, direction, I/O
/// privilege, nested task, alignment check.
const SYSCALL_FLAG_MASK: u64 = 0x0004_7700;

const GENERAL_PROTECTION: u8 = 13;
const PAGE_FAULT: u8 = 14;

/// The register state of a user program.
#[repr(C)]
#[derive(Clone, Debug, Default)]
pub struct UserContext {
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
    /// Address of the next instruction.
    pub rip: u64,
    /// Flags. Only the bits a user program may change are honoured.
    pub rflags: u64,
    /// Stack pointer.
    pub rsp: u64,
    /// Base of the `FS` segment (thread-local storage).
    pub fs_base: u64,
    /// Base of the `GS` segment.
    pub gs_base: u64,
    /// Vector of the trap that ended the last run. Written by entry code.
    trap_vector: u64,
    /// Error code of that trap.
    trap_error: u64,
}

/// Why [`UserContext::execute`] returned.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReturnReason {
    /// The program executed `syscall`. Number and arguments are in the
    /// context's registers; `rcx` and `r11` were clobbered by the CPU.
    Syscall,
    /// The program raised a CPU exception.
    Exception {
        /// Exception vector, for example 14 for a page fault.
        vector: u8,
        /// Error code pushed by the CPU, or 0.
        error_code: u64,
        /// For a page fault, the address that was accessed.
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
                vector: PAGE_FAULT,
                fault_address,
                ..
            } => Some(fault_address),
            _ => None,
        }
    }

    /// For a memory fault, what the access was: the page-fault error
    /// code's write and instruction-fetch bits.
    pub fn fault_access(&self) -> crate::mm::vm::Access {
        use crate::mm::vm::Access;
        match *self {
            ReturnReason::Exception { error_code, .. } if error_code & 0x10 != 0 => Access::Execute,
            ReturnReason::Exception { error_code, .. } if error_code & 0x2 != 0 => Access::Write,
            _ => Access::Read,
        }
    }
}

// See the module documentation. `trap_from_user` is jumped to from
// `trap_common` with the stack holding: vector, error code, rip, cs, rflags,
// rsp, ss, and above them the context pointer pushed by `user_enter`.
// Both return paths reset RFLAGS to a known state for kernel code.
//
// The `sysretq` path (`rsi` non-zero) switches to the user stack before
// `swapgs` and `sysretq`, with interrupts masked. What can still arrive
// there runs on a stack of its own (NMI, machine check: IST) or cannot
// happen (debug traps: the kernel runs with TF clear and sets no
// breakpoints). `sysretq` would fault in ring 0 on a non-canonical `rcx`;
// `execute` only gets here with `rip` below `USER_END`. By the GDT's
// layout, `sysretq` loads the user code and data selectors.
global_asm!(
    r#"
.text
.global user_enter
user_enter:
    push rbp
    push rbx
    push r12
    push r13
    push r14
    push r15
    push rdi
    mov gs:[{kernel_rsp}], rsp
    mov gs:[{tss_rsp0}], rsp
    test rsi, rsi
    jnz 2f
    push {user_ss}
    push qword ptr [rdi + {rsp}]
    push qword ptr [rdi + {rflags}]
    push {user_cs}
    push qword ptr [rdi + {rip}]
    mov rax, [rdi + 0x00]
    mov rbx, [rdi + 0x08]
    mov rcx, [rdi + 0x10]
    mov rdx, [rdi + 0x18]
    mov rsi, [rdi + 0x20]
    mov rbp, [rdi + 0x30]
    mov r8, [rdi + 0x38]
    mov r9, [rdi + 0x40]
    mov r10, [rdi + 0x48]
    mov r11, [rdi + 0x50]
    mov r12, [rdi + 0x58]
    mov r13, [rdi + 0x60]
    mov r14, [rdi + 0x68]
    mov r15, [rdi + 0x70]
    mov rdi, [rdi + 0x28]
    swapgs
    iretq
2:
    mov rcx, [rdi + {rip}]
    mov r11, [rdi + {rflags}]
    mov rax, [rdi + 0x00]
    mov rbx, [rdi + 0x08]
    mov rdx, [rdi + 0x18]
    mov rsi, [rdi + 0x20]
    mov rbp, [rdi + 0x30]
    mov r8, [rdi + 0x38]
    mov r9, [rdi + 0x40]
    mov r10, [rdi + 0x48]
    mov r12, [rdi + 0x58]
    mov r13, [rdi + 0x60]
    mov r14, [rdi + 0x68]
    mov r15, [rdi + 0x70]
    mov rsp, [rdi + {rsp}]
    mov rdi, [rdi + 0x28]
    swapgs
    sysretq

.global syscall_entry
syscall_entry:
    swapgs
    mov gs:[{user_rsp}], rsp
    mov rsp, gs:[{kernel_rsp}]
    push rax
    mov rax, [rsp + 8]
    mov [rax + 0x08], rbx
    mov [rax + 0x10], rcx
    mov [rax + 0x18], rdx
    mov [rax + 0x20], rsi
    mov [rax + 0x28], rdi
    mov [rax + 0x30], rbp
    mov [rax + 0x38], r8
    mov [rax + 0x40], r9
    mov [rax + 0x48], r10
    mov [rax + 0x50], r11
    mov [rax + 0x58], r12
    mov [rax + 0x60], r13
    mov [rax + 0x68], r14
    mov [rax + 0x70], r15
    pop rbx
    mov [rax], rbx
    mov [rax + {rip}], rcx
    mov [rax + {rflags}], r11
    mov rbx, gs:[{user_rsp}]
    mov [rax + {rsp}], rbx
    add rsp, 8
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbx
    pop rbp
    xor eax, eax
    ret

.global trap_from_user
trap_from_user:
    swapgs
    push rax
    mov rax, [rsp + 64]
    mov [rax + 0x08], rbx
    mov [rax + 0x10], rcx
    mov [rax + 0x18], rdx
    mov [rax + 0x20], rsi
    mov [rax + 0x28], rdi
    mov [rax + 0x30], rbp
    mov [rax + 0x38], r8
    mov [rax + 0x40], r9
    mov [rax + 0x48], r10
    mov [rax + 0x50], r11
    mov [rax + 0x58], r12
    mov [rax + 0x60], r13
    mov [rax + 0x68], r14
    mov [rax + 0x70], r15
    pop rbx
    mov [rax], rbx
    mov rbx, [rsp]
    mov [rax + {vector}], rbx
    mov rbx, [rsp + 8]
    mov [rax + {error}], rbx
    mov rbx, [rsp + 16]
    mov [rax + {rip}], rbx
    mov rbx, [rsp + 32]
    mov [rax + {rflags}], rbx
    mov rbx, [rsp + 40]
    mov [rax + {rsp}], rbx
    add rsp, 64
    push 2
    popfq
    pop r15
    pop r14
    pop r13
    pop r12
    pop rbx
    pop rbp
    mov eax, 1
    ret
"#,
    kernel_rsp = const super::cpu::OFFSET_KERNEL_RSP,
    user_rsp = const super::cpu::OFFSET_USER_RSP,
    tss_rsp0 = const super::cpu::OFFSET_TSS_RSP0,
    user_ss = const gdt::USER_DATA as usize | 3,
    user_cs = const gdt::USER_CODE as usize | 3,
    rip = const offset_of!(UserContext, rip),
    rflags = const offset_of!(UserContext, rflags),
    rsp = const offset_of!(UserContext, rsp),
    vector = const offset_of!(UserContext, trap_vector),
    error = const offset_of!(UserContext, trap_error),
);

unsafe extern "sysv64" {
    /// Run user code with the registers in `context` until it traps or
    /// makes a system call, then store its registers back. Returns 0 for a
    /// system call and 1 for a trap. A non-zero `sysret` leaves with
    /// `sysretq`, which puts `rip` in `rcx` and `rflags` in `r11`.
    ///
    /// # Safety
    /// Interrupts must be masked. `context.rip` and `context.rsp` must be
    /// canonical, `context.rflags` must have the interrupt flag set and no
    /// privileged bits, and the active address space must be a user
    /// address space sharing the kernel half. With `sysret`, `context.rip`
    /// must also be below `USER_END`.
    fn user_enter(context: *mut UserContext, sysret: u64) -> u64;
    fn syscall_entry();
}

/// Set up the calling CPU for system calls from user mode.
pub(crate) fn init_cpu() {
    let star = (gdt::KERNEL_CODE as u64) << 32 | (gdt::KERNEL_DATA as u64) << 48;
    // SAFETY: these MSRs exist on every x86-64 CPU. `STAR` selects the
    // kernel segments for `syscall` and, by the layout of the GDT, the user
    // segments for `sysret`; `LSTAR` points at the entry code above;
    // `SFMASK` makes that code start with interrupts masked.
    unsafe {
        regs::wrmsr(
            regs::MSR_EFER,
            regs::rdmsr(regs::MSR_EFER) | regs::EFER_SYSCALL,
        );
        regs::wrmsr(regs::MSR_STAR, star);
        regs::wrmsr(regs::MSR_LSTAR, syscall_entry as *const () as u64);
        regs::wrmsr(regs::MSR_SFMASK, SYSCALL_FLAG_MASK);
    }
}

/// The `AT_HWCAP2` bits a program is told about: FSGSBASE (bit 1) when
/// `RDFSBASE` and its kin are open to it, as Linux says.
pub fn hwcap2() -> u64 {
    if super::cpu::fsgsbase() { 1 << 1 } else { 0 }
}

fn canonical(address: u64) -> bool {
    let top = address >> 47;
    top == 0 || top == u64::MAX >> 47
}

impl UserContext {
    /// A context with all registers zero and interrupts enabled.
    pub fn new() -> Self {
        Self {
            rflags: RFLAGS_INTERRUPTS | RFLAGS_RESERVED_ONE,
            ..Self::default()
        }
    }

    /// Address of the next instruction.
    pub fn pc(&self) -> u64 {
        self.rip
    }

    /// Set the address of the next instruction.
    pub fn set_pc(&mut self, pc: u64) {
        self.rip = pc;
    }

    /// The stack pointer.
    pub fn stack_pointer(&self) -> u64 {
        self.rsp
    }

    /// Set the stack pointer.
    pub fn set_stack_pointer(&mut self, sp: u64) {
        self.rsp = sp;
    }

    /// The system call number, by the architecture's convention (`rax`).
    pub fn syscall_number(&self) -> u64 {
        self.rax
    }

    /// The system call arguments, by the architecture's convention
    /// (`rdi`, `rsi`, `rdx`, `r10`, `r8`, `r9`).
    pub fn syscall_arguments(&self) -> [u64; 6] {
        [self.rdi, self.rsi, self.rdx, self.r10, self.r8, self.r9]
    }

    /// Set what the system call returns (`rax`).
    pub fn set_syscall_result(&mut self, value: u64) {
        self.rax = value;
    }

    /// Set the registers that carry system call arguments, for a system
    /// call that hands values back in them.
    pub fn set_syscall_arguments(&mut self, values: [u64; 6]) {
        [self.rdi, self.rsi, self.rdx, self.r10, self.r8, self.r9] = values;
    }

    /// Run the program in address space `vm` until it comes back to the
    /// kernel, and say why it did.
    ///
    /// A context the CPU would refuse to enter (an instruction pointer
    /// outside user space, a non-canonical stack pointer or segment base)
    /// is reported as a general-protection exception without running.
    pub fn execute(&mut self, vm: &VmSpace) -> ReturnReason {
        if self.rip >= USER_END
            || !canonical(self.rsp)
            || !canonical(self.fs_base)
            || !canonical(self.gs_base)
        {
            return ReturnReason::Exception {
                vector: GENERAL_PROTECTION,
                error_code: 0,
                fault_address: 0,
            };
        }
        self.rflags = (self.rflags & RFLAGS_USER) | RFLAGS_INTERRUPTS | RFLAGS_RESERVED_ONE;

        let irq = IrqGuard::new();
        let cpu = cpu::local(&irq);
        vm.activate(cpu);
        task::load_user_fpu(cpu);
        let fsgsbase = super::cpu::fsgsbase();
        if fsgsbase {
            // The registers hold what the last program on this CPU left
            // (read back when it came out), so most entries write nothing.
            let arch = &cpu.arch;
            // SAFETY: FSGSBASE is on, interrupts are masked (`irq`), and
            // both bases were checked to be canonical. The kernel uses
            // neither `FS` nor the user's `GS`.
            unsafe {
                if arch.user_fs_base.get() != self.fs_base {
                    regs::write_fs_base(self.fs_base);
                    arch.user_fs_base.set(self.fs_base);
                }
                if arch.user_gs_base.get() != self.gs_base {
                    regs::write_user_gs_base(self.gs_base);
                    arch.user_gs_base.set(self.gs_base);
                }
            }
        } else {
            // SAFETY: both bases were checked to be canonical. In kernel
            // mode the user's `GS` base lives in the "kernel GS base" MSR
            // until `swapgs`. Both are written on every entry: user code
            // can change them behind the kernel's back by loading a
            // segment selector, and reading them back costs as much.
            unsafe {
                regs::wrmsr(regs::MSR_FS_BASE, self.fs_base);
                regs::wrmsr(regs::MSR_KERNEL_GS_BASE, self.gs_base);
            }
        }

        // `sysretq` loses nothing when `rcx` and `r11` already hold what it
        // puts there.
        let sysret = self.rcx == self.rip && self.r11 == self.rflags;
        // SAFETY: interrupts are masked (`irq`), the instruction and stack
        // pointers were validated (`rip` below `USER_END`) and the flags
        // sanitised above, and `vm`, a user address space sharing the
        // kernel half, was just activated.
        let trapped = unsafe { user_enter(self, u64::from(sysret)) } != 0;
        if fsgsbase {
            // The program may have changed its bases (`WRFSBASE` is open to
            // it): what it left is its context's now, and the registers'.
            // SAFETY: FSGSBASE is on and interrupts are still masked.
            let (fs, gs) = unsafe { (regs::read_fs_base(), regs::read_user_gs_base()) };
            self.fs_base = fs;
            self.gs_base = gs;
            cpu.arch.user_fs_base.set(fs);
            cpu.arch.user_gs_base.set(gs);
        }

        // Still with interrupts masked, on whatever CPU the program ran.
        let reason = if !trapped {
            ReturnReason::Syscall
        } else if self.trap_vector < 32 && !super::trap::STRAY.contains(&self.trap_vector) {
            let vector = self.trap_vector as u8;
            ReturnReason::Exception {
                vector,
                error_code: self.trap_error,
                // Read before anything else can fault and overwrite it.
                fault_address: if vector == PAGE_FAULT {
                    regs::read_cr2()
                } else {
                    0
                },
            }
        } else {
            crate::irq::handle(self.trap_vector as u32);
            ReturnReason::Interrupted
        };
        task::preempt_if_needed();
        drop(irq);
        // A call stopped while its task ran a user program ends here.
        crate::recover::check_abort();
        reason
    }
}
