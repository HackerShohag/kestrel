// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! A program that names an interpreter (`PT_INTERP`, the path of
//! `dynamic-interp` in the initramfs), for the self-test: the kernel has
//! to start the interpreter, which comes here. It exits with 0 if the
//! auxiliary vector says an interpreter was loaded (`AT_BASE`, above the
//! program) and that this is the program's entry (`AT_ENTRY`); 1 or 2 if
//! not.

#![no_std]
#![no_main]

use core::arch::{asm, global_asm};

const AT_BASE: u64 = 7;
const AT_ENTRY: u64 = 9;

#[cfg(target_arch = "x86_64")]
global_asm!(
    ".section .text.entry, \"ax\"",
    ".globl _start",
    "_start:",
    "mov rdi, rsp",
    "call {start}",
    start = sym start,
);

#[cfg(target_arch = "aarch64")]
global_asm!(
    ".section .text.entry, \"ax\"",
    ".globl _start",
    "_start:",
    "mov x0, sp",
    "bl {start}",
    start = sym start,
);

unsafe extern "C" {
    fn _start();
}

fn exit(code: u64) -> ! {
    // SAFETY: `exit_group` does not return and touches no memory.
    #[cfg(target_arch = "x86_64")]
    unsafe {
        asm!("syscall", in("rax") 231u64, in("rdi") code, options(noreturn, nostack));
    }
    // SAFETY: as above.
    #[cfg(target_arch = "aarch64")]
    unsafe {
        asm!("svc #0", in("x8") 94u64, in("x0") code, options(noreturn, nostack));
    }
}

extern "C" fn start(stack: *const u64) -> ! {
    // SAFETY: the stack is as the kernel made it; see `interp.rs`.
    let (base, entry) = unsafe {
        let mut at = stack.add(1 + *stack as usize + 1);
        while *at != 0 {
            at = at.add(1);
        }
        at = at.add(1);
        let (mut base, mut entry) = (0, 0);
        while *at != 0 {
            match *at {
                AT_BASE => base = *at.add(1),
                AT_ENTRY => entry = *at.add(1),
                _ => {}
            }
            at = at.add(2);
        }
        (base, entry)
    };
    if base <= _start as *const () as u64 {
        exit(1);
    }
    if entry != _start as *const () as u64 {
        exit(2);
    }
    exit(0)
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    exit(5)
}
