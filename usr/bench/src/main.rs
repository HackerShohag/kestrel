// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Times what a kernel does for a program: system calls, signals,
//! processes, memory, pipes, sockets and files. It uses Linux system calls
//! only, so that `cargo xtask bench` runs the same program on Linux and on
//! Kestrel.
//!
//! For each test it prints `UBENCH NAME BYTES MEDIAN MIN MAX`: the bytes
//! one operation moves (0 if the test is about time) and picoseconds per
//! operation over [`SAMPLES`] samples. An argument runs only the tests
//! with it in their name; `nop` exits at once (what the exec test runs).
//! It needs a writable `/tmp`, `/dev/zero` and `/dev/null`.

#![no_std]
#![no_main]

use core::arch::{asm, global_asm};
use core::ffi::CStr;

#[cfg(target_arch = "x86_64")]
mod nr {
    pub const READ: u64 = 0;
    pub const WRITE: u64 = 1;
    pub const CLOSE: u64 = 3;
    pub const LSEEK: u64 = 8;
    pub const MMAP: u64 = 9;
    pub const MUNMAP: u64 = 11;
    pub const RT_SIGACTION: u64 = 13;
    pub const GETPID: u64 = 39;
    pub const SOCKET: u64 = 41;
    pub const CONNECT: u64 = 42;
    pub const BIND: u64 = 49;
    pub const LISTEN: u64 = 50;
    pub const GETSOCKNAME: u64 = 51;
    pub const SOCKETPAIR: u64 = 53;
    pub const SETSOCKOPT: u64 = 54;
    pub const CLONE: u64 = 56;
    pub const EXECVE: u64 = 59;
    pub const WAIT4: u64 = 61;
    pub const KILL: u64 = 62;
    pub const GETPPID: u64 = 110;
    pub const SCHED_SETAFFINITY: u64 = 203;
    pub const CLOCK_GETTIME: u64 = 228;
    pub const EXIT_GROUP: u64 = 231;
    pub const OPENAT: u64 = 257;
    pub const NEWFSTATAT: u64 = 262;
    pub const UNLINKAT: u64 = 263;
    pub const ACCEPT4: u64 = 288;
    pub const PIPE2: u64 = 293;
}

#[cfg(target_arch = "aarch64")]
mod nr {
    pub const READ: u64 = 63;
    pub const WRITE: u64 = 64;
    pub const CLOSE: u64 = 57;
    pub const LSEEK: u64 = 62;
    pub const MMAP: u64 = 222;
    pub const MUNMAP: u64 = 215;
    pub const RT_SIGACTION: u64 = 134;
    pub const GETPID: u64 = 172;
    pub const SOCKET: u64 = 198;
    pub const CONNECT: u64 = 203;
    pub const BIND: u64 = 200;
    pub const LISTEN: u64 = 201;
    pub const GETSOCKNAME: u64 = 204;
    pub const SOCKETPAIR: u64 = 199;
    pub const SETSOCKOPT: u64 = 208;
    pub const CLONE: u64 = 220;
    pub const EXECVE: u64 = 221;
    pub const WAIT4: u64 = 260;
    pub const KILL: u64 = 129;
    pub const GETPPID: u64 = 173;
    pub const SCHED_SETAFFINITY: u64 = 122;
    pub const CLOCK_GETTIME: u64 = 113;
    pub const EXIT_GROUP: u64 = 94;
    pub const OPENAT: u64 = 56;
    pub const NEWFSTATAT: u64 = 79;
    pub const UNLINKAT: u64 = 35;
    pub const ACCEPT4: u64 = 242;
    pub const PIPE2: u64 = 59;
}

const AT_FDCWD: u64 = -100i64 as u64;
const O_RDWR: u64 = 2;
const O_CREAT: u64 = 0o100;
const SIGCHLD: u64 = 17;
const SIGUSR1: u64 = 10;
const SA_RESTORER: u64 = 0x0400_0000;
const PROT_READ_WRITE: u64 = 3;
const MAP_PRIVATE_ANONYMOUS: u64 = 0x22;
const AF_UNIX: u64 = 1;
const AF_INET: u64 = 2;
const SOCK_STREAM: u64 = 1;

const PAGE: u64 = 4096;
/// What the bandwidth tests move at a time.
const CHUNK: usize = 64 << 10;
/// The file the tmpfs tests read and write.
const FILE_BYTES: u64 = 16 << 20;

/// Samples of each test, and how long each lasts at least.
const SAMPLES: usize = 11;
const SAMPLE_NS: u64 = 20_000_000;

/// How many processes the parallel tests run, each on a CPU of its own.
const PARALLEL: u64 = 4;

static mut BUFFER: [u8; CHUNK] = [0; CHUNK];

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

/// A system call that has to work: without it, the test measures nothing.
fn must(what: &str, result: i64) -> u64 {
    if result < 0 {
        print("bench: ");
        print(what);
        print(" failed with ");
        print_number(result.unsigned_abs());
        print("\n");
        exit(1);
    }
    result as u64
}

fn exit(code: u64) -> ! {
    loop {
        call(nr::EXIT_GROUP, code, 0, 0);
    }
}

fn print(text: &str) {
    call(nr::WRITE, 1, text.as_ptr() as u64, text.len() as u64);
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
    let digits = &digits[at..];
    call(nr::WRITE, 1, digits.as_ptr() as u64, digits.len() as u64);
}

fn now() -> u64 {
    let mut time = [0u64; 2];
    call(nr::CLOCK_GETTIME, 1, time.as_mut_ptr() as u64, 0);
    time[0] * 1_000_000_000 + time[1]
}

fn buffer() -> u64 {
    &raw mut BUFFER as u64
}

fn open(path: &CStr, flags: u64) -> u64 {
    must(
        path.to_str().unwrap_or("open"),
        syscall(
            nr::OPENAT,
            [AT_FDCWD, path.as_ptr() as u64, flags, 0o600, 0, 0],
        ),
    )
}

fn close(fd: u64) {
    call(nr::CLOSE, fd, 0, 0);
}

/// Move exactly `len` bytes with `number` (read or write).
fn whole(number: u64, fd: u64, len: usize) {
    let mut done = 0;
    while done < len {
        let moved = call(number, fd, buffer() + done as u64, (len - done) as u64);
        if moved <= 0 {
            print("bench: a transfer ended early\n");
            exit(1);
        }
        done += moved as usize;
    }
}

/// Run `child` in a new process.
fn fork(child: impl FnOnce()) -> u64 {
    let pid = must("clone", syscall(nr::CLONE, [SIGCHLD, 0, 0, 0, 0, 0]));
    if pid == 0 {
        child();
        exit(0);
    }
    pid
}

fn wait(pid: u64) {
    let mut status = 0u32;
    must("wait4", call(nr::WAIT4, pid, &raw mut status as u64, 0));
    if status != 0 {
        print("bench: a child failed\n");
        exit(1);
    }
}

/// Keep this process on `cpu`.
fn pin(cpu: u64) {
    let mask = 1u64 << cpu;
    must(
        "sched_setaffinity",
        call(nr::SCHED_SETAFFINITY, 0, 8, &raw const mask as u64),
    );
}

fn pair(number: u64, args: [u64; 4]) -> (u64, u64) {
    let mut fds = [0i32; 2];
    let at = fds.as_mut_ptr() as u64;
    must(
        "a pair of descriptors",
        if number == nr::PIPE2 {
            call(number, at, 0, 0)
        } else {
            syscall(number, [args[0], args[1], args[2], at, 0, 0])
        },
    );
    (fds[0] as u64, fds[1] as u64)
}

fn pipe() -> (u64, u64) {
    pair(nr::PIPE2, [0; 4])
}

fn unix_pair() -> (u64, u64) {
    pair(nr::SOCKETPAIR, [AF_UNIX, SOCK_STREAM, 0, 0])
}

/// Both ends of a TCP connection over the loopback interface.
fn tcp_pair() -> (u64, u64) {
    // sockaddr_in: 127.0.0.1, any port.
    let mut address = [0u8; 16];
    address[0] = AF_INET as u8;
    address[4..8].copy_from_slice(&[127, 0, 0, 1]);
    let at = address.as_mut_ptr() as u64;
    let listener = must("socket", call(nr::SOCKET, AF_INET, SOCK_STREAM, 0));
    must("bind", call(nr::BIND, listener, at, 16));
    must("listen", call(nr::LISTEN, listener, 1, 0));
    let mut len = 16u32;
    must(
        "getsockname",
        call(nr::GETSOCKNAME, listener, at, &raw mut len as u64),
    );
    let ours = must("socket", call(nr::SOCKET, AF_INET, SOCK_STREAM, 0));
    must("connect", call(nr::CONNECT, ours, at, 16));
    let theirs = must("accept4", call(nr::ACCEPT4, listener, 0, 0));
    close(listener);
    for fd in [ours, theirs] {
        // IPPROTO_TCP, TCP_NODELAY.
        let on = 1u32;
        must(
            "TCP_NODELAY",
            syscall(nr::SETSOCKOPT, [fd, 6, 1, &raw const on as u64, 4, 0]),
        );
    }
    (ours, theirs)
}

/// The time `body` takes.
fn time(body: impl FnOnce()) -> u64 {
    let start = now();
    body();
    now() - start
}

/// One byte there and back `count` times: from `out` to the other process,
/// which reads it from `their_in`, and back from `their_out` to `back`.
fn ping(count: u64, (back, their_out): (u64, u64), (their_in, out): (u64, u64), cpu: u64) -> u64 {
    let child = fork(|| {
        pin(cpu);
        for _ in 0..count + 1 {
            whole(nr::READ, their_in, 1);
            whole(nr::WRITE, their_out, 1);
        }
    });
    let round = || {
        whole(nr::WRITE, out, 1);
        whole(nr::READ, back, 1);
    };
    // Once untimed: the other process has to have started.
    round();
    let elapsed = time(|| (0..count).for_each(|_| round()));
    wait(child);
    for fd in [back, their_out, their_in, out] {
        close(fd);
    }
    elapsed
}

/// `count` chunks from `out` to another process that reads `into` and says
/// when it has them all.
fn stream(count: u64, (into, out): (u64, u64)) -> u64 {
    let (done, tell) = pipe();
    let child = fork(|| {
        pin(1);
        whole(nr::WRITE, tell, 1);
        for _ in 0..count {
            whole(nr::READ, into, CHUNK);
        }
        whole(nr::WRITE, tell, 1);
    });
    whole(nr::READ, done, 1);
    let elapsed = time(|| {
        for _ in 0..count {
            whole(nr::WRITE, out, CHUNK);
        }
        whole(nr::READ, done, 1);
    });
    wait(child);
    for fd in [into, out, done, tell] {
        close(fd);
    }
    elapsed
}

/// `body` in [`PARALLEL`] processes at once, each on its own CPU; they
/// start together, and the time is that until the last is done.
fn parallel(body: impl Fn(u64)) -> u64 {
    let (ready, tell) = pipe();
    let (start, go) = pipe();
    let mut children = [0; PARALLEL as usize];
    for (cpu, child) in (0..).zip(children.iter_mut()) {
        *child = fork(|| {
            pin(cpu);
            whole(nr::WRITE, tell, 1);
            whole(nr::READ, start, 1);
            body(cpu);
        });
    }
    whole(nr::READ, ready, PARALLEL as usize);
    let elapsed = time(|| {
        whole(nr::WRITE, go, PARALLEL as usize);
        children.into_iter().for_each(wait);
    });
    for fd in [ready, tell, start, go] {
        close(fd);
    }
    elapsed
}

fn map(len: u64) -> u64 {
    must(
        "mmap",
        syscall(
            nr::MMAP,
            [0, len, PROT_READ_WRITE, MAP_PRIVATE_ANONYMOUS, u64::MAX, 0],
        ),
    )
}

/// Write to `count` new pages, 16 MiB at a time.
fn touch(count: u64) {
    let mut left = count;
    while left > 0 {
        let pages = left.min(4096);
        let base = map(pages * PAGE);
        for page in 0..pages {
            // SAFETY: inside the mapping just made, which nothing else
            // uses.
            unsafe { ((base + page * PAGE) as *mut u8).write_volatile(1) };
        }
        call(nr::MUNMAP, base, pages * PAGE, 0);
        left -= pages;
    }
}

/// Make and remove an empty file `count` times.
fn create(count: u64, cpu: u64) {
    let mut path = *b"/tmp/bench-0\0";
    path[11] += cpu as u8;
    let at = path.as_ptr() as u64;
    for _ in 0..count {
        close(must(
            "creating a file",
            syscall(nr::OPENAT, [AT_FDCWD, at, O_CREAT | O_RDWR, 0o600, 0, 0]),
        ));
        must("unlinkat", call(nr::UNLINKAT, AT_FDCWD, at, 0));
    }
}

/// `count` chunks to or from a file of [`FILE_BYTES`], over and over.
fn file(count: u64, number: u64) -> u64 {
    let path = c"/tmp/bench-file";
    let fd = open(path, O_CREAT | O_RDWR);
    let chunks = FILE_BYTES / CHUNK as u64;
    for _ in 0..chunks {
        whole(nr::WRITE, fd, CHUNK);
    }
    let elapsed = time(|| {
        for chunk in 0..count {
            if chunk % chunks == 0 {
                call(nr::LSEEK, fd, 0, 0);
            }
            whole(number, fd, CHUNK);
        }
    });
    close(fd);
    call(nr::UNLINKAT, AT_FDCWD, path.as_ptr() as u64, 0);
    elapsed
}

/// Start `program` with `arguments` and wait for it, `count` times.
fn spawn(count: u64, program: &CStr, arguments: &[&CStr]) -> u64 {
    let mut argv = [0u64; 5];
    argv[0] = program.as_ptr() as u64;
    for (slot, argument) in argv[1..4].iter_mut().zip(arguments) {
        *slot = argument.as_ptr() as u64;
    }
    let none = [0u64; 1];
    time(|| {
        for _ in 0..count {
            wait(fork(|| {
                call(
                    nr::EXECVE,
                    program.as_ptr() as u64,
                    argv.as_ptr() as u64,
                    none.as_ptr() as u64,
                );
                print("bench: execve failed\n");
                exit(1);
            }));
        }
    })
}

extern "C" fn on_signal(_: i32) {}

fn signals(count: u64) -> u64 {
    let action = [
        on_signal as *const () as u64,
        SA_RESTORER,
        restorer as *const () as u64,
        0,
    ];
    must(
        "rt_sigaction",
        syscall(
            nr::RT_SIGACTION,
            [SIGUSR1, action.as_ptr() as u64, 0, 8, 0, 0],
        ),
    );
    let pid = call(nr::GETPID, 0, 0, 0) as u64;
    time(|| {
        for _ in 0..count {
            call(nr::KILL, pid, SIGUSR1, 0);
        }
    })
}

/// Work for the CPU alone, which both kernels must do equally fast: if this
/// test differs, the machines do.
fn compute(count: u64) -> u64 {
    let mut value = 0x9e37_79b9_7f4a_7c15u64;
    let elapsed = time(|| {
        for _ in 0..count * 1000 {
            value ^= value << 13;
            value ^= value >> 7;
            value ^= value << 17;
        }
    });
    core::hint::black_box(value);
    elapsed
}

/// A test: its name, the bytes an operation moves, and what does that many
/// operations and returns the nanoseconds they took.
struct Test {
    name: &'static str,
    bytes: u64,
    run: fn(u64) -> u64,
}

const fn latency(name: &'static str, run: fn(u64) -> u64) -> Test {
    Test {
        name,
        bytes: 0,
        run,
    }
}

const fn bandwidth(name: &'static str, run: fn(u64) -> u64) -> Test {
    Test {
        name,
        bytes: CHUNK as u64,
        run,
    }
}

const TESTS: &[Test] = &[
    latency("cpu-loop", compute),
    latency("syscall-null", |n| {
        time(|| {
            for _ in 0..n {
                call(nr::GETPPID, 0, 0, 0);
            }
        })
    }),
    latency("syscall-read", |n| {
        let fd = open(c"/dev/zero", 0);
        let elapsed = time(|| {
            for _ in 0..n {
                call(nr::READ, fd, buffer(), 1);
            }
        });
        close(fd);
        elapsed
    }),
    latency("syscall-write", |n| {
        let fd = open(c"/dev/null", 1);
        let elapsed = time(|| {
            for _ in 0..n {
                call(nr::WRITE, fd, buffer(), 1);
            }
        });
        close(fd);
        elapsed
    }),
    latency("syscall-stat", |n| {
        let path = c"/usr/test/bench".as_ptr() as u64;
        must("newfstatat", call(nr::NEWFSTATAT, AT_FDCWD, path, buffer()));
        time(|| {
            for _ in 0..n {
                call(nr::NEWFSTATAT, AT_FDCWD, path, buffer());
            }
        })
    }),
    latency("syscall-open-close", |n| {
        time(|| {
            for _ in 0..n {
                close(open(c"/usr/test/bench", 0));
            }
        })
    }),
    latency("signal", signals),
    latency("process-fork", |n| {
        time(|| {
            for _ in 0..n {
                wait(fork(|| {}));
            }
        })
    }),
    latency("process-exec", |n| spawn(n, c"/usr/test/bench", &[c"nop"])),
    latency("process-shell", |n| {
        spawn(n, c"/bin/sh", &[c"-c", c"/bin/true"])
    }),
    latency("memory-map", |n| {
        time(|| {
            for _ in 0..n {
                call(nr::MUNMAP, map(1 << 20), 1 << 20, 0);
            }
        })
    }),
    latency("memory-fault", |n| time(|| touch(n))),
    latency("pipe-same-cpu", |n| ping(n, pipe(), pipe(), 0)),
    latency("pipe-other-cpu", |n| ping(n, pipe(), pipe(), 1)),
    latency("unix-other-cpu", |n| {
        let (there, back) = (unix_pair(), unix_pair());
        ping(n, there, back, 1)
    }),
    latency("tcp-other-cpu", |n| {
        let (there, back) = (tcp_pair(), tcp_pair());
        ping(n, there, back, 1)
    }),
    bandwidth("pipe-stream", |n| stream(n, pipe())),
    bandwidth("unix-stream", |n| stream(n, unix_pair())),
    bandwidth("tcp-stream", |n| stream(n, tcp_pair())),
    latency("file-create", |n| time(|| create(n, 0))),
    bandwidth("file-write", |n| file(n, nr::WRITE)),
    bandwidth("file-read", |n| file(n, nr::READ)),
    latency("parallel-syscall", |n| {
        parallel(|_| {
            for _ in 0..n {
                call(nr::GETPPID, 0, 0, 0);
            }
        })
    }),
    latency("parallel-fork", |n| {
        parallel(|_| {
            for _ in 0..n {
                wait(fork(|| {}));
            }
        })
    }),
    latency("parallel-fault", |n| parallel(|_| touch(n))),
    latency("parallel-create", |n| parallel(|cpu| create(n, cpu))),
];

fn measure(test: &Test) {
    // As many operations as take long enough for the clock.
    let mut count = 1;
    loop {
        let elapsed = (test.run)(count);
        if elapsed >= SAMPLE_NS {
            break;
        }
        // Not straight to the goal: the first runs are slower.
        count = if elapsed < SAMPLE_NS / 10 {
            count * 8
        } else {
            (count * SAMPLE_NS / elapsed * 5 / 4).max(count + 1)
        };
    }
    let mut samples = [0u64; SAMPLES];
    for sample in &mut samples {
        // Picoseconds; 20 ms of them are far from overflowing.
        *sample = (test.run)(count) * 1000 / count;
    }
    samples.sort_unstable();
    print("UBENCH ");
    print(test.name);
    for value in [
        test.bytes,
        samples[SAMPLES / 2],
        samples[0],
        samples[SAMPLES - 1],
    ] {
        print(" ");
        print_number(value);
    }
    print("\n");
}

/// The bytes of a C string.
///
/// # Safety
///
/// `text` points at a NUL-terminated string that stays.
unsafe fn c_string(text: *const u8) -> &'static [u8] {
    let mut len = 0;
    // SAFETY: up to the NUL, all bytes are the string's.
    while unsafe { text.add(len).read() } != 0 {
        len += 1;
    }
    // SAFETY: as above.
    unsafe { core::slice::from_raw_parts(text, len) }
}

#[unsafe(no_mangle)]
extern "C" fn program_main(stack: *const u64) -> ! {
    // SAFETY: the kernel puts argc, then that many pointers to arguments,
    // at the initial stack pointer.
    let only = unsafe {
        match stack.read() {
            0 | 1 => &[][..],
            _ => c_string(stack.add(2).read() as *const u8),
        }
    };
    if only == b"nop" {
        exit(0);
    }
    pin(0);
    for test in TESTS {
        if only.is_empty()
            || test
                .name
                .as_bytes()
                .windows(only.len())
                .any(|part| part == only)
        {
            measure(test);
        }
    }
    exit(0)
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

// Where the signal handler returns: `rt_sigreturn`.
#[cfg(target_arch = "x86_64")]
global_asm!(
    ".globl restorer",
    "restorer:",
    "mov eax, 15",
    "syscall",
    "ud2",
);

#[cfg(target_arch = "aarch64")]
global_asm!(
    ".globl restorer",
    "restorer:",
    "mov x8, #139",
    "svc #0",
    "brk #0",
);

unsafe extern "C" {
    fn restorer();
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    print("bench: panic\n");
    exit(99)
}
