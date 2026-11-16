// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! A Tier 2 domain for the self-test.
//!
//! This program is not part of the kernel: it runs at user privilege, in
//! an address space of its own, and the kernel trusts it with nothing.
//! That is what Tier 2 is for (code still being translated, experimental
//! code): it may use `unsafe` and may be wrong, and the worst it can do is
//! end itself.
//!
//! It serves requests in a loop. The kernel hands it a request in the
//! argument registers of its `RECEIVE` system call and takes the reply
//! from the next one. Bulk data goes through the mailbox, a page the
//! kernel maps at `MAILBOX`. The interface (`kestrel_domain::tier2`):
//!
//! | Number | System call | Arguments | Returns |
//! | --- | --- | --- | --- |
//! | 1 | `RECEIVE` | the reply to the last request (4 words) | the next request (4 words) |
//! | 2 | `LOG` | address and length of a message | 0 |
//! | 3 | `EXIT` | a code | does not return |
//!
//! The requests this program serves are the operations below; some of
//! them fail on purpose, each in a way a bad driver could.

#![no_std]
#![no_main]

use core::arch::{asm, global_asm};
use core::panic::PanicInfo;

/// Where the kernel maps the mailbox.
const MAILBOX: usize = 0x1000_0000;
const PAGE: usize = 4096;

const RECEIVE: u64 = 1;
const LOG: u64 = 2;
const EXIT: u64 = 3;

/// Make a system call with four arguments; returns the argument registers
/// as the kernel left them.
fn syscall(number: u64, mut words: [u64; 4]) -> [u64; 4] {
    // SAFETY: a system call is the program's way to the kernel; the kernel
    // validates everything it is given.
    unsafe {
        #[cfg(target_arch = "x86_64")]
        asm!("syscall", inout("rax") number => _, inout("rdi") words[0], inout("rsi") words[1],
             inout("rdx") words[2], inout("r10") words[3], out("rcx") _, out("r11") _,
             options(nostack));
        #[cfg(target_arch = "aarch64")]
        asm!("svc #0", inout("x8") number => _, inout("x0") words[0], inout("x1") words[1],
             inout("x2") words[2], inout("x3") words[3], options(nostack));
    }
    words
}

fn log(message: &str) {
    syscall(LOG, [message.as_ptr() as u64, message.len() as u64, 0, 0]);
}

/// The mailbox, as a byte slice.
fn mailbox() -> &'static mut [u8] {
    // SAFETY: the kernel maps one page of read-write memory at `MAILBOX`
    // before the program starts, and only this program uses it while it
    // handles a request.
    unsafe { core::slice::from_raw_parts_mut(MAILBOX as *mut u8, PAGE) }
}

/// The operations the program serves: the first word of a request.
mod op {
    pub const ADD: u64 = 1;
    pub const CHECKSUM: u64 = 2;
    pub const WRITE_NULL: u64 = 3;
    pub const SPIN: u64 = 4;
    pub const READ_KERNEL: u64 = 5;
    pub const LOG: u64 = 6;
    pub const PRIVILEGED: u64 = 7;
    pub const COUNT: u64 = 8;
    pub const EXIT: u64 = 9;
}

/// State that lives as long as the program: lost when it is killed.
static mut REQUESTS: u64 = 0;

fn serve(request: [u64; 4]) -> [u64; 4] {
    // SAFETY: the program has one thread.
    let count = unsafe {
        REQUESTS += 1;
        REQUESTS
    };
    match request[0] {
        op::ADD => [request[1].wrapping_add(request[2]), 0, 0, 0],
        // Sum and reverse the bytes the kernel put into the mailbox.
        op::CHECKSUM => {
            let len = (request[1] as usize).min(PAGE);
            let data = &mut mailbox()[..len];
            let sum = data.iter().map(|&byte| byte as u64).sum();
            data.reverse();
            [sum, len as u64, 0, 0]
        }
        // SAFETY: none: this is the bug a bad driver has.
        op::WRITE_NULL => unsafe {
            (core::ptr::null_mut::<u64>()).write_volatile(request[1]);
            [0; 4]
        },
        op::SPIN => loop {
            core::hint::spin_loop();
        },
        // SAFETY: none: an attempt to read the kernel's memory.
        op::READ_KERNEL => unsafe {
            let value = (request[1] as *const u64).read_volatile();
            [value, 0, 0, 0]
        },
        op::LOG => {
            log("hello from a Tier 2 domain");
            [0; 4]
        }
        // An instruction only the kernel may execute.
        op::PRIVILEGED => {
            // SAFETY: none: this must be refused.
            unsafe {
                #[cfg(target_arch = "x86_64")]
                asm!("cli");
                #[cfg(target_arch = "aarch64")]
                asm!("msr daifset, #2");
            }
            [0; 4]
        }
        op::COUNT => [count, 0, 0, 0],
        op::EXIT => {
            syscall(EXIT, [request[1], 0, 0, 0]);
            [0; 4]
        }
        _ => [u64::MAX, 0, 0, 0],
    }
}

#[unsafe(no_mangle)]
extern "C" fn program_main() -> ! {
    log("ready");
    // The first `RECEIVE` reports that the program is ready.
    let mut reply = [0; 4];
    loop {
        let request = syscall(RECEIVE, reply);
        reply = serve(request);
    }
}

// The entry point: the stack is set up by the kernel; clear the frame
// pointer and call into Rust.
#[cfg(target_arch = "x86_64")]
global_asm!(
    ".section .text.entry, \"ax\"",
    ".global _start",
    "_start:",
    "    xor ebp, ebp",
    "    call {main}",
    "    ud2",
    main = sym program_main,
);
#[cfg(target_arch = "aarch64")]
global_asm!(
    ".section .text.entry, \"ax\"",
    ".global _start",
    "_start:",
    "    mov x29, xzr",
    "    mov x30, xzr",
    "    bl {main}",
    "    brk #1",
    main = sym program_main,
);

#[panic_handler]
fn panic(_: &PanicInfo) -> ! {
    syscall(EXIT, [0xDEAD, 0, 0, 0]);
    loop {}
}
