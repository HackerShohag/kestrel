// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! A static Linux program that exercises the Linux ABI. It talks to the
//! kernel through Linux system calls only, so it runs on Linux as well.
//!
//! With no special first argument it runs every check, prints `ok NAME` or
//! `FAIL NAME: what`, and exits with the number of failures after a last
//! line `linux-test: N failures` (or `all passed`). `segv` writes to an
//! unmapped address; `exit N` exits with N; `read` reads a line from the
//! terminal on standard input and prints it after `got: `.

#![no_std]
#![no_main]

use core::arch::{asm, global_asm};

#[cfg(target_arch = "x86_64")]
mod nr {
    pub const READ: u64 = 0;
    pub const WRITE: u64 = 1;
    pub const CLOSE: u64 = 3;
    pub const LSEEK: u64 = 8;
    pub const MMAP: u64 = 9;
    pub const MPROTECT: u64 = 10;
    pub const MUNMAP: u64 = 11;
    pub const BRK: u64 = 12;
    pub const IOCTL: u64 = 16;
    pub const DUP3: u64 = 292;
    pub const NANOSLEEP: u64 = 35;
    pub const EXIT_GROUP: u64 = 231;
    pub const UNAME: u64 = 63;
    pub const FCNTL: u64 = 72;
    pub const GETCWD: u64 = 79;
    pub const CHDIR: u64 = 80;
    pub const ARCH_PRCTL: u64 = 158;
    pub const GETDENTS64: u64 = 217;
    pub const CLOCK_GETTIME: u64 = 228;
    pub const OPENAT: u64 = 257;
    pub const MKDIRAT: u64 = 258;
    pub const NEWFSTATAT: u64 = 262;
    pub const UNLINKAT: u64 = 263;
    pub const READLINKAT: u64 = 267;
    pub const GETRANDOM: u64 = 318;
    pub const MODE_OFFSET: usize = 24;
}

#[cfg(target_arch = "aarch64")]
mod nr {
    pub const READ: u64 = 63;
    pub const WRITE: u64 = 64;
    pub const CLOSE: u64 = 57;
    pub const LSEEK: u64 = 62;
    pub const MMAP: u64 = 222;
    pub const MPROTECT: u64 = 226;
    pub const MUNMAP: u64 = 215;
    pub const BRK: u64 = 214;
    pub const IOCTL: u64 = 29;
    pub const DUP3: u64 = 24;
    pub const NANOSLEEP: u64 = 101;
    pub const EXIT_GROUP: u64 = 94;
    pub const UNAME: u64 = 160;
    pub const FCNTL: u64 = 25;
    pub const GETCWD: u64 = 17;
    pub const CHDIR: u64 = 49;
    pub const ARCH_PRCTL: u64 = u64::MAX;
    pub const GETDENTS64: u64 = 61;
    pub const CLOCK_GETTIME: u64 = 113;
    pub const OPENAT: u64 = 56;
    pub const MKDIRAT: u64 = 34;
    pub const NEWFSTATAT: u64 = 79;
    pub const UNLINKAT: u64 = 35;
    pub const READLINKAT: u64 = 78;
    pub const GETRANDOM: u64 = 278;
    pub const MODE_OFFSET: usize = 16;
}

const AT_FDCWD: u64 = -100i64 as u64;
#[cfg(target_arch = "x86_64")]
const O_DIRECTORY: u64 = 0o200000;
#[cfg(target_arch = "aarch64")]
const O_DIRECTORY: u64 = 0o40000;

fn syscall(number: u64, args: [u64; 6]) -> i64 {
    let result: i64;
    // SAFETY: a system call; what it does to memory is the kernel's to
    // check.
    #[cfg(target_arch = "x86_64")]
    unsafe {
        asm!("syscall", inlateout("rax") number as i64 => result,
             in("rdi") args[0], in("rsi") args[1], in("rdx") args[2],
             in("r10") args[3], in("r8") args[4], in("r9") args[5],
             lateout("rcx") _, lateout("r11") _, options(nostack));
    }
    // SAFETY: as above.
    #[cfg(target_arch = "aarch64")]
    unsafe {
        asm!("svc #0", in("x8") number,
             inlateout("x0") args[0] as i64 => result,
             in("x1") args[1], in("x2") args[2], in("x3") args[3],
             in("x4") args[4], in("x5") args[5], options(nostack));
    }
    result
}

fn call(number: u64, a: u64, b: u64, c: u64) -> i64 {
    syscall(number, [a, b, c, 0, 0, 0])
}

fn write(fd: u64, bytes: &[u8]) -> i64 {
    call(nr::WRITE, fd, bytes.as_ptr() as u64, bytes.len() as u64)
}

fn print(text: &str) {
    write(1, text.as_bytes());
}

fn print_number(mut value: u64) {
    let mut digits = [0u8; 20];
    let mut at = digits.len();
    loop {
        at -= 1;
        digits[at] = b'0' + (value % 10) as u8;
        value /= 10;
        if value == 0 {
            break;
        }
    }
    write(1, &digits[at..]);
}

fn exit(code: u64) -> ! {
    loop {
        // `exit_group` does not come back; if it did, try again.
        call(nr::EXIT_GROUP, code, 0, 0);
    }
}

/// A C string as a byte slice, up to its NUL.
fn c_string<'a>(pointer: *const u8) -> &'a [u8] {
    let mut len = 0;
    // SAFETY: the kernel put NUL-terminated strings at these addresses.
    while unsafe { *pointer.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: as above, `len` bytes are readable.
    unsafe { core::slice::from_raw_parts(pointer, len) }
}

struct Checks {
    failures: u64,
}

impl Checks {
    fn check(&mut self, name: &str, ok: bool, what: &str) {
        if ok {
            print("ok ");
            print(name);
            print("\n");
        } else {
            self.failures += 1;
            print("FAIL ");
            print(name);
            print(": ");
            print(what);
            print("\n");
        }
    }
}

fn path(text: &str, buffer: &mut [u8; 128]) -> u64 {
    buffer[..text.len()].copy_from_slice(text.as_bytes());
    buffer[text.len()] = 0;
    buffer.as_ptr() as u64
}

fn open(text: &str, flags: u64, mode: u64) -> i64 {
    let mut buffer = [0; 128];
    syscall(
        nr::OPENAT,
        [AT_FDCWD, path(text, &mut buffer), flags, mode, 0, 0],
    )
}

fn stat(text: &str, out: &mut [u8; 160]) -> i64 {
    let mut buffer = [0; 128];
    syscall(
        nr::NEWFSTATAT,
        [
            AT_FDCWD,
            path(text, &mut buffer),
            out.as_mut_ptr() as u64,
            0,
            0,
            0,
        ],
    )
}

fn monotonic() -> u64 {
    let mut time = [0u64; 2];
    call(nr::CLOCK_GETTIME, 1, time.as_mut_ptr() as u64, 0);
    time[0] * 1_000_000_000 + time[1]
}

#[unsafe(no_mangle)]
extern "C" fn program_main(stack: *const u64) -> ! {
    // SAFETY: the kernel laid the stack out as Linux does: argc, the
    // argument pointers, a null, the environment pointers, a null, then
    // the auxiliary vector.
    let argc = unsafe { *stack } as usize;
    let argument = |index: usize| c_string(unsafe { *stack.add(1 + index) } as *const u8);
    if argc >= 2 && argument(1) == b"segv" {
        // SAFETY: deliberately not safe: the kernel has to kill us.
        unsafe { (0x10 as *mut u64).write_volatile(1) };
        exit(100);
    }
    if argc >= 2 && argument(1) == b"read" {
        // Standard input is a terminal: its settings read back, canonical.
        let mut termios = [0u8; 36];
        let terminal = call(nr::IOCTL, 0, 0x5401, termios.as_mut_ptr() as u64) == 0;
        let canonical = u32::from_le_bytes(termios[12..16].try_into().unwrap()) & 2 != 0;
        let mut line = [0u8; 128];
        let read = call(nr::READ, 0, line.as_mut_ptr() as u64, 128);
        if !terminal || !canonical || read <= 0 {
            print("read: standard input is not a canonical terminal\n");
            exit(1);
        }
        print("got: ");
        write(1, &line[..read as usize]);
        exit(0);
    }
    if argc >= 3 && argument(1) == b"exit" {
        let code = argument(2)
            .iter()
            .fold(0, |sum, &digit| sum * 10 + u64::from(digit - b'0'));
        exit(code);
    }

    let mut checks = Checks { failures: 0 };
    checks.check(
        "arguments",
        argc == 3 && argument(1) == b"hello" && argument(2) == b"world",
        "argv is not [_, hello, world]",
    );
    let mut index = 1 + argc + 1;
    let mut home = false;
    // SAFETY: as above.
    while unsafe { *stack.add(index) } != 0 {
        home |= c_string(unsafe { *stack.add(index) } as *const u8) == b"HOME=/";
        index += 1;
    }
    checks.check("environment", home, "no HOME=/");
    index += 1;
    let (mut page_size, mut random, mut entry) = (0, 0, 0);
    loop {
        // SAFETY: as above.
        let (key, value) = unsafe { (*stack.add(index), *stack.add(index + 1)) };
        match key {
            0 => break,
            6 => page_size = value,
            9 => entry = value,
            25 => random = value,
            _ => {}
        }
        index += 2;
    }
    checks.check(
        "auxiliary vector",
        page_size == 4096 && random != 0 && entry == _start as *const () as u64,
        "AT_PAGESZ, AT_RANDOM or AT_ENTRY is wrong",
    );

    // The heap.
    let start = call(nr::BRK, 0, 0, 0) as u64;
    let grown = call(nr::BRK, start + 100_000, 0, 0) as u64;
    let heap = start as *mut u8;
    // SAFETY: the kernel just gave us these bytes.
    let filled = unsafe {
        heap.write_volatile(1);
        heap.add(99_999).write_volatile(2);
        heap.read_volatile() == 1 && heap.add(99_999).read_volatile() == 2
    };
    let shrunk = call(nr::BRK, start, 0, 0) as u64;
    checks.check(
        "brk",
        grown == start + 100_000 && filled && shrunk == start,
        "the heap did not grow and shrink",
    );

    // Anonymous memory, touched at both ends, then returned.
    let size = 4 << 20;
    let mapped = syscall(nr::MMAP, [0, size, 3, 0x22, u64::MAX, 0]);
    let mut good = mapped > 0 && (mapped as u64).is_multiple_of(4096);
    if good {
        let memory = mapped as *mut u8;
        // SAFETY: mapped readable and writable just now.
        unsafe {
            memory.write_volatile(7);
            memory.add(size as usize - 1).write_volatile(9);
            good &=
                memory.read_volatile() == 7 && memory.add(size as usize - 1).read_volatile() == 9;
        }
        good &= call(nr::MUNMAP, mapped as u64, size, 0) == 0;
    }
    checks.check("mmap", good, "anonymous memory did not work");

    let page = syscall(nr::MMAP, [0, 4096, 3, 0x22, u64::MAX, 0]);
    // SAFETY: mapped writable, then made read-only; only read afterwards.
    let protected = page > 0
        && unsafe {
            (page as *mut u8).write_volatile(5);
            call(nr::MPROTECT, page as u64, 4096, 1) == 0
                && (page as *const u8).read_volatile() == 5
        };
    checks.check("mprotect", protected, "a page could not be made read-only");

    // Files.
    let fd = open("/etc/hostname", 0, 0);
    let mut text = [0u8; 32];
    let read = if fd >= 0 {
        call(nr::READ, fd as u64, text.as_mut_ptr() as u64, 32)
    } else {
        -1
    };
    let end = if fd >= 0 {
        call(nr::LSEEK, fd as u64, 0, 2)
    } else {
        -1
    };
    checks.check(
        "open and read",
        read == 8
            && &text[..8] == b"kestrel\n"
            && end == 8
            && call(nr::CLOSE, fd as u64, 0, 0) == 0,
        "/etc/hostname does not read back",
    );

    let mut buffer = [0; 128];
    let made = call(nr::MKDIRAT, AT_FDCWD, path("/tmp-lt", &mut buffer), 0o755);
    let file = open("/tmp-lt/f", 0o1101, 0o644);
    let written = if file >= 0 {
        write(file as u64, b"abc")
    } else {
        -1
    };
    call(nr::CLOSE, file as u64, 0, 0);
    let mut status = [0u8; 160];
    let found = stat("/tmp-lt/f", &mut status);
    let size_ok = u64::from_le_bytes(status[48..56].try_into().unwrap()) == 3;
    let mode = u32::from_le_bytes(
        status[nr::MODE_OFFSET..nr::MODE_OFFSET + 4]
            .try_into()
            .unwrap(),
    );
    let removed = call(nr::UNLINKAT, AT_FDCWD, path("/tmp-lt/f", &mut buffer), 0) == 0
        && call(nr::UNLINKAT, AT_FDCWD, path("/tmp-lt", &mut buffer), 0x200) == 0;
    checks.check(
        "create, stat, remove",
        made == 0 && written == 3 && found == 0 && size_ok && mode == 0o100644 && removed,
        "a file did not go through its life",
    );

    let directory = open("/etc", O_DIRECTORY, 0);
    let mut entries = [0u8; 512];
    let got = call(
        nr::GETDENTS64,
        directory as u64,
        entries.as_mut_ptr() as u64,
        512,
    );
    let mut seen = false;
    let mut at = 0;
    while at < got.max(0) as usize {
        let length = u16::from_le_bytes([entries[at + 16], entries[at + 17]]) as usize;
        seen |= c_string(entries[at + 19..].as_ptr()) == b"hostname";
        at += length;
    }
    checks.check("getdents64", seen, "/etc does not list hostname");

    let mut cwd = [0u8; 64];
    let root = call(nr::GETCWD, cwd.as_mut_ptr() as u64, 64, 0) == 2 && cwd[..2] == *b"/\0";
    let moved = call(nr::CHDIR, path("/etc", &mut buffer), 0, 0) == 0;
    let there = call(nr::GETCWD, cwd.as_mut_ptr() as u64, 64, 0) == 5 && cwd[..5] == *b"/etc\0";
    let relative = open("hostname", 0, 0) >= 0;
    call(nr::CHDIR, path("/", &mut buffer), 0, 0);
    checks.check(
        "getcwd and chdir",
        root && moved && there && relative,
        "the working directory is wrong",
    );

    let mut link = [0u8; 64];
    let len = syscall(
        nr::READLINKAT,
        [
            AT_FDCWD,
            path("/bin/sh", &mut buffer),
            link.as_mut_ptr() as u64,
            64,
            0,
            0,
        ],
    );
    checks.check(
        "readlink",
        len == 15 && &link[..15] == b"../etc/hostname",
        "/bin/sh does not point at ../etc/hostname",
    );

    let mut name = [0u8; 6 * 65];
    let named = call(nr::UNAME, name.as_mut_ptr() as u64, 0, 0) == 0;
    #[cfg(target_arch = "x86_64")]
    let machine: &[u8] = b"x86_64";
    #[cfg(target_arch = "aarch64")]
    let machine: &[u8] = b"aarch64";
    checks.check(
        "uname",
        named
            && c_string(name.as_ptr()) == b"Linux"
            && c_string(name[4 * 65..].as_ptr()) == machine,
        "uname is wrong",
    );

    let before = monotonic();
    let pause = [0u64, 10_000_000];
    let slept = call(nr::NANOSLEEP, pause.as_ptr() as u64, 0, 0) == 0;
    let after = monotonic();
    checks.check(
        "clock and sleep",
        slept && after >= before + 10_000_000,
        "10 ms of sleep did not pass on the clock",
    );

    let mut bytes = [0u8; 16];
    let random_ok = call(nr::GETRANDOM, bytes.as_mut_ptr() as u64, 16, 0) == 16 && bytes != [0; 16];
    checks.check("getrandom", random_ok, "no random bytes");

    let copied =
        call(nr::DUP3, 1, 10, 0) == 10 && write(10, b"") == 0 && call(nr::FCNTL, 10, 1, 0) == 0;
    checks.check(
        "dup3 and fcntl",
        copied,
        "descriptor 10 is not standard output",
    );
    checks.check(
        "ioctl",
        call(nr::IOCTL, 1, 0x5401, buffer.as_mut_ptr() as u64) == -25,
        "standard output claims to be a terminal",
    );
    checks.check(
        "unknown call",
        call(9999, 0, 0, 0) == -38,
        "an unknown call did not fail with ENOSYS",
    );

    #[cfg(target_arch = "x86_64")]
    {
        static mut TLS: [u64; 2] = [0x7E57_0001, 0];
        let base = &raw mut TLS as u64;
        let set = call(nr::ARCH_PRCTL, 0x1002, base, 0) == 0;
        let value: u64;
        // SAFETY: reads the first word of the thread-local block just set.
        unsafe { asm!("mov {}, fs:[0]", out(reg) value) };
        checks.check(
            "thread pointer",
            set && value == 0x7E57_0001,
            "%fs does not point at the TLS block",
        );
    }
    let _ = nr::ARCH_PRCTL;

    print("linux-test: ");
    if checks.failures == 0 {
        print("all passed\n");
    } else {
        print_number(checks.failures);
        print(" failures\n");
    }
    exit(checks.failures)
}

// The entry point: hand the stack pointer, where argc is, to Rust.
#[cfg(target_arch = "x86_64")]
global_asm!(
    ".globl _start",
    "_start:",
    "mov rdi, rsp",
    "and rsp, -16",
    "call program_main",
    "ud2",
);

#[cfg(target_arch = "aarch64")]
global_asm!(
    ".globl _start",
    "_start:",
    "mov x0, sp",
    "bl program_main",
    "brk #0",
);

unsafe extern "C" {
    fn _start();
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    print("linux-test: panic\n");
    exit(99)
}
