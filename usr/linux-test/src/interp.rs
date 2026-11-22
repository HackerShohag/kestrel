// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! A stand-in dynamic linker for the self-test: the interpreter that
//! `dynamic-test` names. The kernel loads it next to the program and
//! starts it first. It checks that the auxiliary vector says where it was
//! put (`AT_BASE`, compared with its own ELF header) and where the program
//! starts (`AT_ENTRY`), then jumps there with the stack as the kernel made
//! it, as a real dynamic linker does once it has loaded the libraries. If
//! something is wrong it exits with 3 (`AT_BASE`) or 4 (no `AT_ENTRY`).
//! (`AT_PHDR` is not looked at: the test program's headers are in no
//! segment, so it has none.)
//!
//! It is position-independent (`ET_DYN`) and must run wherever it is put
//! without relocating itself, so it has no relocations at all, which the
//! linker checks (it refuses absolute addresses under `-pie` in code not
//! compiled position-independent). Hence assembly: Rust code built for
//! debugging takes absolute addresses of its panic locations.
//!
//! The steps, the same on both architectures: from the stack pointer,
//! skip the argument count and the argument pointers and their zero, then
//! the environment pointers up to their zero; read the auxiliary vector's
//! (type, value) pairs up to type 0, keeping `AT_BASE` (7) and `AT_ENTRY`
//! (9); take the address of `__ehdr_start` (the linker's
//! name for the ELF header, the first byte of the image) relative to the
//! instruction; compare; jump with the stack pointer untouched, or
//! `exit_group`. On x86-64 `rdx` is cleared before the jump: at a
//! program's entry it holds a function for `atexit`, and there is none.

#![no_std]
#![no_main]

use core::arch::{asm, global_asm};

#[cfg(target_arch = "x86_64")]
global_asm!(
    ".section .text.entry, \"ax\"",
    ".globl _start",
    "_start:",
    "mov rsi, rsp",
    "mov rcx, [rsi]",
    "lea rsi, [rsi + rcx * 8 + 16]",
    "1:",
    "mov rax, [rsi]",
    "add rsi, 8",
    "test rax, rax",
    "jnz 1b",
    "xor r8d, r8d",
    "xor r9d, r9d",
    "2:",
    "mov rax, [rsi]",
    "test rax, rax",
    "jz 3f",
    "mov rdx, [rsi + 8]",
    "cmp rax, 7",
    "cmove r8, rdx",
    "cmp rax, 9",
    "cmove r9, rdx",
    "add rsi, 16",
    "jmp 2b",
    "3:",
    "lea rax, [rip + __ehdr_start]",
    "mov edi, 3",
    "cmp r8, rax",
    "jne 9f",
    "mov edi, 4",
    "test r9, r9",
    "jz 9f",
    "xor edx, edx",
    "jmp r9",
    "9:",
    "mov eax, 231",
    "syscall",
);

#[cfg(target_arch = "aarch64")]
global_asm!(
    ".section .text.entry, \"ax\"",
    ".globl _start",
    "_start:",
    "mov x1, sp",
    "ldr x2, [x1]",
    "add x1, x1, x2, lsl #3",
    "add x1, x1, #16",
    "1:",
    "ldr x3, [x1], #8",
    "cbnz x3, 1b",
    "mov x4, xzr",
    "mov x5, xzr",
    "2:",
    "ldp x3, x7, [x1], #16",
    "cbz x3, 3f",
    "cmp x3, #7",
    "csel x4, x7, x4, eq",
    "cmp x3, #9",
    "csel x5, x7, x5, eq",
    "b 2b",
    "3:",
    "adrp x8, __ehdr_start",
    "add x8, x8, :lo12:__ehdr_start",
    "mov x0, #3",
    "cmp x4, x8",
    "b.ne 9f",
    "mov x0, #4",
    "cbz x5, 9f",
    "mov x0, xzr",
    "br x5",
    "9:",
    "mov x8, #94",
    "svc #0",
);

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    // SAFETY: `exit_group` does not return and touches no memory.
    #[cfg(target_arch = "x86_64")]
    unsafe {
        asm!("syscall", in("rax") 231u64, in("rdi") 5u64, options(noreturn, nostack));
    }
    // SAFETY: as above.
    #[cfg(target_arch = "aarch64")]
    unsafe {
        asm!("svc #0", in("x8") 94u64, in("x0") 5u64, options(noreturn, nostack));
    }
}
