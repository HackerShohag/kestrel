// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! A static Linux program that exercises the Linux ABI. It talks to the
//! kernel through Linux system calls only, so it runs on Linux as well.
//!
//! With no special first argument it runs every check, prints `ok NAME` or
//! `FAIL NAME: what`, and exits with the number of failures after a last
//! line `linux-test: N failures` (or `all passed`). `segv` writes to an
//! unmapped address; `exit N` exits with N; `read` reads a line from the
//! terminal on standard input and prints it after `got: `. `zero DEVICE
//! OFFSET LEN HOW` zeroes a range of a block device, with `BLKZEROOUT`
//! (`zeroout`) or `fallocate` (`zero-range`, `punch`), and prints
//! `zero: ok` or `zero: error N`. The checks fork
//! children, and one runs this program again with `exit 7`.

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
    pub const SCHED_SETAFFINITY: u64 = 203;
    pub const SET_ROBUST_LIST: u64 = 273;
    pub const SENDMSG: u64 = 46;
    pub const GET_ROBUST_LIST: u64 = 274;
    pub const SCHED_GETAFFINITY: u64 = 204;
    pub const GETCPU: u64 = 309;
    pub const BRK: u64 = 12;
    pub const IOCTL: u64 = 16;
    pub const DUP3: u64 = 292;
    pub const NANOSLEEP: u64 = 35;
    pub const EXIT_GROUP: u64 = 231;
    pub const UNAME: u64 = 63;
    pub const UNSHARE: u64 = 272;
    pub const SETNS: u64 = 308;
    pub const SETHOSTNAME: u64 = 170;
    pub const REBOOT: u64 = 169;
    pub const FCNTL: u64 = 72;
    pub const RT_SIGTIMEDWAIT: u64 = 128;
    pub const GETCWD: u64 = 79;
    pub const CHDIR: u64 = 80;
    pub const ARCH_PRCTL: u64 = 158;
    pub const GETDENTS64: u64 = 217;
    pub const CLOCK_GETTIME: u64 = 228;
    pub const OPENAT: u64 = 257;
    pub const FALLOCATE: u64 = 285;
    pub const MKDIRAT: u64 = 258;
    pub const UMOUNT2: u64 = 166;
    pub const MOUNT: u64 = 165;
    pub const FSOPEN: u64 = 430;
    pub const PIDFD_OPEN: u64 = 434;
    pub const FSCONFIG: u64 = 431;
    pub const FSMOUNT: u64 = 432;
    pub const MOVE_MOUNT: u64 = 429;
    pub const MKNODAT: u64 = 259;
    pub const PRLIMIT64: u64 = 302;
    pub const SETUID: u64 = 105;
    pub const SHMGET: u64 = 29;
    pub const SHMAT: u64 = 30;
    pub const SHMCTL: u64 = 31;
    pub const SHMDT: u64 = 67;
    pub const GETUID: u64 = 102;
    pub const GETGID: u64 = 104;
    pub const GETEUID: u64 = 107;
    pub const FACCESSAT: u64 = 269;
    pub const GETRLIMIT: u64 = 97;
    pub const FCHDIR: u64 = 81;
    pub const PERSONALITY: u64 = 135;
    pub const CLOCK_GETRES: u64 = 229;
    pub const NEWFSTATAT: u64 = 262;
    pub const UNLINKAT: u64 = 263;
    pub const READLINKAT: u64 = 267;
    pub const GETRANDOM: u64 = 318;
    pub const CLONE: u64 = 56;
    pub const FSYNC: u64 = 74;
    pub const SOCKET: u64 = 41;
    pub const SETSOCKOPT: u64 = 54;
    pub const GETSOCKOPT: u64 = 55;
    pub const CONNECT: u64 = 42;
    pub const SENDTO: u64 = 44;
    pub const RECVFROM: u64 = 45;
    pub const SHUTDOWN: u64 = 48;
    pub const BIND: u64 = 49;
    pub const LISTEN: u64 = 50;
    pub const GETSOCKNAME: u64 = 51;
    pub const GETPEERNAME: u64 = 52;
    pub const ACCEPT4: u64 = 288;
    pub const SOCKETPAIR: u64 = 53;
    pub const PPOLL: u64 = 271;
    pub const GETITIMER: u64 = 36;
    pub const FUTEX: u64 = 202;
    pub const FTRUNCATE: u64 = 77;
    pub const RECVMSG: u64 = 47;
    pub const EVENTFD2: u64 = 290;
    pub const IO_SETUP: u64 = 206;
    pub const IO_DESTROY: u64 = 207;
    pub const IO_GETEVENTS: u64 = 208;
    pub const IO_SUBMIT: u64 = 209;
    pub const TIMERFD_CREATE: u64 = 283;
    pub const TIMERFD_SETTIME: u64 = 286;
    pub const TIMERFD_GETTIME: u64 = 287;
    pub const EPOLL_CREATE1: u64 = 291;
    pub const EPOLL_CTL: u64 = 233;
    pub const EPOLL_PWAIT: u64 = 281;
    pub const EPOLL_EVENT: usize = 12;
    pub const GETTID: u64 = 186;
    pub const RENAMEAT: u64 = 264;
    pub const FCHMODAT: u64 = 268;
    pub const UTIMENSAT: u64 = 280;
    pub const STATFS: u64 = 137;
    pub const SETITIMER: u64 = 38;
    pub const GETRUSAGE: u64 = 98;
    pub const ALARM: u64 = 37;
    pub const PREAD64: u64 = 17;
    pub const PWRITE64: u64 = 18;
    pub const SYNC: u64 = 162;
    pub const CLOCK_NANOSLEEP: u64 = 230;
    pub const EXECVE: u64 = 59;
    pub const EXECVEAT: u64 = 322;
    pub const WAIT4: u64 = 61;
    pub const KILL: u64 = 62;
    pub const GETPID: u64 = 39;
    pub const GETPPID: u64 = 110;
    pub const PIPE2: u64 = 293;
    pub const MINCORE: u64 = 27;
    pub const MADVISE: u64 = 28;
    pub const MLOCK: u64 = 149;
    pub const MUNLOCK: u64 = 150;
    pub const PSELECT6: u64 = 270;
    pub const GETPRIORITY: u64 = 140;
    pub const SETPRIORITY: u64 = 141;
    pub const CLOCK_SETTIME: u64 = 227;
    pub const WAITID: u64 = 247;
    pub const SPLICE: u64 = 275;
    pub const CHROOT: u64 = 161;
    pub const PTRACE: u64 = 101;
    pub const MQ_OPEN: u64 = 240;
    pub const MSGGET: u64 = 68;
    pub const MSGCTL: u64 = 71;
    pub const MQ_UNLINK: u64 = 241;
    pub const MQ_TIMEDSEND: u64 = 242;
    pub const MQ_TIMEDRECEIVE: u64 = 243;
    pub const MQ_GETSETATTR: u64 = 245;
    pub const TEE: u64 = 276;
    pub const VMSPLICE: u64 = 278;
    pub const SIGNALFD4: u64 = 289;
    pub const RT_SIGACTION: u64 = 13;
    pub const RT_SIGPROCMASK: u64 = 14;
    pub const RT_SIGSUSPEND: u64 = 130;
    pub const SETPGID: u64 = 109;
    pub const GETPGID: u64 = 121;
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
    pub const SCHED_SETAFFINITY: u64 = 122;
    pub const SET_ROBUST_LIST: u64 = 99;
    pub const SENDMSG: u64 = 211;
    pub const GET_ROBUST_LIST: u64 = 100;
    pub const SCHED_GETAFFINITY: u64 = 123;
    pub const GETCPU: u64 = 168;
    pub const BRK: u64 = 214;
    pub const IOCTL: u64 = 29;
    pub const DUP3: u64 = 24;
    pub const NANOSLEEP: u64 = 101;
    pub const EXIT_GROUP: u64 = 94;
    pub const UNAME: u64 = 160;
    pub const UNSHARE: u64 = 97;
    pub const SETNS: u64 = 268;
    pub const SETHOSTNAME: u64 = 161;
    pub const REBOOT: u64 = 142;
    pub const FCNTL: u64 = 25;
    pub const RT_SIGTIMEDWAIT: u64 = 137;
    pub const GETCWD: u64 = 17;
    pub const CHDIR: u64 = 49;
    pub const ARCH_PRCTL: u64 = u64::MAX;
    pub const GETDENTS64: u64 = 61;
    pub const CLOCK_GETTIME: u64 = 113;
    pub const OPENAT: u64 = 56;
    pub const FALLOCATE: u64 = 47;
    pub const MKDIRAT: u64 = 34;
    pub const UMOUNT2: u64 = 39;
    pub const MOUNT: u64 = 40;
    pub const FSOPEN: u64 = 430;
    pub const PIDFD_OPEN: u64 = 434;
    pub const FSCONFIG: u64 = 431;
    pub const FSMOUNT: u64 = 432;
    pub const MOVE_MOUNT: u64 = 429;
    pub const MKNODAT: u64 = 33;
    pub const PRLIMIT64: u64 = 261;
    pub const SETUID: u64 = 146;
    pub const SHMGET: u64 = 194;
    pub const SHMAT: u64 = 196;
    pub const SHMCTL: u64 = 195;
    pub const SHMDT: u64 = 197;
    pub const GETUID: u64 = 174;
    pub const GETGID: u64 = 176;
    pub const GETEUID: u64 = 175;
    pub const FACCESSAT: u64 = 48;
    pub const GETRLIMIT: u64 = 163;
    pub const FCHDIR: u64 = 50;
    pub const PERSONALITY: u64 = 92;
    pub const CLOCK_GETRES: u64 = 114;
    pub const NEWFSTATAT: u64 = 79;
    pub const UNLINKAT: u64 = 35;
    pub const READLINKAT: u64 = 78;
    pub const GETRANDOM: u64 = 278;
    pub const CLONE: u64 = 220;
    pub const FSYNC: u64 = 82;
    pub const SOCKET: u64 = 198;
    pub const SETSOCKOPT: u64 = 208;
    pub const GETSOCKOPT: u64 = 209;
    pub const BIND: u64 = 200;
    pub const LISTEN: u64 = 201;
    pub const CONNECT: u64 = 203;
    pub const GETSOCKNAME: u64 = 204;
    pub const GETPEERNAME: u64 = 205;
    pub const SENDTO: u64 = 206;
    pub const RECVFROM: u64 = 207;
    pub const SHUTDOWN: u64 = 210;
    pub const ACCEPT4: u64 = 242;
    pub const SOCKETPAIR: u64 = 199;
    pub const PPOLL: u64 = 73;
    pub const GETITIMER: u64 = 102;
    pub const FUTEX: u64 = 98;
    pub const FTRUNCATE: u64 = 46;
    pub const RECVMSG: u64 = 212;
    pub const EVENTFD2: u64 = 19;
    pub const IO_SETUP: u64 = 0;
    pub const IO_DESTROY: u64 = 1;
    pub const IO_SUBMIT: u64 = 2;
    pub const IO_GETEVENTS: u64 = 4;
    pub const TIMERFD_CREATE: u64 = 85;
    pub const TIMERFD_SETTIME: u64 = 86;
    pub const TIMERFD_GETTIME: u64 = 87;
    pub const EPOLL_CREATE1: u64 = 20;
    pub const EPOLL_CTL: u64 = 21;
    pub const EPOLL_PWAIT: u64 = 22;
    pub const EPOLL_EVENT: usize = 16;
    pub const GETTID: u64 = 178;
    pub const RENAMEAT: u64 = 38;
    pub const FCHMODAT: u64 = 53;
    pub const UTIMENSAT: u64 = 88;
    pub const STATFS: u64 = 43;
    pub const SETITIMER: u64 = 103;
    pub const GETRUSAGE: u64 = 165;
    pub const ALARM: u64 = u64::MAX;
    pub const PREAD64: u64 = 67;
    pub const PWRITE64: u64 = 68;
    pub const SYNC: u64 = 81;
    pub const CLOCK_NANOSLEEP: u64 = 115;
    pub const EXECVE: u64 = 221;
    pub const EXECVEAT: u64 = 281;
    pub const WAIT4: u64 = 260;
    pub const KILL: u64 = 129;
    pub const GETPID: u64 = 172;
    pub const GETPPID: u64 = 173;
    pub const PIPE2: u64 = 59;
    pub const MINCORE: u64 = 232;
    pub const MADVISE: u64 = 233;
    pub const MLOCK: u64 = 228;
    pub const MUNLOCK: u64 = 229;
    pub const PSELECT6: u64 = 72;
    pub const GETPRIORITY: u64 = 141;
    pub const SETPRIORITY: u64 = 140;
    pub const CLOCK_SETTIME: u64 = 112;
    pub const WAITID: u64 = 95;
    pub const SPLICE: u64 = 76;
    pub const CHROOT: u64 = 51;
    pub const PTRACE: u64 = 117;
    pub const MQ_OPEN: u64 = 180;
    pub const MSGGET: u64 = 186;
    pub const MSGCTL: u64 = 187;
    pub const MQ_UNLINK: u64 = 181;
    pub const MQ_TIMEDSEND: u64 = 182;
    pub const MQ_TIMEDRECEIVE: u64 = 183;
    pub const MQ_GETSETATTR: u64 = 185;
    pub const TEE: u64 = 77;
    pub const VMSPLICE: u64 = 75;
    pub const SIGNALFD4: u64 = 74;
    pub const RT_SIGACTION: u64 = 134;
    pub const RT_SIGPROCMASK: u64 = 135;
    pub const RT_SIGSUSPEND: u64 = 133;
    pub const SETPGID: u64 = 154;
    pub const GETPGID: u64 = 155;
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

/// A decimal number.
fn number(digits: &[u8]) -> u64 {
    digits.iter().fold(0, |sum, &digit| {
        sum * 10 + u64::from(digit.wrapping_sub(b'0'))
    })
}

/// Zero `len` bytes from `offset` on of the block device `device`, as
/// `how` says; the exit code is 0 if that worked.
fn zero(device: &[u8], offset: u64, len: u64, how: &[u8]) -> u64 {
    const O_RDWR: u64 = 2;
    const BLKZEROOUT: u64 = 0x127f;
    const FALLOC_FL_KEEP_SIZE: u64 = 0x01;
    const FALLOC_FL_PUNCH_HOLE: u64 = 0x02;
    const FALLOC_FL_ZERO_RANGE: u64 = 0x10;
    let Ok(device) = core::str::from_utf8(device) else {
        return 2;
    };
    let fd = open(device, O_RDWR, 0);
    if fd < 0 {
        print("zero: cannot open\n");
        return 2;
    }
    let range = [offset, len];
    let result = match how {
        b"zeroout" => call(nr::IOCTL, fd as u64, BLKZEROOUT, range.as_ptr() as u64),
        b"zero-range" => syscall(
            nr::FALLOCATE,
            [fd as u64, FALLOC_FL_ZERO_RANGE, offset, len, 0, 0],
        ),
        b"punch" => syscall(
            nr::FALLOCATE,
            [
                fd as u64,
                FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE,
                offset,
                len,
                0,
                0,
            ],
        ),
        _ => {
            print("zero: zeroout, zero-range or punch\n");
            return 2;
        }
    };
    if result < 0 {
        print("zero: error ");
        print_number(result.unsigned_abs());
        print("\n");
        return 1;
    }
    print("zero: ok\n");
    0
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

const SIGCHLD: u64 = 17;
const SIGUSR1: u64 = 10;
const SIGUSR2: u64 = 12;
const SIGTERM: u64 = 15;
const SA_RESTORER: u64 = 0x0400_0000;

/// `fork`, as C libraries make it: `clone` with only the exit signal.
fn fork() -> i64 {
    syscall(nr::CLONE, [SIGCHLD, 0, 0, 0, 0, 0])
}

/// Wait for `pid`; its status.
fn wait(pid: i64) -> Option<u32> {
    let mut status = 0u32;
    let got = syscall(nr::WAIT4, [pid as u64, &raw mut status as u64, 0, 0, 0, 0]);
    (got == pid).then_some(status)
}

/// The signal the handlers saw last.
static mut CAUGHT: u64 = 0;

extern "C" fn handler(number: i32) {
    // SAFETY: one thread; the handler only runs between system calls.
    unsafe { (&raw mut CAUGHT).write_volatile(number as u64) };
}

/// Catch `number` with `handler`, returning through `restorer` if set
/// (through the kernel's trampoline if not, as AArch64 C libraries do).
fn catch(number: u64, with_restorer: bool) -> bool {
    let action = [
        handler as *const () as u64,
        if with_restorer { SA_RESTORER } else { 0 },
        if with_restorer {
            restorer as *const () as u64
        } else {
            0
        },
        0,
    ];
    syscall(
        nr::RT_SIGACTION,
        [number, action.as_ptr() as u64, 0, 8, 0, 0],
    ) == 0
}

fn caught() -> u64 {
    // SAFETY: as in `handler`.
    unsafe { (&raw const CAUGHT).read_volatile() }
}

/// Where a `ucontext` keeps the interrupted code's signal mask.
#[cfg(target_arch = "x86_64")]
const UC_SIGMASK: usize = 296;
#[cfg(target_arch = "aarch64")]
const UC_SIGMASK: usize = 40;

/// A handler that changes the mask its return restores: it adds SIGUSR2.
extern "C" fn mask_changer(_: i32, _: *const u8, uc: *mut u8) {
    // SAFETY: the kernel passes a `ucontext` of its signal frame, which the
    // handler may change; the mask is 8 bytes at `UC_SIGMASK`.
    unsafe {
        let mask = uc.add(UC_SIGMASK) as *mut u64;
        mask.write_unaligned(mask.read_unaligned() | 1 << (SIGUSR2 - 1));
    }
}

/// What a forked child changes stays in the child.
static mut SHARED_WORD: u64 = 1;

/// `fork`, `wait4`, `execve`, pipes, signals, process groups.
fn processes(checks: &mut Checks) {
    let me = call(nr::GETPID, 0, 0, 0);
    let child = fork();
    if child == 0 {
        // SAFETY: one thread; this is the child's own copy.
        unsafe { (&raw mut SHARED_WORD).write_volatile(2) };
        let parent_ok = call(nr::GETPPID, 0, 0, 0) == me;
        exit(if parent_ok {
            40 + unsafe { (&raw const SHARED_WORD).read_volatile() }
        } else {
            1
        });
    }
    let status = wait(child);
    // SAFETY: as above, the parent's copy.
    let untouched = unsafe { (&raw const SHARED_WORD).read_volatile() } == 1;
    checks.check(
        "fork and wait",
        child > me && status == Some(42 << 8) && untouched,
        "the child did not exit 42 on its own copy of memory",
    );
    checks.check(
        "no more children",
        syscall(nr::WAIT4, [u64::MAX, 0, 0, 0, 0, 0]) == -10,
        "wait4 without children did not fail with ECHILD",
    );

    let mut ends = [0i32; 2];
    let piped = call(nr::PIPE2, ends.as_mut_ptr() as u64, 0, 0) == 0;
    let (reader, writer) = (ends[0] as u64, ends[1] as u64);
    let child = fork();
    if child == 0 {
        call(nr::CLOSE, reader, 0, 0);
        write(writer, b"through ");
        write(writer, b"a pipe");
        exit(0);
    }
    call(nr::CLOSE, writer, 0, 0);
    let mut got = [0u8; 32];
    let mut len = 0;
    loop {
        let read = call(
            nr::READ,
            reader,
            got[len..].as_mut_ptr() as u64,
            (32 - len) as u64,
        );
        if read <= 0 {
            break;
        }
        len += read as usize;
    }
    call(nr::CLOSE, reader, 0, 0);
    checks.check(
        "pipe",
        piped && &got[..len] == b"through a pipe" && wait(child) == Some(0),
        "what the child wrote did not come through, then end",
    );

    let child = fork();
    if child == 0 {
        let mut buffer = [0; 128];
        let program = path("/usr/test/linux", &mut buffer);
        let arguments = [
            b"linux\0".as_ptr() as u64,
            b"exit\0".as_ptr() as u64,
            b"7\0".as_ptr() as u64,
            0,
        ];
        let environment = [0u64];
        call(
            nr::EXECVE,
            program,
            arguments.as_ptr() as u64,
            environment.as_ptr() as u64,
        );
        exit(99);
    }
    checks.check(
        "execve",
        wait(child) == Some(7 << 8),
        "the new program did not exit 7",
    );

    // execveat: a program named from a directory descriptor; a flag
    // execveat does not know is refused.
    let child = fork();
    if child == 0 {
        let directory = open("/usr/test", 0o200000, 0);
        let arguments = [
            b"linux\0".as_ptr() as u64,
            b"exit\0".as_ptr() as u64,
            b"9\0".as_ptr() as u64,
            0,
        ];
        let environment = [0u64];
        let refused = syscall(
            nr::EXECVEAT,
            [
                directory as u64,
                b"linux\0".as_ptr() as u64,
                arguments.as_ptr() as u64,
                environment.as_ptr() as u64,
                0x8000_0000,
                0,
            ],
        ) == -22;
        if refused {
            syscall(
                nr::EXECVEAT,
                [
                    directory as u64,
                    b"linux\0".as_ptr() as u64,
                    arguments.as_ptr() as u64,
                    environment.as_ptr() as u64,
                    0,
                    0,
                ],
            );
        }
        exit(99);
    }
    checks.check(
        "execveat",
        wait(child) == Some(9 << 8),
        "a program named from a directory descriptor did not run",
    );

    // A dynamically linked program: the kernel starts its interpreter,
    // which checks where it was put and goes on to the program.
    let child = fork();
    if child == 0 {
        let mut buffer = [0; 128];
        let program = path("/usr/test/dynamic", &mut buffer);
        let arguments = [b"dynamic\0".as_ptr() as u64, 0];
        let environment = [0u64];
        call(
            nr::EXECVE,
            program,
            arguments.as_ptr() as u64,
            environment.as_ptr() as u64,
        );
        exit(99);
    }
    checks.check(
        "dynamically linked program",
        wait(child) == Some(0),
        "a program with an interpreter did not start through it",
    );

    let child = fork();
    if child == 0 {
        let pause = [0u64, 10_000_000];
        let before = monotonic();
        let slept = syscall(nr::CLOCK_NANOSLEEP, [0, 0, pause.as_ptr() as u64, 0, 0, 0]) == 0;
        exit(if slept && monotonic() >= before + 10_000_000 {
            0
        } else {
            1
        });
    }
    checks.check(
        "a child sleeps",
        wait(child) == Some(0),
        "clock_nanosleep in a child failed",
    );

    let handled = catch(SIGUSR1, true) && call(nr::KILL, me as u64, SIGUSR1, 0) == 0;
    checks.check(
        "signal handler",
        handled && caught() == SIGUSR1,
        "SIGUSR1 did not reach its handler",
    );
    #[cfg(target_arch = "aarch64")]
    {
        let handled = catch(SIGUSR2, false) && call(nr::KILL, me as u64, SIGUSR2, 0) == 0;
        checks.check(
            "sigreturn trampoline",
            handled && caught() == SIGUSR2,
            "SIGUSR2 did not come back",
        );
    }
    let _ = SIGUSR2;

    // Blocked, the signal waits; unblocked, it is delivered.
    let set = 1u64 << (SIGUSR1 - 1);
    // SAFETY: as in `handler`.
    unsafe { (&raw mut CAUGHT).write_volatile(0) };
    let blocked = syscall(nr::RT_SIGPROCMASK, [0, &raw const set as u64, 0, 8, 0, 0]) == 0;
    call(nr::KILL, me as u64, SIGUSR1, 0);
    let held = caught() == 0;
    syscall(nr::RT_SIGPROCMASK, [1, &raw const set as u64, 0, 8, 0, 0]);
    checks.check(
        "blocked signals",
        blocked && held && caught() == SIGUSR1,
        "a blocked signal was not held, then delivered",
    );

    let child = fork();
    if child == 0 {
        let none = 0u64;
        loop {
            call(nr::RT_SIGSUSPEND, &raw const none as u64, 8, 0);
        }
    }
    let killed = call(nr::KILL, child as u64, SIGTERM, 0) == 0;
    checks.check(
        "kill",
        killed && wait(child) == Some(SIGTERM as u32),
        "a waiting child did not die of SIGTERM",
    );

    let child = fork();
    if child == 0 {
        let own = call(nr::SETPGID, 0, 0, 0) == 0;
        exit(
            if own && call(nr::GETPGID, 0, 0, 0) == call(nr::GETPID, 0, 0, 0) {
                0
            } else {
                1
            },
        );
    }
    checks.check(
        "process groups",
        wait(child) == Some(0),
        "setpgid(0, 0) did not lead a new group",
    );
}

/// Kestrel's own calls, the same on every architecture.
const KQ_SETUP: u64 = 1000;
const KQ_ENTER: u64 = 1001;
const ENTER_GETEVENTS: u64 = 1;

/// A `kq` queue as the program sees it: the mapped region and its own
/// indices (the format is described in `kernel/linux/src/kq.rs`).
struct Ring {
    base: *mut u8,
    entries: u32,
    cq_entries: u32,
    tail: u32,
    cq_head: u32,
}

impl Ring {
    fn word(&self, offset: usize) -> u32 {
        // SAFETY: the header is in the region the kernel mapped.
        unsafe { (self.base.add(offset) as *const u32).read_volatile() }
    }

    fn set_word(&self, offset: usize, value: u32) {
        // SAFETY: as above.
        unsafe { (self.base.add(offset) as *mut u32).write_volatile(value) }
    }

    /// Queue one submission: write the slot, then move the tail.
    fn push(&mut self, opcode: u8, fd: i32, offset: u64, address: u64, len: u32, user_data: u64) {
        let mut sqe = [0u8; 64];
        sqe[0] = opcode;
        sqe[4..8].copy_from_slice(&fd.to_le_bytes());
        sqe[8..16].copy_from_slice(&offset.to_le_bytes());
        sqe[16..24].copy_from_slice(&address.to_le_bytes());
        sqe[24..28].copy_from_slice(&len.to_le_bytes());
        sqe[32..40].copy_from_slice(&user_data.to_le_bytes());
        let slot = 64 + 64 * (self.tail % self.entries) as usize;
        for (index, byte) in sqe.iter().enumerate() {
            // SAFETY: the slot is inside the region.
            unsafe { self.base.add(slot + index).write_volatile(*byte) };
        }
        self.tail = self.tail.wrapping_add(1);
        self.set_word(4, self.tail);
    }

    /// Take one completion: its user data and result.
    fn pop(&mut self) -> Option<(u64, i32)> {
        if self.word(12) == self.cq_head {
            return None;
        }
        let slot = 64 + 64 * self.entries as usize + 16 * (self.cq_head % self.cq_entries) as usize;
        let mut cqe = [0u8; 16];
        for (index, byte) in cqe.iter_mut().enumerate() {
            // SAFETY: the slot is inside the region.
            *byte = unsafe { self.base.add(slot + index).read_volatile() };
        }
        self.cq_head = self.cq_head.wrapping_add(1);
        self.set_word(8, self.cq_head);
        Some((
            u64::from_le_bytes(cqe[..8].try_into().unwrap()),
            i32::from_le_bytes(cqe[8..12].try_into().unwrap()),
        ))
    }

    /// Every completion there is, by user data (1 to 15); `None` where
    /// none came.
    fn drain(&mut self, results: &mut [Option<i32>; 16]) {
        while let Some((user_data, result)) = self.pop() {
            if let Some(slot) = results.get_mut(user_data as usize) {
                *slot = Some(result);
            }
        }
    }
}

/// `kq` queues: a batch of operations in one call, completions in the
/// order they finish, a read that waits without holding up the rest.
fn rings(checks: &mut Checks) {
    let mut params = [0u64; 3];
    let queue = call(KQ_SETUP, 8, params.as_mut_ptr() as u64, 0);
    let entries = params[0] as u32;
    let cq_entries = (params[0] >> 32) as u32;
    let made =
        queue >= 0 && entries == 8 && cq_entries == 16 && params[1] != 0 && params[2] == 4096;
    checks.check("kq setup", made, "kq_setup did not make an 8-entry queue");
    if !made {
        return;
    }
    let queue = queue as u64;
    let mut ring = Ring {
        base: params[1] as *mut u8,
        entries,
        cq_entries,
        tail: 0,
        cq_head: 0,
    };
    let mut ends = [0i32; 2];
    call(nr::PIPE2, ends.as_mut_ptr() as u64, 0, 0);
    let [reader, writer] = ends;
    let first = [0u8; 8];
    let second = [0u8; 8];
    let timeout = [0u64, 10_000_000];
    let here = u64::MAX;
    ring.push(0, 0, 0, 0, 0, 1);
    ring.push(2, writer, here, b"ring".as_ptr() as u64, 4, 2);
    ring.push(1, reader, here, first.as_ptr() as u64, 4, 3);
    // The pipe is empty by now: this read waits.
    ring.push(1, reader, here, second.as_ptr() as u64, 8, 4);
    ring.push(4, 0, 0, timeout.as_ptr() as u64, 0, 5);
    ring.push(99, 0, 0, 0, 0, 6);
    ring.push(1, 999, here, first.as_ptr() as u64, 4, 7);
    let taken = syscall(KQ_ENTER, [queue, 7, 6, ENTER_GETEVENTS, 0, 0]);
    let mut results = [None; 16];
    ring.drain(&mut results);
    checks.check(
        "kq batch",
        taken == 7
            && results[1] == Some(0)
            && results[2] == Some(4)
            && results[3] == Some(4)
            && first[..4] == *b"ring"
            && results[5] == Some(-62)
            && results[6] == Some(-22)
            && results[7] == Some(-9)
            && results[4].is_none(),
        "seven submissions did not complete as expected",
    );
    write(writer as u64, b"late");
    let waited = syscall(KQ_ENTER, [queue, 0, 1, ENTER_GETEVENTS, 0, 0]) == 0;
    ring.drain(&mut results);
    checks.check(
        "kq waiting read",
        waited && results[4] == Some(4) && second[..4] == *b"late",
        "the waiting read did not finish after a later write",
    );

    // A tail too far ahead of the head is refused, and changes nothing.
    ring.set_word(4, ring.tail.wrapping_add(100));
    let refused = syscall(KQ_ENTER, [queue, 1, 0, 0, 0, 0]) == -22;
    ring.set_word(4, ring.tail);
    ring.push(3, reader, 0, 0, 0, 8);
    let closed = syscall(KQ_ENTER, [queue, 1, 1, ENTER_GETEVENTS, 0, 0]) == 1;
    ring.drain(&mut results);
    checks.check(
        "kq checks the ring",
        refused && closed && results[8] == Some(0) && call(nr::FCNTL, reader as u64, 1, 0) == -9,
        "a bad tail was taken, or a close did not close",
    );

    let child = fork();
    if child == 0 {
        // Only the process that made a queue may enter it.
        exit(if syscall(KQ_ENTER, [queue, 0, 0, 0, 0, 0]) == -9 {
            0
        } else {
            1
        });
    }
    checks.check(
        "kq belongs to its process",
        wait(child) == Some(0) && syscall(KQ_ENTER, [writer as u64, 0, 0, 0, 0, 0]) == -9,
        "another process, or a pipe, was let into kq_enter",
    );
    call(nr::CLOSE, writer as u64, 0, 0);
    call(nr::CLOSE, queue, 0, 0);
}

/// A file on `/data`, Kestrel's log-structured file system: written,
/// made durable, read back. Skipped where there is no `/data` (Linux).
/// System V shared memory between a process and its child.
fn system_v_memory(checks: &mut Checks) {
    const IPC_CREAT: u64 = 0o1000;
    const IPC_RMID: u64 = 0;
    const IPC_STAT: u64 = 2;
    let id = call(nr::SHMGET, 0, 8192, IPC_CREAT | 0o600);
    let at = call(nr::SHMAT, id as u64, 0, 0);
    let made = id >= 0 && at > 0;
    let child = fork();
    if child == 0 {
        // The child has it attached too, and writes through it.
        // SAFETY: the segment is 8192 bytes at `at`.
        unsafe { (at as *mut u64).add(1000).write_volatile(0x5EED) };
        exit(0);
    }
    let waited = wait(child) == Some(0);
    // SAFETY: as above, in this process.
    let seen = made && unsafe { (at as *const u64).add(1000).read_volatile() } == 0x5EED;
    let mut stat = [0u8; 112];
    let counted = call(nr::SHMCTL, id as u64, IPC_STAT, stat.as_mut_ptr() as u64) == 0
        && u64::from_le_bytes(stat[48..56].try_into().unwrap()) == 8192
        && u64::from_le_bytes(stat[88..96].try_into().unwrap()) == 1;
    let detached = call(nr::SHMDT, at as u64, 0, 0) == 0;
    let removed = call(nr::SHMCTL, id as u64, IPC_RMID, 0) == 0;
    checks.check(
        "System V shared memory",
        made && waited && seen && counted && detached && removed,
        "a segment was not shared with a child, or did not report and go",
    );
}

/// What a program can ask of its memory: which pages are in (`mincore`),
/// that some go (`MADV_DONTNEED`) or are not given to a child
/// (`MADV_WIPEONFORK`), and that they stay (`mlock`).
fn memory_advice(checks: &mut Checks) {
    const LEN: u64 = 4 * 4096;
    const MADV_DONTNEED: u64 = 4;
    const MADV_WIPEONFORK: u64 = 18;
    let at = syscall(nr::MMAP, [0, LEN, 3, 0x22, u64::MAX, 0]);
    if at < 0 {
        checks.check("memory advice", false, "mmap failed");
        return;
    }
    let page = |index: u64| (at as u64 + index * 4096) as *mut u64;
    // SAFETY: pages 0 and 1 of the 4-page mapping at `at`.
    unsafe {
        page(0).write_volatile(1);
        page(1).write_volatile(2);
    }
    let mut vector = [0u8; 4];
    let counted = call(nr::MINCORE, at as u64, LEN, vector.as_mut_ptr() as u64) == 0
        && vector == [1, 1, 0, 0];
    let discarded = call(nr::MADVISE, at as u64, 4096, MADV_DONTNEED) == 0
        // SAFETY: as above.
        && unsafe { page(0).read_volatile() } == 0
        && unsafe { page(1).read_volatile() } == 2;
    let wiped = call(nr::MADVISE, page(1) as u64, 4096, MADV_WIPEONFORK) == 0;
    let child = fork();
    if child == 0 {
        // SAFETY: as above, in the child.
        let seen = unsafe { page(1).read_volatile() };
        exit(seen);
    }
    let wiped = wiped && wait(child) == Some(0);
    let locked = call(nr::MLOCK, at as u64, LEN, 0) == 0
        && call(nr::MINCORE, at as u64, LEN, vector.as_mut_ptr() as u64) == 0
        && vector == [1, 1, 1, 1]
        && call(nr::MUNLOCK, at as u64, LEN, 0) == 0;
    call(nr::MUNMAP, at as u64, LEN, 0);
    checks.check(
        "memory advice",
        counted && discarded && wiped && locked,
        "mincore, MADV_DONTNEED, MADV_WIPEONFORK or mlock did not do what it says",
    );
}

/// Job control: a child stops itself, its parent sees it stopped,
/// continues it and sees that, then kills it and reads how it ended with
/// `waitid`. Then a signal read from a `signalfd`.
fn job_control(checks: &mut Checks) {
    const SIGKILL: u64 = 9;
    const SIGUSR1: u64 = 10;
    const SIGSTOP: u64 = 19;
    const SIGCONT: u64 = 18;
    const WNOHANG: u64 = 1;
    const WUNTRACED: u64 = 2;
    const WEXITED: u64 = 4;
    const WCONTINUED: u64 = 8;
    const P_PID: u64 = 1;
    const CLD_KILLED: i32 = 2;
    let child = fork();
    if child == 0 {
        call(nr::KILL, call(nr::GETPID, 0, 0, 0) as u64, SIGSTOP, 0);
        loop {
            call(nr::NANOSLEEP, [1u64, 0].as_ptr() as u64, 0, 0);
        }
    }
    let mut status = 0u32;
    let status_at = &mut status as *mut u32 as u64;
    let stopped = syscall(nr::WAIT4, [child as u64, status_at, WUNTRACED, 0, 0, 0]) == child
        && status == 19 << 8 | 0x7F;
    call(nr::KILL, child as u64, SIGCONT, 0);
    let continued = syscall(nr::WAIT4, [child as u64, status_at, WCONTINUED, 0, 0, 0]) == child
        && status == 0xFFFF;
    // Nothing more to report yet.
    let quiet = syscall(
        nr::WAIT4,
        [child as u64, status_at, WNOHANG | WUNTRACED, 0, 0, 0],
    ) == 0;
    call(nr::KILL, child as u64, SIGKILL, 0);
    let mut info = [0u8; 128];
    let ended = syscall(
        nr::WAITID,
        [P_PID, child as u64, info.as_mut_ptr() as u64, WEXITED, 0, 0],
    ) == 0
        && i32::from_le_bytes(info[8..12].try_into().unwrap()) == CLD_KILLED
        && i64::from(u32::from_le_bytes(info[16..20].try_into().unwrap())) == child
        && i32::from_le_bytes(info[24..28].try_into().unwrap()) == SIGKILL as i32;
    // SIGUSR1 blocked, sent, and read from a signalfd instead.
    let mask = 1u64 << (SIGUSR1 - 1);
    let mut old = 0u64;
    syscall(
        nr::RT_SIGPROCMASK,
        [
            0,
            &mask as *const u64 as u64,
            &mut old as *mut u64 as u64,
            8,
            0,
            0,
        ],
    );
    let fd = syscall(
        nr::SIGNALFD4,
        [u64::MAX, &mask as *const u64 as u64, 8, 0, 0, 0],
    );
    call(nr::KILL, call(nr::GETPID, 0, 0, 0) as u64, SIGUSR1, 0);
    let mut record = [0u8; 128];
    let read = fd >= 0
        && call(nr::READ, fd as u64, record.as_mut_ptr() as u64, 128) == 128
        && u32::from_le_bytes(record[..4].try_into().unwrap()) == SIGUSR1 as u32;
    call(nr::CLOSE, fd as u64, 0, 0);
    syscall(
        nr::RT_SIGPROCMASK,
        [2, &old as *const u64 as u64, 0, 8, 0, 0],
    );
    checks.check(
        "job control and signalfd",
        stopped && continued && quiet && ended && read,
        "a stop, continue or kill was not reported, or signalfd read nothing",
    );
}

/// Moving data through pipes in the kernel: `vmsplice` into one, `tee`
/// a copy into another, `splice` it into a file at an offset.
fn splicing(checks: &mut Checks) {
    let (mut first, mut second) = ([0i32; 2], [0i32; 2]);
    call(nr::PIPE2, first.as_mut_ptr() as u64, 0, 0);
    call(nr::PIPE2, second.as_mut_ptr() as u64, 0, 0);
    let data = *b"kestrel!";
    let vector = [data.as_ptr() as u64, data.len() as u64];
    let put = syscall(
        nr::VMSPLICE,
        [first[1] as u64, vector.as_ptr() as u64, 1, 0, 0, 0],
    ) == 8;
    let copied = syscall(nr::TEE, [first[0] as u64, second[1] as u64, 8, 0, 0, 0]) == 8;
    let fd = open("/tmp/linux-test-splice", 0o102, 0o600);
    let mut offset = 4u64;
    let spliced = syscall(
        nr::SPLICE,
        [
            first[0] as u64,
            0,
            fd as u64,
            &mut offset as *mut u64 as u64,
            8,
            0,
        ],
    ) == 8
        && offset == 12;
    let mut back = [0u8; 12];
    let read_back = syscall(
        nr::PREAD64,
        [fd as u64, back.as_mut_ptr() as u64, 12, 0, 0, 0],
    ) == 12
        && back[4..] == data
        && back[..4] == [0; 4];
    // The copy is still in the second pipe.
    let mut kept = [0u8; 8];
    let still = call(nr::READ, second[0] as u64, kept.as_mut_ptr() as u64, 8) == 8 && kept == data;
    for fd in [first[0], first[1], second[0], second[1], fd as i32] {
        call(nr::CLOSE, fd as u64, 0, 0);
    }
    call(
        nr::UNLINKAT,
        AT_FDCWD,
        b"/tmp/linux-test-splice\0".as_ptr() as u64,
        0,
    );
    checks.check(
        "splice, tee and vmsplice",
        put && copied && spliced && read_back && still,
        "data did not move through the pipes as asked",
    );
}

/// A POSIX message queue: two messages, the higher priority comes out
/// first; the attributes count what is in it.
fn message_queues(checks: &mut Checks) {
    const O_CREAT: u64 = 0o100;
    const O_EXCL: u64 = 0o200;
    let name = b"linux-test\0".as_ptr() as u64;
    let attributes = [0i64, 4, 64, 0];
    let fd = syscall(
        nr::MQ_OPEN,
        [
            name,
            O_CREAT | O_EXCL | 2,
            0o600,
            attributes.as_ptr() as u64,
            0,
            0,
        ],
    );
    let sent = fd >= 0
        && syscall(
            nr::MQ_TIMEDSEND,
            [fd as u64, b"low".as_ptr() as u64, 3, 1, 0, 0],
        ) == 0
        && syscall(
            nr::MQ_TIMEDSEND,
            [fd as u64, b"high".as_ptr() as u64, 4, 9, 0, 0],
        ) == 0;
    let mut now = [0i64; 8];
    let counted = syscall(
        nr::MQ_GETSETATTR,
        [fd as u64, 0, now.as_mut_ptr() as u64, 0, 0, 0],
    ) == 0
        && now[1] == 4
        && now[2] == 64
        && now[3] == 2;
    let mut buffer = [0u8; 64];
    let mut priority = 0u32;
    let first = syscall(
        nr::MQ_TIMEDRECEIVE,
        [
            fd as u64,
            buffer.as_mut_ptr() as u64,
            64,
            &mut priority as *mut u32 as u64,
            0,
            0,
        ],
    ) == 4
        && &buffer[..4] == b"high"
        && priority == 9;
    call(nr::CLOSE, fd as u64, 0, 0);
    let unlinked = call(nr::MQ_UNLINK, name, 0, 0) == 0 && call(nr::MQ_UNLINK, name, 0, 0) == -2;
    checks.check(
        "POSIX message queues",
        sent && counted && first && unlinked,
        "a queue did not keep its messages in priority order, or did not go",
    );
}

/// CPU time: a busy loop moves the process's CPU-time clock, an
/// `ITIMER_PROF` goes off while the program only computes, and
/// `getrusage` counts the time as user time.
fn cpu_time(checks: &mut Checks) {
    const SIGPROF: u64 = 27;
    const ITIMER_PROF: u64 = 2;
    const CLOCK_PROCESS_CPUTIME_ID: u64 = 2;
    let mut start = [0u64; 2];
    call(
        nr::CLOCK_GETTIME,
        CLOCK_PROCESS_CPUTIME_ID,
        start.as_mut_ptr() as u64,
        0,
    );
    let caught_one = catch(SIGPROF, true);
    // 20 ms of CPU time, once.
    let timer = [0u64, 0, 0, 20_000];
    let armed = call(nr::SETITIMER, ITIMER_PROF, timer.as_ptr() as u64, 0) == 0;
    // Compute, never entering the kernel, until the signal comes (or for
    // long past when it should have).
    let mut spins = 0u64;
    while caught() != SIGPROF && spins < 4_000_000_000 {
        spins = core::hint::black_box(spins + 1);
    }
    let fired = caught() == SIGPROF;
    let mut end = [0u64; 2];
    call(
        nr::CLOCK_GETTIME,
        CLOCK_PROCESS_CPUTIME_ID,
        end.as_mut_ptr() as u64,
        0,
    );
    let ran = (end[0] * 1_000_000_000 + end[1]) - (start[0] * 1_000_000_000 + start[1]);
    let mut usage = [0u64; 18];
    call(nr::GETRUSAGE, 0, usage.as_mut_ptr() as u64, 0);
    let user = usage[0] * 1_000_000 + usage[1];
    checks.check(
        "CPU time",
        caught_one && armed && fired && ran >= 20_000_000 && user >= 10_000,
        "ITIMER_PROF did not go off in a busy loop, or the CPU time did not count",
    );
}

/// `chroot`, in a child: absolute paths start at the new root and `..`
/// does not leave it.
fn change_root(checks: &mut Checks) {
    let mut buffer = [0u8; 128];
    call(
        nr::MKDIRAT,
        AT_FDCWD,
        path("/tmp/linux-test-root", &mut buffer),
        0o755,
    );
    let marker = open("/tmp/linux-test-root/inside", 0o102, 0o600);
    call(nr::CLOSE, marker as u64, 0, 0);
    let child = fork();
    if child == 0 {
        let mut buffer = [0u8; 128];
        let rooted = call(nr::CHROOT, path("/tmp/linux-test-root", &mut buffer), 0, 0) == 0;
        let mut meta = [0u8; 160];
        let inside = stat("/inside", &mut meta) == 0 && stat("/../../inside", &mut meta) == 0;
        let outside = stat("/tmp", &mut meta) != 0;
        exit(u64::from(!(rooted && inside && outside)));
    }
    let good = wait(child) == Some(0);
    call(
        nr::UNLINKAT,
        AT_FDCWD,
        path("/tmp/linux-test-root/inside", &mut buffer),
        0,
    );
    call(
        nr::UNLINKAT,
        AT_FDCWD,
        path("/tmp/linux-test-root", &mut buffer),
        0x200,
    );
    checks.check(
        "chroot",
        good,
        "absolute paths or .. did not stay inside the new root",
    );
}

/// A word the tracer reads in its tracee.
static mut TRACED_WORD: u64 = 0x7EA5_ED00_0000_0001;

/// `ptrace`: a child asks to be traced and sends itself a signal; it
/// stops, its parent sees the stop, reads a word of its memory and lets
/// it go on without the signal, and the child exits normally.
fn tracing(checks: &mut Checks) {
    const TRACEME: u64 = 0;
    const PEEKDATA: u64 = 2;
    const CONT: u64 = 7;
    const SIGUSR1: u64 = 10;
    let child = fork();
    if child == 0 {
        call(nr::PTRACE, TRACEME, 0, 0);
        call(nr::KILL, call(nr::GETPID, 0, 0, 0) as u64, SIGUSR1, 0);
        // Only if the tracer swallowed SIGUSR1.
        exit(5);
    }
    let mut status = 0u32;
    let stopped = syscall(
        nr::WAIT4,
        [child as u64, &raw mut status as u64, 0, 0, 0, 0],
    ) == child
        && status == (SIGUSR1 as u32) << 8 | 0x7F;
    let mut word = 0u64;
    let peeked = syscall(
        nr::PTRACE,
        [
            PEEKDATA,
            child as u64,
            (&raw const TRACED_WORD) as u64,
            &mut word as *mut u64 as u64,
            0,
            0,
        ],
    ) == 0
        && word == 0x7EA5_ED00_0000_0001;
    let resumed = syscall(nr::PTRACE, [CONT, child as u64, 0, 0, 0, 0]) == 0;
    let exited = wait(child) == Some(5 << 8);
    checks.check(
        "ptrace",
        stopped && peeked && resumed && exited,
        "a traced child did not stop for its tracer, or its memory or resumption went wrong",
    );
}

/// A signal that dumps core: without `RLIMIT_CORE` the child is just
/// killed; with it, the status says it dumped core and `core` is there.
fn core_dumps(checks: &mut Checks) {
    const SIGQUIT: u64 = 3;
    const RLIMIT_CORE: u64 = 4;
    let mut results = [false; 2];
    for (dump, result) in results.iter_mut().enumerate() {
        let child = fork();
        if child == 0 {
            let limit = [dump as u64 * (1 << 20); 2];
            syscall(
                nr::PRLIMIT64,
                [0, RLIMIT_CORE, limit.as_ptr() as u64, 0, 0, 0],
            );
            // Until the parent's signal ends it.
            loop {
                call(nr::NANOSLEEP, [1u64, 0].as_ptr() as u64, 0, 0);
            }
        }
        // Give the child time to set its limit.
        call(nr::NANOSLEEP, [0u64, 100_000_000].as_ptr() as u64, 0, 0);
        call(nr::KILL, child as u64, SIGQUIT, 0);
        let expected = SIGQUIT as u32 | if dump == 1 { 0x80 } else { 0 };
        *result = wait(child) == Some(expected);
    }
    let mut meta = [0u8; 160];
    let file = stat("core", &mut meta) == 0;
    call(nr::UNLINKAT, AT_FDCWD, b"core\0".as_ptr() as u64, 0);
    checks.check(
        "core dumps",
        results == [true, true] && file,
        "SIGQUIT did not end the child, or not with a core file when allowed",
    );
}

/// `pselect6` on a pipe, the nice value, and setting the wall clock.
fn select_priority_clock(checks: &mut Checks) {
    let mut ends = [0i32; 2];
    call(nr::PIPE2, ends.as_mut_ptr() as u64, 0, 0);
    let (read_end, write_end) = (ends[0] as u64, ends[1] as u64);
    // Nothing to read: the zero timeout ends it with no descriptors.
    let mut readable = [1u64 << read_end];
    let zero = [0u64; 2];
    let empty = syscall(
        nr::PSELECT6,
        [
            read_end + 1,
            readable.as_mut_ptr() as u64,
            0,
            0,
            zero.as_ptr() as u64,
            0,
        ],
    ) == 0
        && readable[0] == 0;
    write(write_end, b"x");
    let mut readable = [1u64 << read_end];
    let mut writable = [1u64 << write_end];
    let ready = syscall(
        nr::PSELECT6,
        [
            write_end.max(read_end) + 1,
            readable.as_mut_ptr() as u64,
            writable.as_mut_ptr() as u64,
            0,
            0,
            0,
        ],
    ) == 2
        && readable[0] == 1 << read_end
        && writable[0] == 1 << write_end;
    call(nr::CLOSE, read_end, 0, 0);
    call(nr::CLOSE, write_end, 0, 0);
    // getpriority gives 20 minus the nice value.
    let nice = call(nr::SETPRIORITY, 0, 0, 5) == 0 && call(nr::GETPRIORITY, 0, 0, 0) == 15;
    call(nr::SETPRIORITY, 0, 0, 0);
    // An hour forward, then back.
    let mut now = [0u64; 2];
    call(nr::CLOCK_GETTIME, 0, now.as_mut_ptr() as u64, 0);
    let later = [now[0] + 3600, now[1]];
    let set = call(nr::CLOCK_SETTIME, 0, later.as_ptr() as u64, 0) == 0;
    let mut seen = [0u64; 2];
    call(nr::CLOCK_GETTIME, 0, seen.as_mut_ptr() as u64, 0);
    let moved = set && seen[0] >= now[0] + 3600 && seen[0] < now[0] + 3700;
    call(nr::CLOCK_SETTIME, 0, now.as_ptr() as u64, 0);
    let monotonic_kept = call(nr::CLOCK_SETTIME, 1, now.as_ptr() as u64, 0) == -22;
    checks.check(
        "select, priority and clock",
        empty && ready && nice && moved && monotonic_kept,
        "pselect6, getpriority/setpriority or clock_settime was wrong",
    );
}

/// A process that gave up root: its IDs, and root's file closed to it.
/// Run in a child, which cannot become root again.
fn credentials(checks: &mut Checks) {
    const NOBODY: u64 = 65534;
    const EACCES: i64 = -13;
    const EPERM: i64 = -1;
    let fd = open("/tmp/linux-test-private", 0o102, 0o600);
    call(nr::CLOSE, fd as u64, 0, 0);
    let child = fork();
    if child == 0 {
        let dropped = call(nr::SETUID, NOBODY, 0, 0) == 0;
        let ids = call(nr::GETUID, 0, 0, 0) == NOBODY as i64
            && call(nr::GETEUID, 0, 0, 0) == NOBODY as i64;
        let refused = open("/tmp/linux-test-private", 0, 0) == EACCES;
        let mut buffer = [0; 128];
        // R_OK, by the real IDs.
        let no_access = call(
            nr::FACCESSAT,
            AT_FDCWD,
            path("/tmp/linux-test-private", &mut buffer),
            4,
        ) == EACCES;
        let stays = call(nr::SETUID, 0, 0, 0) == EPERM;
        exit(u64::from(
            !(dropped && ids && refused && no_access && stays),
        ));
    }
    let ok = wait(child) == Some(0);
    let mut buffer = [0; 128];
    call(
        nr::UNLINKAT,
        AT_FDCWD,
        path("/tmp/linux-test-private", &mut buffer),
        0,
    );
    checks.check(
        "credentials",
        ok,
        "a process that dropped root kept its rights or could not drop them",
    );
}

/// Resource limits that take effect: descriptors and file size. Run in a
/// child, which may lower its limits for good.
fn limits(checks: &mut Checks) {
    const RLIMIT_FSIZE: u64 = 1;
    const RLIMIT_NOFILE: u64 = 7;
    const SIGXFSZ: u64 = 25;
    let child = fork();
    if child == 0 {
        // Ten descriptors: 0 to 9.
        let ten = [10u64, 10];
        let lowered = syscall(
            nr::PRLIMIT64,
            [0, RLIMIT_NOFILE, ten.as_ptr() as u64, 0, 0, 0],
        ) == 0;
        let mut opened = [0i64; 20];
        let mut count = 0;
        let mut last = 0;
        while count < 20 {
            last = open("/", O_DIRECTORY, 0);
            if last < 0 {
                break;
            }
            opened[count] = last;
            count += 1;
        }
        let files_stop = lowered && last == -24 && count <= 10;
        for fd in &opened[..count] {
            call(nr::CLOSE, *fd as u64, 0, 0);
        }
        // 100 bytes of file at most; SIGXFSZ ignored, so the write fails.
        let action = [1u64, 0, 0, 0];
        syscall(
            nr::RT_SIGACTION,
            [SIGXFSZ, action.as_ptr() as u64, 0, 8, 0, 0],
        );
        let hundred = [100u64, 100];
        syscall(
            nr::PRLIMIT64,
            [0, RLIMIT_FSIZE, hundred.as_ptr() as u64, 0, 0, 0],
        );
        let fd = open("/tmp/linux-test-limit", 0o102, 0o600);
        let data = [7u8; 150];
        let cut = fd >= 0 && write(fd as u64, &data) == 100;
        let refused = write(fd as u64, &data) == -27;
        let truncated = call(nr::FTRUNCATE, fd as u64, 200, 0) == -27;
        let mut back = [0u64; 2];
        let read_back =
            call(nr::GETRLIMIT, RLIMIT_FSIZE, back.as_mut_ptr() as u64, 0) == 0 && back == hundred;
        let mut buffer = [0; 128];
        call(
            nr::UNLINKAT,
            AT_FDCWD,
            path("/tmp/linux-test-limit", &mut buffer),
            0,
        );
        // Which part failed, one bit each.
        let failed = u64::from(!files_stop)
            | u64::from(!cut) << 1
            | u64::from(!refused) << 2
            | u64::from(!truncated) << 3
            | u64::from(!read_back) << 4;
        exit(failed);
    }
    let status = wait(child);
    checks.check(
        "resource limits",
        status == Some(0),
        "RLIMIT_NOFILE (1), the cut write (2), EFBIG (4), ftruncate (8) or getrlimit (16) failed",
    );
    if status != Some(0) {
        print("    resource limits failed: ");
        print_number(u64::from(status.unwrap_or(255)));
        print("\n");
    }
}

/// A FIFO between two processes, `fchdir`, `personality`, `clock_getres`.
fn fifos(checks: &mut Checks) {
    const S_IFIFO: u64 = 0o010000;
    const O_WRONLY: u64 = 1;
    const O_NONBLOCK: u64 = 0o4000;
    let mut buffer = [0; 128];
    let made = call(
        nr::MKNODAT,
        AT_FDCWD,
        path("/tmp/linux-test-fifo", &mut buffer),
        S_IFIFO | 0o600,
    ) == 0;
    let mut status = [0u8; 160];
    let typed = stat("/tmp/linux-test-fifo", &mut status) == 0
        && u32::from_le_bytes(
            status[nr::MODE_OFFSET..nr::MODE_OFFSET + 4]
                .try_into()
                .unwrap(),
        ) == 0o010600;
    // Each side's open waits for the other.
    let child = fork();
    if child == 0 {
        let fd = open("/tmp/linux-test-fifo", O_WRONLY, 0);
        let ok = fd >= 0 && write(fd as u64, b"fifo") == 4;
        exit(if ok { 0 } else { 1 });
    }
    let fd = open("/tmp/linux-test-fifo", 0, 0);
    let mut got = [0u8; 8];
    let read = read_to_end(fd as u64, 8, &mut got);
    call(nr::CLOSE, fd as u64, 0, 0);
    let passed = fd >= 0 && read == 4 && got[..4] == *b"fifo" && wait(child) == Some(0);
    // No reader: a writer that will not wait is refused.
    let refused = open("/tmp/linux-test-fifo", O_WRONLY | O_NONBLOCK, 0) == -6;
    call(
        nr::UNLINKAT,
        AT_FDCWD,
        path("/tmp/linux-test-fifo", &mut buffer),
        0,
    );
    checks.check(
        "a FIFO between two processes",
        made && typed && passed && refused,
        "mknod did not make a FIFO, or its ends did not meet",
    );

    let directory = open("/tmp", O_DIRECTORY, 0);
    let mut cwd = [0u8; 64];
    let moved = directory >= 0
        && call(nr::FCHDIR, directory as u64, 0, 0) == 0
        && call(nr::GETCWD, cwd.as_mut_ptr() as u64, 64, 0) == 5
        && cwd[..5] == *b"/tmp\0";
    call(nr::CHDIR, path("/", &mut buffer), 0, 0);
    call(nr::CLOSE, directory as u64, 0, 0);
    const UNAME26: u64 = 0x0020000;
    let plain = call(nr::PERSONALITY, 0xFFFF_FFFF, 0, 0) == 0;
    call(nr::PERSONALITY, UNAME26, 0, 0);
    let mut name = [0u8; 6 * 65];
    call(nr::UNAME, name.as_mut_ptr() as u64, 0, 0);
    let old = name[130..134] == *b"2.6.";
    let restored = call(nr::PERSONALITY, 0, 0, 0) == UNAME26 as i64;
    let mut resolution = [u64::MAX; 2];
    // CLOCK_MONOTONIC_COARSE.
    let fine =
        call(nr::CLOCK_GETRES, 6, resolution.as_mut_ptr() as u64, 0) == 0 && resolution == [0, 1];
    checks.check(
        "fchdir, personality, clock_getres",
        moved && plain && old && restored && fine,
        "fchdir did not move, UNAME26 did not show 2.6, or clock_getres failed",
    );
}

fn disk_files(checks: &mut Checks) {
    let mut status = [0u8; 160];
    if stat("/data", &mut status) != 0 {
        return;
    }
    let fd = open("/data/linux-test", 0o102, 0o644);
    let data = [0x5au8; 10_000];
    let wrote = fd >= 0 && write(fd as u64, &data) == 10_000;
    let synced = call(nr::FSYNC, fd as u64, 0, 0) == 0 && call(nr::SYNC, 0, 0, 0) == 0;
    let mut back = [0u8; 10_000];
    let read = syscall(
        nr::PREAD64,
        [fd as u64, back.as_mut_ptr() as u64, 10_000, 0, 0, 0],
    );
    call(nr::CLOSE, fd as u64, 0, 0);
    let mut buffer = [0; 128];
    let removed = call(
        nr::UNLINKAT,
        AT_FDCWD,
        path("/data/linux-test", &mut buffer),
        0,
    ) == 0;
    let mut ends = [0i32; 2];
    call(nr::PIPE2, ends.as_mut_ptr() as u64, 0, 0);
    let pipe_refused = call(nr::FSYNC, ends[0] as u64, 0, 0) == -22;
    call(nr::CLOSE, ends[0] as u64, 0, 0);
    call(nr::CLOSE, ends[1] as u64, 0, 0);
    // Times from the wall clock, then rename, chmod, utimensat, statfs.
    let mut buffer2 = [0; 128];
    let fresh = open("/data/a", 0o102, 0o644);
    call(nr::CLOSE, fresh as u64, 0, 0);
    let mut status = [0u8; 160];
    let dated = stat("/data/a", &mut status) == 0
        && u64::from_le_bytes(status[88..96].try_into().unwrap()) > 1_700_000_000;
    let renamed = syscall(
        nr::RENAMEAT,
        [
            AT_FDCWD,
            path("/data/a", &mut buffer),
            AT_FDCWD,
            path("/data/b", &mut buffer2),
            0,
            0,
        ],
    ) == 0
        && stat("/data/a", &mut status) == -2
        && stat("/data/b", &mut status) == 0;
    let chmodded = syscall(
        nr::FCHMODAT,
        [AT_FDCWD, path("/data/b", &mut buffer), 0o600, 0, 0, 0],
    ) == 0
        && stat("/data/b", &mut status) == 0
        && u32::from_le_bytes(
            status[nr::MODE_OFFSET..nr::MODE_OFFSET + 4]
                .try_into()
                .unwrap(),
        ) == 0o100600;
    let times = [5u64, 0, 12345, 0];
    let touched = syscall(
        nr::UTIMENSAT,
        [
            AT_FDCWD,
            path("/data/b", &mut buffer),
            times.as_ptr() as u64,
            0,
            0,
            0,
        ],
    ) == 0
        && stat("/data/b", &mut status) == 0
        && u64::from_le_bytes(status[88..96].try_into().unwrap()) == 12345;
    let mut fs = [0u64; 15];
    let counted = call(
        nr::STATFS,
        path("/data", &mut buffer),
        fs.as_mut_ptr() as u64,
        0,
    ) == 0
        && fs[0] == 0x4b4c_4653
        && fs[3] > 0;
    call(nr::UNLINKAT, AT_FDCWD, path("/data/b", &mut buffer), 0);
    checks.check(
        "rename, chmod, times, statfs",
        dated && renamed && chmodded && touched && counted,
        "a file on /data did not move, change mode, take times, or the file system did not report",
    );
    checks.check(
        "files on /data",
        wrote && synced && read == 10_000 && back == data && removed && pipe_refused,
        "a file on /data did not write, sync, read back and go",
    );
}

const AF_INET: u64 = 2;
const SOCK_STREAM: u64 = 1;
const SOCK_DGRAM: u64 = 2;
const SOCK_NONBLOCK: u64 = 0o4000;
const EAGAIN: i64 = -11;

/// A `struct sockaddr_in` for 127.0.0.1 and `port`.
fn loopback(port: u16) -> [u8; 16] {
    let mut address = [0u8; 16];
    address[..2].copy_from_slice(&(AF_INET as u16).to_le_bytes());
    address[2..4].copy_from_slice(&port.to_be_bytes());
    address[4..8].copy_from_slice(&[127, 0, 0, 1]);
    address
}

fn port_of(address: &[u8; 16]) -> u16 {
    u16::from_be_bytes([address[2], address[3]])
}

/// Read until the end (or `len` bytes) from `fd`.
fn read_to_end(fd: u64, len: usize, into: &mut [u8]) -> usize {
    let mut done = 0;
    while done < len {
        let read = call(
            nr::READ,
            fd,
            into[done..].as_mut_ptr() as u64,
            (len - done) as u64,
        );
        if read <= 0 {
            break;
        }
        done += read as usize;
    }
    done
}

/// TCP and UDP over loopback, between this process and a child.
fn network(checks: &mut Checks) {
    let server = call(nr::SOCKET, AF_INET, SOCK_STREAM, 0);
    let address = loopback(7777);
    let bound = server >= 0
        && call(nr::BIND, server as u64, address.as_ptr() as u64, 16) == 0
        && call(nr::LISTEN, server as u64, 8, 0) == 0;
    checks.check(
        "socket, bind, listen",
        bound,
        "a TCP listener on 127.0.0.1:7777 failed",
    );
    if !bound {
        return;
    }
    let server = server as u64;
    static mut DATA: [u8; 100_000] = [0; 100_000];
    // SAFETY: one thread, before the fork.
    let data = unsafe { &mut *(&raw mut DATA) };
    for (index, byte) in data.iter_mut().enumerate() {
        *byte = (index % 249) as u8;
    }
    let child = fork();
    if child == 0 {
        let client = call(nr::SOCKET, AF_INET, SOCK_STREAM, 0) as u64;
        let connected = call(nr::CONNECT, client, address.as_ptr() as u64, 16) == 0;
        let sent = write(client, data) == data.len() as i64;
        let half_closed = call(nr::SHUTDOWN, client, 1, 0) == 0;
        let mut reply = [0u8; 8];
        let got = read_to_end(client, 8, &mut reply);
        let ok = connected && sent && half_closed && got == 3 && &reply[..3] == b"bye";
        exit(if ok { 0 } else { 1 });
    }
    let mut peer = [0u8; 16];
    let mut len = 16u32;
    let accepted = syscall(
        nr::ACCEPT4,
        [
            server,
            peer.as_mut_ptr() as u64,
            &raw mut len as u64,
            0,
            0,
            0,
        ],
    );
    let mut received = [0u8; 100_000];
    let got = if accepted >= 0 {
        read_to_end(accepted as u64, data.len(), &mut received)
    } else {
        0
    };
    // The client shut down its side: the end of the stream, then a reply.
    let mut extra = [0u8; 1];
    let ended = accepted >= 0 && call(nr::READ, accepted as u64, extra.as_mut_ptr() as u64, 1) == 0;
    let replied = accepted >= 0 && write(accepted as u64, b"bye") == 3;
    let mut local = [0u8; 16];
    let mut local_len = 16u32;
    let named = call(
        nr::GETSOCKNAME,
        accepted as u64,
        local.as_mut_ptr() as u64,
        &raw mut local_len as u64,
    ) == 0
        && port_of(&local) == 7777;
    let mut other = [0u8; 16];
    let mut other_len = 16u32;
    let peered = call(
        nr::GETPEERNAME,
        accepted as u64,
        other.as_mut_ptr() as u64,
        &raw mut other_len as u64,
    ) == 0
        && port_of(&other) == port_of(&peer)
        && port_of(&peer) != 0;
    call(nr::CLOSE, accepted as u64, 0, 0);
    checks.check(
        "tcp over loopback",
        accepted >= 0
            && got == data.len()
            && received[..] == data[..]
            && ended
            && replied
            && wait(child) == Some(0),
        "100 kB did not go from a child to its parent and a reply back",
    );
    checks.check(
        "socket names",
        named && peered && len == 16,
        "getsockname or getpeername is wrong",
    );

    // Non-blocking: nothing waits, EAGAIN says so.
    let flags = call(nr::FCNTL, server, 3, 0);
    call(nr::FCNTL, server, 4, 0o4000);
    let would_block = call(nr::ACCEPT4, server, 0, 0) == EAGAIN;
    let flagged = call(nr::FCNTL, server, 3, 0) & 0o4000 != 0 && flags & 0o4000 == 0;
    call(nr::FCNTL, server, 4, 0);
    let mut ends = [0i32; 2];
    call(nr::PIPE2, ends.as_mut_ptr() as u64, 0o4000, 0);
    let mut byte = [0u8; 1];
    let pipe_empty = call(nr::READ, ends[0] as u64, byte.as_mut_ptr() as u64, 1) == EAGAIN;
    call(nr::CLOSE, ends[0] as u64, 0, 0);
    call(nr::CLOSE, ends[1] as u64, 0, 0);
    checks.check(
        "O_NONBLOCK",
        would_block && flagged && pipe_empty,
        "F_SETFL O_NONBLOCK, or a non-blocking pipe, waited",
    );

    // poll sees a connection waiting on the listener.
    let client = call(nr::SOCKET, AF_INET, SOCK_STREAM | SOCK_NONBLOCK, 0) as u64;
    let started = call(nr::CONNECT, client, address.as_ptr() as u64, 16);
    let mut entry = [0u8; 8];
    entry[..4].copy_from_slice(&(server as i32).to_le_bytes());
    entry[4..6].copy_from_slice(&1u16.to_le_bytes());
    let timeout = [1u64, 0];
    let ready = syscall(
        nr::PPOLL,
        [
            entry.as_mut_ptr() as u64,
            1,
            timeout.as_ptr() as u64,
            0,
            8,
            0,
        ],
    ) == 1
        && u16::from_le_bytes([entry[6], entry[7]]) & 1 != 0;
    let accepted = call(nr::ACCEPT4, server, 0, 0);
    let mut nothing = [0u8; 4];
    let empty = accepted >= 0
        && syscall(
            nr::RECVFROM,
            [client, nothing.as_mut_ptr() as u64, 4, 0, 0, 0],
        ) == EAGAIN;
    call(nr::CLOSE, accepted as u64, 0, 0);
    call(nr::CLOSE, client, 0, 0);
    checks.check(
        "poll on sockets",
        (started == 0 || started == -115) && ready && empty,
        "a waiting connection did not show, or an empty socket waited",
    );
    call(nr::CLOSE, server, 0, 0);

    let refused = call(nr::SOCKET, AF_INET, SOCK_STREAM, 0) as u64;
    let nobody = loopback(1);
    checks.check(
        "connection refused",
        call(nr::CONNECT, refused, nobody.as_ptr() as u64, 16) == -111,
        "a connection to a closed port was not refused",
    );
    call(nr::CLOSE, refused, 0, 0);

    let a = call(nr::SOCKET, AF_INET, SOCK_DGRAM, 0) as u64;
    let b = call(nr::SOCKET, AF_INET, SOCK_DGRAM, 0) as u64;
    let (at_a, at_b) = (loopback(6001), loopback(6002));
    let bound = call(nr::BIND, a, at_a.as_ptr() as u64, 16) == 0
        && call(nr::BIND, b, at_b.as_ptr() as u64, 16) == 0;
    let sent = syscall(
        nr::SENDTO,
        [
            a,
            b"datagram".as_ptr() as u64,
            8,
            0,
            at_b.as_ptr() as u64,
            16,
        ],
    ) == 8;
    let mut buffer = [0u8; 16];
    let mut from = [0u8; 16];
    let mut from_len = 16u32;
    let got = syscall(
        nr::RECVFROM,
        [
            b,
            buffer.as_mut_ptr() as u64,
            16,
            0,
            from.as_mut_ptr() as u64,
            &raw mut from_len as u64,
        ],
    );
    call(nr::CLOSE, a, 0, 0);
    call(nr::CLOSE, b, 0, 0);
    checks.check(
        "udp over loopback",
        bound && sent && got == 8 && &buffer[..8] == b"datagram" && port_of(&from) == 6001,
        "a datagram did not arrive with its sender's address",
    );
}

/// `setsockopt` of an `int`.
fn set_int(fd: u64, level: u64, name: u64, value: i32) -> i64 {
    syscall(
        nr::SETSOCKOPT,
        [fd, level, name, &raw const value as u64, 4, 0],
    )
}

/// `getsockopt` of an `int`, or the error.
fn get_int(fd: u64, level: u64, name: u64) -> Result<i32, i64> {
    let mut value = 0i32;
    let mut len = 4u32;
    let result = syscall(
        nr::GETSOCKOPT,
        [
            fd,
            level,
            name,
            &raw mut value as u64,
            &raw mut len as u64,
            0,
        ],
    );
    if result == 0 { Ok(value) } else { Err(result) }
}

/// Socket options read back as Linux gives them, MSG_PEEK, and
/// SO_REUSEADDR against a connection in TIME_WAIT.
fn socket_options(checks: &mut Checks) {
    const SOL_SOCKET: u64 = 1;
    const SO_REUSEADDR: u64 = 2;
    const SO_SNDBUF: u64 = 7;
    const SO_RCVBUF: u64 = 8;
    const SO_KEEPALIVE: u64 = 9;
    const IPPROTO_TCP: u64 = 6;
    const TCP_NODELAY: u64 = 1;
    const TCP_MAXSEG: u64 = 2;
    const TCP_KEEPIDLE: u64 = 4;
    const TCP_KEEPCNT: u64 = 6;
    const TCP_USER_TIMEOUT: u64 = 18;
    const MSG_PEEK: u64 = 2;
    const EINVAL: i64 = -22;
    const EADDRINUSE: i64 = -98;
    let socket = call(nr::SOCKET, AF_INET, SOCK_STREAM, 0) as u64;
    let set = set_int(socket, SOL_SOCKET, SO_RCVBUF, 10_000) == 0
        && set_int(socket, SOL_SOCKET, SO_SNDBUF, 1) == 0
        && set_int(socket, SOL_SOCKET, SO_KEEPALIVE, 1) == 0
        && set_int(socket, IPPROTO_TCP, TCP_NODELAY, 1) == 0
        && set_int(socket, IPPROTO_TCP, TCP_MAXSEG, 1000) == 0
        && set_int(socket, IPPROTO_TCP, TCP_KEEPIDLE, 60) == 0
        && set_int(socket, IPPROTO_TCP, TCP_USER_TIMEOUT, 1500) == 0;
    let refused = set_int(socket, IPPROTO_TCP, TCP_KEEPIDLE, 0) == EINVAL
        && set_int(socket, IPPROTO_TCP, TCP_KEEPCNT, 128) == EINVAL
        && set_int(socket, IPPROTO_TCP, TCP_MAXSEG, 10) == EINVAL
        && set_int(socket, IPPROTO_TCP, TCP_USER_TIMEOUT, -1) == EINVAL;
    // Buffers come back doubled, the send buffer no smaller than Linux's
    // least.
    let read = get_int(socket, SOL_SOCKET, SO_RCVBUF) == Ok(20_000)
        && get_int(socket, SOL_SOCKET, SO_SNDBUF) == Ok(4608)
        && get_int(socket, SOL_SOCKET, SO_KEEPALIVE) == Ok(1)
        && get_int(socket, IPPROTO_TCP, TCP_NODELAY) == Ok(1)
        && get_int(socket, IPPROTO_TCP, TCP_MAXSEG) == Ok(1000)
        && get_int(socket, IPPROTO_TCP, TCP_KEEPIDLE) == Ok(60)
        && get_int(socket, IPPROTO_TCP, TCP_USER_TIMEOUT) == Ok(1500)
        && get_int(socket, SOL_SOCKET, SO_REUSEADDR) == Ok(0);
    call(nr::CLOSE, socket, 0, 0);
    checks.check(
        "socket options",
        set && refused && read,
        "SO_RCVBUF, SO_SNDBUF, SO_KEEPALIVE or a TCP option did not read back as set",
    );

    // A listener with SO_REUSEADDR; its connection closed first from its
    // side lingers in TIME_WAIT. Another socket may take the port with
    // SO_REUSEADDR, not without.
    let address = loopback(7795);
    let server = call(nr::SOCKET, AF_INET, SOCK_STREAM, 0) as u64;
    let listening = set_int(server, SOL_SOCKET, SO_REUSEADDR, 1) == 0
        && get_int(server, SOL_SOCKET, SO_REUSEADDR) == Ok(1)
        && call(nr::BIND, server, address.as_ptr() as u64, 16) == 0
        && call(nr::LISTEN, server, 4, 0) == 0;
    let client = call(nr::SOCKET, AF_INET, SOCK_STREAM, 0) as u64;
    let connected = call(nr::CONNECT, client, address.as_ptr() as u64, 16) == 0;
    let accepted = call(nr::ACCEPT4, server, 0, 0);
    let sent = accepted >= 0 && write(client, b"peek") == 4;
    let mut buffer = [0u8; 8];
    let peeked = accepted >= 0
        && syscall(
            nr::RECVFROM,
            [
                accepted as u64,
                buffer.as_mut_ptr() as u64,
                8,
                MSG_PEEK,
                0,
                0,
            ],
        ) == 4
        && call(nr::READ, accepted as u64, buffer.as_mut_ptr() as u64, 8) == 4
        && &buffer[..4] == b"peek";
    // The accepted side closes first, then the client: the accepted
    // connection waits in TIME_WAIT.
    call(nr::CLOSE, accepted as u64, 0, 0);
    call(nr::CLOSE, client, 0, 0);
    call(nr::CLOSE, server, 0, 0);
    let plain = call(nr::SOCKET, AF_INET, SOCK_STREAM, 0) as u64;
    let in_use = call(nr::BIND, plain, address.as_ptr() as u64, 16) == EADDRINUSE;
    call(nr::CLOSE, plain, 0, 0);
    let again = call(nr::SOCKET, AF_INET, SOCK_STREAM, 0) as u64;
    let reused = set_int(again, SOL_SOCKET, SO_REUSEADDR, 1) == 0
        && call(nr::BIND, again, address.as_ptr() as u64, 16) == 0
        && call(nr::LISTEN, again, 4, 0) == 0;
    call(nr::CLOSE, again, 0, 0);
    checks.check(
        "SO_REUSEADDR and MSG_PEEK",
        listening && connected && sent && peeked && in_use && reused,
        "a port in TIME_WAIT was not taken as SO_REUSEADDR allows, or MSG_PEEK took the data",
    );
}

/// SO_LINGER: read back as set; on for no time, `close` resets the
/// connection, after what was sent; on for a time, `close` waits for the
/// goodbye to be acknowledged, at once on loopback.
fn lingering(checks: &mut Checks) {
    const SOL_SOCKET: u64 = 1;
    const SO_LINGER: u64 = 13;
    const EINVAL: i64 = -22;
    const ECONNRESET: i64 = -104;
    let linger = |fd: u64, on: i32, seconds: i32| {
        let value = [on, seconds];
        syscall(
            nr::SETSOCKOPT,
            [fd, SOL_SOCKET, SO_LINGER, value.as_ptr() as u64, 8, 0],
        )
    };
    let read_back = |fd: u64| {
        let mut value = [0i32; 2];
        let mut len = 8u32;
        let result = syscall(
            nr::GETSOCKOPT,
            [
                fd,
                SOL_SOCKET,
                SO_LINGER,
                value.as_mut_ptr() as u64,
                &raw mut len as u64,
                0,
            ],
        );
        (result, value, len)
    };
    let address = loopback(7796);
    let server = call(nr::SOCKET, AF_INET, SOCK_STREAM, 0) as u64;
    let listening = call(nr::BIND, server, address.as_ptr() as u64, 16) == 0
        && call(nr::LISTEN, server, 4, 0) == 0;
    let client = call(nr::SOCKET, AF_INET, SOCK_STREAM, 0) as u64;
    let short = [1i32];
    let set = read_back(client) == (0, [0, 0], 8)
        && syscall(
            nr::SETSOCKOPT,
            [client, SOL_SOCKET, SO_LINGER, short.as_ptr() as u64, 4, 0],
        ) == EINVAL
        && linger(client, 1, 0) == 0
        && read_back(client) == (0, [1, 0], 8);
    let connected = call(nr::CONNECT, client, address.as_ptr() as u64, 16) == 0;
    let accepted = call(nr::ACCEPT4, server, 0, 0);
    let sent = write(client, b"last") == 4;
    call(nr::CLOSE, client, 0, 0);
    let mut buffer = [0u8; 8];
    let reset = accepted >= 0
        && call(nr::READ, accepted as u64, buffer.as_mut_ptr() as u64, 8) == 4
        && call(nr::READ, accepted as u64, buffer.as_mut_ptr() as u64, 8) == ECONNRESET;
    call(nr::CLOSE, accepted as u64, 0, 0);
    // Each step runs whatever the last gave, so that a failure cannot
    // leave `accept` waiting for a connection that never comes.
    let client = call(nr::SOCKET, AF_INET, SOCK_STREAM, 0) as u64;
    let waited = linger(client, 1, 5) == 0;
    let waited = read_back(client) == (0, [1, 5], 8) && waited;
    let waited = call(nr::CONNECT, client, address.as_ptr() as u64, 16) == 0 && waited;
    let accepted = call(nr::ACCEPT4, server, 0, 0);
    let closed = call(nr::CLOSE, client, 0, 0) == 0
        && accepted >= 0
        && call(nr::READ, accepted as u64, buffer.as_mut_ptr() as u64, 8) == 0;
    call(nr::CLOSE, accepted as u64, 0, 0);
    call(nr::CLOSE, server, 0, 0);
    checks.check(
        "SO_LINGER",
        listening && set && connected && sent && reset && waited && closed,
        "SO_LINGER did not read back, reset the connection or let close finish",
    );
}

/// `TCP_INFO` in Linux 7.3.5's 280-byte layout: the state, a connection's
/// segment size and bytes, a listener's backlog, and a shorter buffer
/// cut to fit.
fn tcp_info(checks: &mut Checks) {
    const IPPROTO_TCP: u64 = 6;
    const TCP_INFO: u64 = 11;
    let info = |fd: u64, len: u32| {
        let mut value = [0u8; 300];
        let mut len = len;
        let result = syscall(
            nr::GETSOCKOPT,
            [
                fd,
                IPPROTO_TCP,
                TCP_INFO,
                value.as_mut_ptr() as u64,
                &raw mut len as u64,
                0,
            ],
        );
        (result, value, len)
    };
    let u32_at = |value: &[u8; 300], at: usize| {
        u32::from_le_bytes([value[at], value[at + 1], value[at + 2], value[at + 3]])
    };
    let u64_at = |value: &[u8; 300], at: usize| {
        let mut bytes = [0u8; 8];
        bytes.copy_from_slice(&value[at..at + 8]);
        u64::from_le_bytes(bytes)
    };
    let address = loopback(7797);
    let server = call(nr::SOCKET, AF_INET, SOCK_STREAM, 0) as u64;
    // A fresh socket: closed, with Linux's first timeout and segment size.
    let (result, fresh, len) = info(server, 300);
    let fresh = result == 0
        && len == 280
        && fresh[0] == 7
        && u32_at(&fresh, 8) == 1_000_000
        && u32_at(&fresh, 16) == 536;
    let listening = call(nr::BIND, server, address.as_ptr() as u64, 16) == 0
        && call(nr::LISTEN, server, 4, 0) == 0;
    let client = call(nr::SOCKET, AF_INET, SOCK_STREAM, 0) as u64;
    let connected = call(nr::CONNECT, client, address.as_ptr() as u64, 16) == 0;
    // One connection waits in the queue of at most four.
    let (result, queued, _) = info(server, 280);
    let queued =
        result == 0 && queued[0] == 10 && u32_at(&queued, 24) == 1 && u32_at(&queued, 28) == 4;
    let accepted = call(nr::ACCEPT4, server, 0, 0);
    let sent = write(client, b"twelve bytes") == 12;
    let mut buffer = [0u8; 16];
    let read =
        accepted >= 0 && call(nr::READ, accepted as u64, buffer.as_mut_ptr() as u64, 16) == 12;
    // The bytes and the segment size of both ends; timestamps, SACK and
    // window scaling agreed. A short buffer gets the start.
    let (result, ours, _) = info(client, 280);
    let ours = result == 0
        && ours[0] == 1
        && ours[5] & 7 == 7
        && u32_at(&ours, 16) > 536
        && u64_at(&ours, 200) == 12
        && u64_at(&ours, 120) == 12;
    let (result, theirs, len) = info(accepted as u64, 104);
    let theirs = result == 0
        && len == 104
        && theirs[0] == 1
        && u32_at(&theirs, 100) == 0
        && theirs[104..].iter().all(|&byte| byte == 0);
    let (result, all, _) = info(accepted as u64, 280);
    let received = result == 0 && u64_at(&all, 128) == 12 && u32_at(&all, 152) == 1;
    call(nr::CLOSE, client, 0, 0);
    call(nr::CLOSE, accepted as u64, 0, 0);
    call(nr::CLOSE, server, 0, 0);
    checks.check(
        "TCP_INFO",
        fresh && listening && connected && queued && sent && read && ours && theirs && received,
        "TCP_INFO did not give Linux's layout of the state, the queue or the bytes",
    );
}

/// `/proc/sys/net/ipv4`: Linux's defaults, writes checked, and a new
/// connection doing as the settings say (no timestamps once they are
/// off, which `TCP_INFO` tells).
fn tcp_settings(checks: &mut Checks) {
    const O_WRONLY: u64 = 1;
    const EINVAL: i64 = -22;
    let put = |name: &str, text: &[u8]| {
        let fd = open(name, O_WRONLY, 0);
        let wrote = call(
            nr::WRITE,
            fd as u64,
            text.as_ptr() as u64,
            text.len() as u64,
        );
        call(nr::CLOSE, fd as u64, 0, 0);
        wrote
    };
    let read = |name: &str| {
        let mut text = [0u8; 64];
        let len = slurp(name, &mut text);
        (text, len)
    };
    let is = |name: &str, want: &[u8]| {
        let (text, len) = read(name);
        &text[..len] == want
    };
    // The options a connection over loopback agreed, as TCP_INFO has them.
    let agreed = |port: u16| {
        let address = loopback(port);
        let server = call(nr::SOCKET, AF_INET, SOCK_STREAM, 0) as u64;
        let client = call(nr::SOCKET, AF_INET, SOCK_STREAM, 0) as u64;
        let mut info = [0u8; 8];
        let mut len = 8u32;
        let ok = call(nr::BIND, server, address.as_ptr() as u64, 16) == 0
            && call(nr::LISTEN, server, 4, 0) == 0
            && call(nr::CONNECT, client, address.as_ptr() as u64, 16) == 0
            && syscall(
                nr::GETSOCKOPT,
                [
                    client,
                    6,
                    11,
                    info.as_mut_ptr() as u64,
                    &raw mut len as u64,
                    0,
                ],
            ) == 0;
        let accepted = call(nr::ACCEPT4, server, 0, 0);
        call(nr::CLOSE, accepted as u64, 0, 0);
        call(nr::CLOSE, client, 0, 0);
        call(nr::CLOSE, server, 0, 0);
        ok.then_some(info[5])
    };
    let defaults = is("/proc/sys/net/ipv4/tcp_ecn", b"2\n")
        && is("/proc/sys/net/ipv4/tcp_tw_reuse", b"2\n")
        && is("/proc/sys/net/ipv4/tcp_timestamps", b"1\n")
        && read("/proc/sys/net/ipv4/tcp_rmem").1 > 0;
    let checked = put("/proc/sys/net/ipv4/tcp_ecn", b"9\n") == EINVAL
        && is("/proc/sys/net/ipv4/tcp_ecn", b"2\n");
    let before = agreed(7798).is_some_and(|options| options & 1 == 1);
    let off = put("/proc/sys/net/ipv4/tcp_timestamps", b"0\n") == 2;
    let without = agreed(7799).is_some_and(|options| options & 1 == 0);
    let back = put("/proc/sys/net/ipv4/tcp_timestamps", b"1\n") == 2;
    let again = agreed(7800).is_some_and(|options| options & 1 == 1);
    checks.check(
        "TCP settings",
        defaults && checked && before && off && without && back && again,
        "/proc/sys/net/ipv4 did not read, check its writes or reach new connections",
    );
}

const AF_INET6: u64 = 10;

/// A `struct sockaddr_in6` for `address` and `port`.
fn inet6(address: [u8; 16], port: u16) -> [u8; 28] {
    let mut bytes = [0u8; 28];
    bytes[..2].copy_from_slice(&(AF_INET6 as u16).to_le_bytes());
    bytes[2..4].copy_from_slice(&port.to_be_bytes());
    bytes[8..24].copy_from_slice(&address);
    bytes
}

/// IPv6 over loopback, and one IPv6 listener taking an IPv4 client too,
/// who shows up with a mapped address.
fn network6(checks: &mut Checks) {
    let mut one = [0u8; 16];
    one[15] = 1;
    let mut mapped = [0u8; 16];
    mapped[10..12].copy_from_slice(&[0xff, 0xff]);
    mapped[12..].copy_from_slice(&[127, 0, 0, 1]);
    let server = call(nr::SOCKET, AF_INET6, SOCK_STREAM, 0) as u64;
    let any = inet6([0; 16], 7778);
    let listening =
        call(nr::BIND, server, any.as_ptr() as u64, 28) == 0 && call(nr::LISTEN, server, 8, 0) == 0;
    let old = call(nr::SOCKET, AF_INET, SOCK_STREAM, 0) as u64;
    let to = loopback(7778);
    let old_connected = call(nr::CONNECT, old, to.as_ptr() as u64, 16) == 0;
    let mut peer = [0u8; 28];
    let mut peer_len = 28u32;
    let accepted = syscall(
        nr::ACCEPT4,
        [
            server,
            peer.as_mut_ptr() as u64,
            &raw mut peer_len as u64,
            0,
            0,
            0,
        ],
    );
    let seen_mapped = accepted >= 0 && peer_len == 28 && peer[8..24] == mapped;
    let new = call(nr::SOCKET, AF_INET6, SOCK_STREAM, 0) as u64;
    let to = inet6(one, 7778);
    let new_connected = call(nr::CONNECT, new, to.as_ptr() as u64, 28) == 0;
    let second = syscall(
        nr::ACCEPT4,
        [
            server,
            peer.as_mut_ptr() as u64,
            &raw mut peer_len as u64,
            0,
            0,
            0,
        ],
    );
    let seen_six = second >= 0 && peer[8..24] == one;
    let sent = write(new, b"six") == 3;
    let mut buffer = [0u8; 8];
    let got = second >= 0 && read_to_end(second as u64, 3, &mut buffer) == 3;
    for fd in [old, new, server, accepted as u64, second as u64] {
        call(nr::CLOSE, fd, 0, 0);
    }
    checks.check(
        "ipv6 and the dual stack",
        listening && old_connected && seen_mapped && new_connected && seen_six && sent && got,
        "an IPv6 listener on :: did not take an IPv4 and an IPv6 client",
    );
}

/// The host name as `uname` says it.
fn node_name() -> [u8; 65] {
    let mut name = [0u8; 6 * 65];
    call(nr::UNAME, name.as_mut_ptr() as u64, 0, 0);
    name[65..130].try_into().unwrap()
}

/// A UTS namespace: a child that makes one names its host apart from its
/// parent, sees another `/proc/self/ns/uts`, and comes back with
/// `setns`.
fn uts_namespace(checks: &mut Checks) {
    const CLONE_NEWUTS: u64 = 0x400_0000;
    let before = node_name();
    let link = |out: &mut [u8; 64]| {
        let mut buffer = [0u8; 128];
        syscall(
            nr::READLINKAT,
            [
                AT_FDCWD,
                path("/proc/self/ns/uts", &mut buffer),
                out.as_mut_ptr() as u64,
                64,
                0,
                0,
            ],
        )
    };
    let number = || {
        let mut out = [0u8; 160];
        stat("/proc/self/ns/uts", &mut out);
        u64::from_le_bytes(out[8..16].try_into().unwrap())
    };
    let child = fork();
    if child == 0 {
        let mut old_link = [0u8; 64];
        let old_len = link(&mut old_link);
        let old_number = number();
        let old = open("/proc/self/ns/uts", 0, 0);
        let unshared = call(nr::UNSHARE, CLONE_NEWUTS, 0, 0) == 0;
        let named = call(nr::SETHOSTNAME, b"inside".as_ptr() as u64, 6, 0) == 0;
        let inside = &node_name()[..7] == b"inside\0";
        let mut new_link = [0u8; 64];
        let new_len = link(&mut new_link);
        let moved =
            new_len > 0 && (new_len, new_link) != (old_len, old_link) && number() != old_number;
        let back = old >= 0
            && call(nr::SETNS, old as u64, CLONE_NEWUTS, 0) == 0
            && node_name() == before
            && number() == old_number;
        exit(u64::from(!(unshared && named && inside && moved && back)));
    }
    let status = wait(child);
    checks.check(
        "uts namespaces",
        status == Some(0) && node_name() == before,
        "a UTS namespace did not keep its host name apart, or setns did not bring the child back",
    );
}

/// A network namespace: a stack of its own whose loopback starts down
/// (nothing is reachable), and, once up, without its parent's listeners.
fn network_namespace(checks: &mut Checks) {
    const CLONE_NEWNET: u64 = 0x4000_0000;
    const SIOCGIFFLAGS: u64 = 0x8913;
    const SIOCSIFFLAGS: u64 = 0x8914;
    const ENETUNREACH: i64 = -101;
    const ECONNREFUSED: i64 = -111;
    let server = call(nr::SOCKET, AF_INET, SOCK_STREAM, 0) as u64;
    let address = loopback(7790);
    let listening = call(nr::BIND, server, address.as_ptr() as u64, 16) == 0
        && call(nr::LISTEN, server, 8, 0) == 0;
    let child = fork();
    if child == 0 {
        let unshared = call(nr::UNSHARE, CLONE_NEWNET, 0, 0) == 0;
        let first = call(nr::SOCKET, AF_INET, SOCK_STREAM, 0) as u64;
        let unreachable = call(nr::CONNECT, first, address.as_ptr() as u64, 16) == ENETUNREACH;
        let mut ifreq = [0u8; 40];
        ifreq[..2].copy_from_slice(b"lo");
        let down = call(nr::IOCTL, first, SIOCGIFFLAGS, ifreq.as_mut_ptr() as u64) == 0
            && ifreq[16] & 1 == 0;
        ifreq[16] |= 1;
        let up = call(nr::IOCTL, first, SIOCSIFFLAGS, ifreq.as_mut_ptr() as u64) == 0;
        let second = call(nr::SOCKET, AF_INET, SOCK_STREAM, 0) as u64;
        let apart = call(nr::CONNECT, second, address.as_ptr() as u64, 16) == ECONNREFUSED;
        exit(u64::from(!(unshared && unreachable && down && up && apart)));
    }
    let status = wait(child);
    let client = call(nr::SOCKET, AF_INET, SOCK_STREAM, 0) as u64;
    let still = call(nr::CONNECT, client, address.as_ptr() as u64, 16) == 0;
    call(nr::CLOSE, client, 0, 0);
    call(nr::CLOSE, server, 0, 0);
    checks.check(
        "network namespaces",
        listening && status == Some(0) && still,
        "a network namespace shared its parent's stack, or its loopback was not down at first",
    );
}

/// A user namespace: IDs look as its maps say (65534 before they are
/// written), each map is written once, and IDs it does not map cannot be
/// taken.
fn user_namespace(checks: &mut Checks) {
    const CLONE_NEWUSER: u64 = 0x1000_0000;
    const O_WRONLY: u64 = 1;
    let child = fork();
    if child == 0 {
        let unshared = call(nr::UNSHARE, CLONE_NEWUSER, 0, 0) == 0;
        let unmapped = call(nr::GETUID, 0, 0, 0) == 65534;
        let put = |name: &str, text: &[u8]| {
            let fd = open(name, O_WRONLY, 0);
            let wrote = call(
                nr::WRITE,
                fd as u64,
                text.as_ptr() as u64,
                text.len() as u64,
            );
            call(nr::CLOSE, fd as u64, 0, 0);
            wrote == text.len() as i64
        };
        let mapped = put("/proc/self/uid_map", b"1000 0 1")
            && put("/proc/self/setgroups", b"deny")
            && put("/proc/self/gid_map", b"2000 0 1");
        let seen = call(nr::GETUID, 0, 0, 0) == 1000 && call(nr::GETGID, 0, 0, 0) == 2000;
        let mut out = [0u8; 160];
        stat("/", &mut out);
        let owner = u32::from_le_bytes(
            out[if cfg!(target_arch = "x86_64") { 28 } else { 24 }..][..4]
                .try_into()
                .unwrap(),
        );
        let once = !put("/proc/self/uid_map", b"0 0 1");
        let refused = call(nr::SETUID, 5, 0, 0) == -22 && call(nr::SETUID, 1000, 0, 0) == 0;
        exit(u64::from(
            !(unshared && unmapped && mapped && seen && owner == 1000 && once && refused),
        ));
    }
    checks.check(
        "user namespaces",
        wait(child) == Some(0),
        "a user namespace did not show IDs through its maps, or let them be written twice",
    );
}

/// A PID namespace: after `unshare(CLONE_NEWPID)` the next child is
/// process 1 there with no parent it can see, its child is process 2, and
/// processes outside are not there to signal.
fn pid_namespace(checks: &mut Checks) {
    const CLONE_NEWPID: u64 = 0x2000_0000;
    const ESRCH: i64 = -3;
    let helper = fork();
    if helper == 0 {
        let me = call(nr::GETPID, 0, 0, 0);
        let unshared = call(nr::UNSHARE, CLONE_NEWPID, 0, 0) == 0;
        let still = call(nr::GETPID, 0, 0, 0) == me;
        let first = fork();
        if first == 0 {
            let one = call(nr::GETPID, 0, 0, 0) == 1 && call(nr::GETPPID, 0, 0, 0) == 0;
            let second = fork();
            if second == 0 {
                let two = call(nr::GETPID, 0, 0, 0) == 2 && call(nr::GETPPID, 0, 0, 0) == 1;
                exit(u64::from(!two));
            }
            let reaped = second == 2 && wait(2) == Some(0);
            // The helper outside, by its number there, is nobody here.
            let hidden = me <= 2 || call(nr::KILL, me as u64, 0, 0) == ESRCH;
            exit(u64::from(!(one && reaped && hidden)));
        }
        let outside = first > 2 && wait(first) == Some(0);
        exit(u64::from(!(unshared && still && outside)));
    }
    checks.check(
        "pid namespaces",
        wait(helper) == Some(0),
        "a PID namespace did not number its processes from 1, or showed what is outside",
    );
}

/// A mount namespace: what a child mounts in one, and writes there, its
/// parent does not see.
fn mount_namespace(checks: &mut Checks) {
    const CLONE_NEWNS: u64 = 0x2_0000;
    const O_WRONLY: u64 = 1;
    const O_CREAT: u64 = 0o100;
    let mut buffer = [0u8; 128];
    call(
        nr::MKDIRAT,
        AT_FDCWD,
        path("/tmp/mntns", &mut buffer),
        0o755,
    );
    let child = fork();
    if child == 0 {
        let unshared = call(nr::UNSHARE, CLONE_NEWNS, 0, 0) == 0;
        let mut target = [0u8; 128];
        let mounted = syscall(
            nr::MOUNT,
            [
                b"none\0".as_ptr() as u64,
                path("/tmp/mntns", &mut target),
                b"tmpfs\0".as_ptr() as u64,
                0,
                0,
                0,
            ],
        ) == 0;
        let file = open("/tmp/mntns/inside", O_CREAT | O_WRONLY, 0o600);
        let wrote = file >= 0 && write(file as u64, b"x") == 1;
        exit(u64::from(!(unshared && mounted && wrote)));
    }
    let status = wait(child);
    let unseen = open("/tmp/mntns/inside", 0, 0) == -2;
    call(
        nr::UNLINKAT,
        AT_FDCWD,
        path("/tmp/mntns", &mut buffer),
        0x200,
    );
    checks.check(
        "mount namespaces",
        status == Some(0) && unseen,
        "a mount made in a child's mount namespace was seen by its parent",
    );
}

/// A time namespace: children made after `unshare(CLONE_NEWTIME)` see the
/// monotonic clock as far ahead as `/proc/self/timens_offsets` said,
/// which they can no longer change, and `setns` takes it back.
fn time_namespace(checks: &mut Checks) {
    const CLONE_NEWTIME: u64 = 0x80;
    const O_WRONLY: u64 = 1;
    const SECOND: u64 = 1_000_000_000;
    let first = open("/proc/self/ns/time", 0, 0);
    let unshared = call(nr::UNSHARE, CLONE_NEWTIME, 0, 0) == 0;
    let set_offset = |text: &[u8]| {
        let fd = open("/proc/self/timens_offsets", O_WRONLY, 0);
        let wrote = call(
            nr::WRITE,
            fd as u64,
            text.as_ptr() as u64,
            text.len() as u64,
        );
        call(nr::CLOSE, fd as u64, 0, 0);
        wrote
    };
    let before = monotonic();
    let offset = set_offset(b"1 1000 0") == 8;
    let unmoved = monotonic() - before < SECOND;
    let child = fork();
    if child == 0 {
        let ahead = monotonic().wrapping_sub(before);
        let shifted = (1000 * SECOND..1001 * SECOND).contains(&ahead);
        let fixed = set_offset(b"1 5 0") == -13;
        let back = first >= 0
            && call(nr::SETNS, first as u64, CLONE_NEWTIME, 0) == 0
            && monotonic().wrapping_sub(before) < SECOND;
        exit(u64::from(!(shifted && fixed && back)));
    }
    let status = wait(child);
    // Later children are made in the first namespace again.
    let restored = call(nr::SETNS, first as u64, CLONE_NEWTIME, 0) == 0;
    call(nr::CLOSE, first as u64, 0, 0);
    checks.check(
        "time namespaces",
        unshared && offset && unmoved && status == Some(0) && restored,
        "a time namespace's child did not see its offset, or could still change it",
    );
}

/// An IPC namespace: a child that makes one sees neither its parent's
/// System V message queue nor its POSIX one, and what it makes there is
/// not its parent's.
fn ipc_namespace(checks: &mut Checks) {
    const CLONE_NEWIPC: u64 = 0x800_0000;
    const IPC_CREAT: u64 = 0o1000;
    const IPC_RMID: u64 = 0;
    const O_RDWR: u64 = 2;
    const O_CREAT: u64 = 0o100;
    const ENOENT: i64 = -2;
    const KEY: u64 = 0x4b45_5354;
    let name = b"kestrel-ns\0";
    let queue = call(nr::MSGGET, KEY, IPC_CREAT | 0o600, 0);
    let posix = call(nr::MQ_OPEN, name.as_ptr() as u64, O_CREAT | O_RDWR, 0o600);
    let child = fork();
    if child == 0 {
        let unshared = call(nr::UNSHARE, CLONE_NEWIPC, 0, 0) == 0;
        let hidden = call(nr::MSGGET, KEY, 0, 0) == ENOENT
            && call(nr::MQ_OPEN, name.as_ptr() as u64, O_RDWR, 0) == ENOENT;
        let own = call(nr::MSGGET, KEY, IPC_CREAT | 0o600, 0);
        let made = own >= 0 && call(nr::MSGCTL, own as u64, IPC_RMID, 0) == 0;
        exit(u64::from(!(unshared && hidden && made)));
    }
    let status = wait(child);
    let kept = call(nr::MSGGET, KEY, 0, 0) == queue;
    call(nr::MSGCTL, queue as u64, IPC_RMID, 0);
    call(nr::CLOSE, posix as u64, 0, 0);
    call(nr::MQ_UNLINK, name.as_ptr() as u64, 0, 0);
    checks.check(
        "ipc namespaces",
        queue >= 0 && posix >= 0 && status == Some(0) && kept,
        "an IPC namespace showed its parent's message queues, or changed them",
    );
}

/// Asynchronous I/O: a write and a read submitted together complete, the
/// read signalling an eventfd, and the context is gone once destroyed.
fn asynchronous_io(checks: &mut Checks) {
    const PWRITE: u16 = 1;
    const PREAD: u16 = 0;
    const IOCB_FLAG_RESFD: u32 = 1;
    const O_RDWR: u64 = 2;
    const O_CREAT: u64 = 0o100;
    let fd = open("/tmp/aio", O_CREAT | O_RDWR, 0o600);
    let eventfd = call(nr::EVENTFD2, 0, 0, 0);
    let mut context = 0u64;
    let set_up = call(nr::IO_SETUP, 8, &raw mut context as u64, 0) == 0 && context != 0;
    let written = *b"asynchronous";
    let mut read = [0u8; 12];
    let iocb = |data: u64, opcode: u16, buffer: u64, flags: u32| {
        let mut iocb = [0u8; 64];
        iocb[..8].copy_from_slice(&data.to_le_bytes());
        iocb[16..18].copy_from_slice(&opcode.to_le_bytes());
        iocb[20..24].copy_from_slice(&(fd as u32).to_le_bytes());
        iocb[24..32].copy_from_slice(&buffer.to_le_bytes());
        iocb[32..40].copy_from_slice(&12u64.to_le_bytes());
        iocb[56..60].copy_from_slice(&flags.to_le_bytes());
        iocb[60..64].copy_from_slice(&(eventfd as u32).to_le_bytes());
        iocb
    };
    let write_cb = iocb(7, PWRITE, written.as_ptr() as u64, 0);
    let read_cb = iocb(8, PREAD, read.as_mut_ptr() as u64, IOCB_FLAG_RESFD);
    let list = [write_cb.as_ptr() as u64, read_cb.as_ptr() as u64];
    let submitted = call(nr::IO_SUBMIT, context, 2, list.as_ptr() as u64);
    let mut events = [0u8; 64];
    let collected = syscall(
        nr::IO_GETEVENTS,
        [context, 2, 2, events.as_mut_ptr() as u64, 0, 0],
    );
    let word = |at: usize| u64::from_le_bytes(events[at..at + 8].try_into().unwrap());
    // Data, then the result of each, in the order submitted.
    let results = (word(0), word(16), word(32), word(48)) == (7, 12, 8, 12);
    let mut count = [0u8; 8];
    let signalled = call(nr::READ, eventfd as u64, count.as_mut_ptr() as u64, 8) == 8
        && u64::from_le_bytes(count) == 1;
    let destroyed = call(nr::IO_DESTROY, context, 0, 0) == 0;
    let gone = call(nr::IO_SUBMIT, context, 2, list.as_ptr() as u64) == -22;
    call(nr::CLOSE, eventfd as u64, 0, 0);
    call(nr::CLOSE, fd as u64, 0, 0);
    let mut buffer = [0u8; 128];
    call(nr::UNLINKAT, AT_FDCWD, path("/tmp/aio", &mut buffer), 0);
    checks.check(
        "asynchronous i/o",
        set_up
            && submitted == 2
            && collected == 2
            && results
            && read == written
            && signalled
            && destroyed
            && gone,
        "submitted requests did not complete, signal their eventfd, or outlived the context",
    );
}

/// File leases: an open that conflicts with one breaks it, telling the
/// holder (`SIGIO`) and waiting until it gives way; while it is being
/// broken the holder can lower it only as far as the opener needs.
fn leases(checks: &mut Checks) {
    const F_SETLEASE: u64 = 1024;
    const F_GETLEASE: u64 = 1025;
    const F_RDLCK: u64 = 0;
    const F_WRLCK: u64 = 1;
    const F_UNLCK: u64 = 2;
    const SIGIO: u64 = 29;
    const SIG_BLOCK: u64 = 0;
    const SIG_UNBLOCK: u64 = 1;
    const O_WRONLY: u64 = 1;
    const O_CREAT: u64 = 0o100;
    const O_NONBLOCK: u64 = 0o4000;
    const NAME: &str = "/tmp/leased";
    let made = open(NAME, O_CREAT | O_WRONLY, 0o644);
    call(nr::CLOSE, made as u64, 0, 0);
    let set = 1u64 << (SIGIO - 1);
    syscall(
        nr::RT_SIGPROCMASK,
        [SIG_BLOCK, &raw const set as u64, 0, 8, 0, 0],
    );
    let fd = open(NAME, 0, 0) as u64;
    let leased = call(nr::FCNTL, fd, F_SETLEASE, F_WRLCK) == 0;
    let child = fork();
    if child == 0 {
        // A reader: refused at once without waiting, then let in once the
        // lease is a read lease. A writer: let in once it is gone.
        let refused = open(NAME, O_NONBLOCK, 0) == EAGAIN;
        let reader = open(NAME, 0, 0);
        let writer = open(NAME, O_WRONLY, 0);
        exit(u64::from(!(refused && reader >= 0 && writer >= 0)));
    }
    let timeout = [5u64, 0];
    let told = || {
        syscall(
            nr::RT_SIGTIMEDWAIT,
            [&raw const set as u64, 0, timeout.as_ptr() as u64, 8, 0, 0],
        ) == SIGIO as i64
    };
    let first = told();
    let to_read = call(nr::FCNTL, fd, F_GETLEASE, 0) == F_RDLCK as i64;
    let lowered = call(nr::FCNTL, fd, F_SETLEASE, F_RDLCK) == 0;
    let second = told();
    let to_none = call(nr::FCNTL, fd, F_GETLEASE, 0) == F_UNLCK as i64;
    let held_back = call(nr::FCNTL, fd, F_SETLEASE, F_RDLCK) == EAGAIN;
    let removed = call(nr::FCNTL, fd, F_SETLEASE, F_UNLCK) == 0;
    let status = wait(child);
    syscall(
        nr::RT_SIGPROCMASK,
        [SIG_UNBLOCK, &raw const set as u64, 0, 8, 0, 0],
    );
    call(nr::CLOSE, fd, 0, 0);
    let mut buffer = [0u8; 128];
    call(nr::UNLINKAT, AT_FDCWD, path(NAME, &mut buffer), 0);
    checks.check(
        "leases are broken",
        leased
            && first
            && to_read
            && lowered
            && second
            && to_none
            && held_back
            && removed
            && status == Some(0),
        "a conflicting open did not break the lease, wait for it, or let the holder lower it",
    );
}

/// A ping socket (`SOCK_DGRAM`, `IPPROTO_ICMP`): an echo request to
/// 127.0.0.1 comes back as a reply under the identifier the kernel chose.
fn ping_socket(checks: &mut Checks) {
    let ping = call(nr::SOCKET, AF_INET, SOCK_DGRAM, 1);
    let to = loopback(0);
    // Type 8 (echo request), code 0, checksum and identifier the kernel's.
    let request = [8u8, 0, 0, 0, 0, 0, 0, 1, b'k', b'e', b's'];
    let sent = ping >= 0
        && syscall(
            nr::SENDTO,
            [
                ping as u64,
                request.as_ptr() as u64,
                request.len() as u64,
                0,
                to.as_ptr() as u64,
                16,
            ],
        ) == request.len() as i64;
    let mut reply = [0u8; 32];
    let got = call(
        nr::READ,
        ping as u64,
        reply.as_mut_ptr() as u64,
        reply.len() as u64,
    );
    let mut name = [0u8; 16];
    let mut name_len = 16u32;
    let named = call(
        nr::GETSOCKNAME,
        ping as u64,
        name.as_mut_ptr() as u64,
        &raw mut name_len as u64,
    ) == 0;
    call(nr::CLOSE, ping as u64, 0, 0);
    checks.check(
        "a ping socket",
        sent && got == 11
            && reply[0] == 0
            && named
            && reply[4..6] == name[2..4]
            && &reply[8..11] == b"kes",
        "an echo request on a ping socket got no reply with its identifier",
    );
}

/// `setitimer` and `alarm`: `SIGALRM` comes, after the time asked.
fn timers(checks: &mut Checks) {
    const SIGALRM: u64 = 14;
    // SAFETY: as in `handler`.
    unsafe { (&raw mut CAUGHT).write_volatile(0) };
    let handled = catch(SIGALRM, true);
    // No interval; 50 ms from now.
    let value = [0u64, 0, 0, 50_000];
    let before = monotonic();
    let set = syscall(nr::SETITIMER, [0, value.as_ptr() as u64, 0, 0, 0, 0]) == 0;
    let mut now = [0u64; 4];
    let running =
        call(nr::GETITIMER, 0, now.as_mut_ptr() as u64, 0) == 0 && now[3] > 0 && now[3] <= 50_000;
    let none = 0u64;
    while caught() == 0 && monotonic() < before + 2_000_000_000 {
        call(nr::RT_SIGSUSPEND, &raw const none as u64, 8, 0);
    }
    let waited = monotonic() - before;
    checks.check(
        "setitimer",
        handled && set && running && caught() == SIGALRM && waited >= 50_000_000,
        "SIGALRM did not come 50 ms after setitimer",
    );
    if nr::ALARM != u64::MAX {
        let first = call(nr::ALARM, 30, 0, 0);
        let left = call(nr::ALARM, 0, 0, 0);
        checks.check(
            "alarm",
            first == 0 && left == 30,
            "alarm did not report and cancel the one before",
        );
    }
}

const FUTEX_WAIT: u64 = 0;
const FUTEX_WAKE: u64 = 1;
const THREADS: usize = 4;
const ROUNDS: u64 = 100_000;

static COUNTER: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
static WORD: core::sync::atomic::AtomicU32 = core::sync::atomic::AtomicU32::new(0);
static TIDS: [core::sync::atomic::AtomicU32; THREADS + 1] =
    [const { core::sync::atomic::AtomicU32::new(0) }; THREADS + 1];
static OWN_TID: [core::sync::atomic::AtomicU64; THREADS + 1] =
    [const { core::sync::atomic::AtomicU64::new(0) }; THREADS + 1];
static mut STACKS: [[u64; 4096]; THREADS + 1] = [[0; 4096]; THREADS + 1];

fn futex(
    word: &core::sync::atomic::AtomicU32,
    operation: u64,
    value: u32,
    timeout: *const u64,
) -> i64 {
    syscall(
        nr::FUTEX,
        [
            word.as_ptr() as u64,
            operation,
            u64::from(value),
            timeout as u64,
            0,
            0,
        ],
    )
}

/// Each thread adds to the counter, and says who it is.
extern "C" fn counting(index: u64) -> i32 {
    for _ in 0..ROUNDS {
        COUNTER.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
    }
    OWN_TID[index as usize].store(
        call(nr::GETTID, 0, 0, 0) as u64,
        core::sync::atomic::Ordering::Relaxed,
    );
    0
}

/// Sleeps on WORD until it is not 0.
extern "C" fn sleeping(_: u64) -> i32 {
    use core::sync::atomic::Ordering;
    while WORD.load(Ordering::Acquire) == 0 {
        futex(&WORD, FUTEX_WAIT, 0, core::ptr::null());
    }
    0
}

/// Start `run(index)` as a thread of this process, as `pthread_create`
/// does; its identifier goes to `TIDS[index]` and is cleared, with a
/// futex wake, when it ends.
fn spawn(run: extern "C" fn(u64) -> i32, index: usize) -> i64 {
    const FLAGS: u64 = 0x100 | 0x200 | 0x400 | 0x800 | 0x1_0000 | 0x4_0000 | 0x10_0000 | 0x20_0000;
    // SAFETY: each stack is used by one thread at a time; the top two
    // words hand the function and its argument to `thread_clone`.
    unsafe {
        let stack = &raw mut STACKS[index] as *mut u64;
        let top = stack.add(4096);
        top.sub(1).write(index as u64);
        top.sub(2).write(run as usize as u64);
        let tid = TIDS[index].as_ptr() as u64;
        thread_clone(FLAGS, top.sub(2) as u64, tid, tid, 0)
    }
}

/// What a child that shares the memory (`CLONE_VM`) writes.
static VM_WORD: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

extern "C" fn write_shared(value: u64) -> i32 {
    VM_WORD.store(value, core::sync::atomic::Ordering::Release);
    0
}

/// `CLONE_VM` without `CLONE_THREAD` (`vfork`, `posix_spawn`): a new
/// process in the very memory of its parent, which sees what it wrote.
fn shared_memory_process(checks: &mut Checks) {
    const CLONE_VM: u64 = 0x100;
    const CLONE_VFORK: u64 = 0x4000;
    const SIGCHLD: u64 = 17;
    // SAFETY: the last stack is free once the threads test has joined its
    // sleeper; the top two words hand the function and its argument to
    // `thread_clone`.
    let child = unsafe {
        let stack = &raw mut STACKS[THREADS] as *mut u64;
        let top = stack.add(4096);
        top.sub(1).write(0x5eed);
        top.sub(2).write(write_shared as *const () as usize as u64);
        thread_clone(CLONE_VM | CLONE_VFORK | SIGCHLD, top.sub(2) as u64, 0, 0, 0)
    };
    let status = if child > 0 { wait(child) } else { None };
    checks.check(
        "clone_vm shares memory",
        status == Some(0) && VM_WORD.load(core::sync::atomic::Ordering::Acquire) == 0x5eed,
        "a CLONE_VM child's write did not reach its parent",
    );
}

/// Wait for thread `index` to end, as `pthread_join` does.
fn join(index: usize) {
    use core::sync::atomic::Ordering;
    loop {
        let tid = TIDS[index].load(Ordering::Acquire);
        if tid == 0 {
            return;
        }
        futex(&TIDS[index], FUTEX_WAIT, tid, core::ptr::null());
    }
}

/// Threads: shared memory, their own identifiers, `futex` waits and wakes,
/// and joining on the identifier word the kernel clears.
fn threads(checks: &mut Checks) {
    use core::sync::atomic::Ordering;
    let me = call(nr::GETPID, 0, 0, 0);
    let main_tid = call(nr::GETTID, 0, 0, 0);
    let mut started = true;
    for index in 0..THREADS {
        started &= spawn(counting, index) > 0;
    }
    for index in 0..THREADS {
        join(index);
    }
    let distinct = (0..THREADS).all(|index| {
        let tid = OWN_TID[index].load(Ordering::Relaxed);
        tid != 0
            && tid != main_tid as u64
            && (0..index).all(|other| OWN_TID[other].load(Ordering::Relaxed) != tid)
    });
    checks.check(
        "threads share memory",
        started
            && COUNTER.load(Ordering::Relaxed) == THREADS as u64 * ROUNDS
            && distinct
            && me == main_tid,
        "four threads did not each add to one counter under their own identifiers",
    );
    // A stale value and a timeout.
    let timeout = [0u64, 10_000_000];
    let stale = futex(&WORD, FUTEX_WAIT, 7, core::ptr::null()) == -11;
    let timed = futex(&WORD, FUTEX_WAIT, 0, timeout.as_ptr()) == -110;
    // A sleeper woken.
    let spawned = spawn(sleeping, THREADS) > 0;
    let pause = [0u64, 20_000_000];
    call(nr::NANOSLEEP, pause.as_ptr() as u64, 0, 0);
    WORD.store(1, Ordering::Release);
    futex(&WORD, FUTEX_WAKE, 1, core::ptr::null());
    join(THREADS);
    checks.check(
        "futex",
        stale && timed && spawned && call(nr::GETPID, 0, 0, 0) == me,
        "futex did not refuse a stale value, time out, or wake a sleeper",
    );
}

// `thread_clone(flags, stack, parent_tid, child_tid, tls)`: `clone` for a
// thread. The child finds its function and argument on its new stack,
// calls the function and exits the thread with what it returned.
#[cfg(target_arch = "x86_64")]
global_asm!(
    ".globl thread_clone",
    "thread_clone:",
    "mov r10, rcx",
    "mov eax, 56",
    "syscall",
    "test rax, rax",
    "jnz 2f",
    "pop rax",
    "pop rdi",
    "call rax",
    "mov edi, eax",
    "mov eax, 60",
    "syscall",
    "ud2",
    "2:",
    "ret",
);

#[cfg(target_arch = "aarch64")]
global_asm!(
    ".globl thread_clone",
    "thread_clone:",
    "mov x5, x3",
    "mov x3, x4",
    "mov x4, x5",
    "mov x8, #220",
    "svc #0",
    "cbnz x0, 2f",
    "ldp x9, x0, [sp], #16",
    "blr x9",
    "mov x8, #93",
    "svc #0",
    "brk #0",
    "2:",
    "ret",
);

/// Read a whole small file; how many bytes.
fn slurp(name: &str, into: &mut [u8]) -> usize {
    let fd = open(name, 0, 0);
    if fd < 0 {
        return 0;
    }
    let len = read_to_end(fd as u64, into.len(), into);
    call(nr::CLOSE, fd as u64, 0, 0);
    len
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// `/proc`, `/dev` and `/sys`, where Linux has them. Skipped without
/// `/proc/self` (not every Linux machine mounts it).
fn system_files(checks: &mut Checks) {
    let mut buffer = [0; 128];
    let mut link = [0u8; 32];
    let len = syscall(
        nr::READLINKAT,
        [
            AT_FDCWD,
            path("/proc/self", &mut buffer),
            link.as_mut_ptr() as u64,
            32,
            0,
            0,
        ],
    );
    if len <= 0 {
        return;
    }
    let mut digits = [0u8; 20];
    let mut pid = call(nr::GETPID, 0, 0, 0) as u64;
    let mut at = digits.len();
    loop {
        at -= 1;
        digits[at] = b'0' + (pid % 10) as u8;
        pid /= 10;
        if pid == 0 {
            break;
        }
    }
    let own = &link[..len as usize] == &digits[at..];
    let mut text = [0u8; 2048];
    let cmdline = slurp("/proc/self/cmdline", &mut text);
    let arguments = text[..cmdline].starts_with(b"linux\0hello\0world\0");
    let mounts = slurp("/proc/mounts", &mut text);
    let mounted = contains(&text[..mounts], b" /proc proc ") && contains(&text[..mounts], b" / ");
    let status = slurp("/proc/self/status", &mut text);
    let described =
        contains(&text[..status], b"Name:\tlinux") && contains(&text[..status], b"Threads:\t1");
    let out_len = syscall(
        nr::READLINKAT,
        [
            AT_FDCWD,
            path("/proc/self/fd/0", &mut buffer),
            link.as_mut_ptr() as u64,
            32,
            0,
            0,
        ],
    );
    let fd_link = out_len > 0;
    checks.check(
        "/proc",
        own && arguments && mounted && described && fd_link,
        "/proc/self, cmdline, mounts, status or fd/ is wrong",
    );
    let mut random = [0u8; 16];
    let urandom = slurp("/dev/urandom", &mut random) == 16 && random != [0; 16];
    let full = open("/dev/full", 1, 0);
    let refused = full >= 0 && write(full as u64, b"x") == -28;
    call(nr::CLOSE, full as u64, 0, 0);
    let online = slurp("/sys/devices/system/cpu/online", &mut text);
    checks.check(
        "/dev and /sys",
        urandom && refused && online >= 2 && text[0] == b'0',
        "/dev/urandom, /dev/full or /sys/devices/system/cpu/online is wrong",
    );
}

fn read_u64(fd: u64) -> i64 {
    let mut value = [0u8; 8];
    match call(nr::READ, fd, value.as_mut_ptr() as u64, 8) {
        8 => u64::from_le_bytes(value) as i64,
        error => error,
    }
}

fn write_u64(fd: u64, value: u64) -> i64 {
    write(fd, &value.to_le_bytes())
}

/// `epoll_wait` with no signal mask: how many events, and the first's
/// events and data.
fn epoll_wait(set: u64, timeout_ms: i64) -> (i64, u32, u64) {
    let mut events = [0u8; 64];
    let count = syscall(
        nr::EPOLL_PWAIT,
        [set, events.as_mut_ptr() as u64, 4, timeout_ms as u64, 0, 8],
    );
    let data_at = nr::EPOLL_EVENT - 8;
    (
        count,
        u32::from_le_bytes(events[..4].try_into().unwrap()),
        u64::from_le_bytes(events[data_at..data_at + 8].try_into().unwrap()),
    )
}

fn epoll_add(set: u64, fd: u64, events: u32, data: u64) -> bool {
    let mut event = [0u8; 16];
    event[..4].copy_from_slice(&events.to_le_bytes());
    let data_at = nr::EPOLL_EVENT - 8;
    event[data_at..data_at + 8].copy_from_slice(&data.to_le_bytes());
    syscall(nr::EPOLL_CTL, [set, 1, fd, event.as_ptr() as u64, 0, 0]) == 0
}

/// `eventfd`, `timerfd`, `epoll`.
fn event_files(checks: &mut Checks) {
    const NONBLOCK: u64 = 0o4000;
    let counter = call(nr::EVENTFD2, 3, NONBLOCK, 0) as u64;
    let counted = read_u64(counter) == 3
        && read_u64(counter) == EAGAIN
        && write_u64(counter, 5) == 8
        && read_u64(counter) == 5;
    let semaphore = call(nr::EVENTFD2, 2, NONBLOCK | 1, 0) as u64;
    let rationed =
        read_u64(semaphore) == 1 && read_u64(semaphore) == 1 && read_u64(semaphore) == EAGAIN;
    checks.check(
        "eventfd",
        counted && rationed,
        "an eventfd did not count, or a semaphore did not ration",
    );

    // First after 30 ms, then every 10 ms.
    let timer = call(nr::TIMERFD_CREATE, 1, 0, 0) as u64;
    let setting = [0u64, 10_000_000, 0, 30_000_000];
    let before = monotonic();
    let armed = syscall(
        nr::TIMERFD_SETTIME,
        [timer, 0, setting.as_ptr() as u64, 0, 0, 0],
    ) == 0;
    let first = read_u64(timer);
    let waited = monotonic() - before;
    let pause = [0u64, 45_000_000];
    call(nr::NANOSLEEP, pause.as_ptr() as u64, 0, 0);
    let later = read_u64(timer);
    let mut now = [0u64; 4];
    let reported =
        call(nr::TIMERFD_GETTIME, timer, now.as_mut_ptr() as u64, 0) == 0 && now[1] == 10_000_000;
    checks.check(
        "timerfd",
        armed && first >= 1 && waited >= 30_000_000 && later >= 3 && reported,
        "a timerfd did not wait for its first expiry and count the ones after",
    );

    let set = call(nr::EPOLL_CREATE1, 0, 0, 0) as u64;
    let mut ends = [0i32; 2];
    call(nr::PIPE2, ends.as_mut_ptr() as u64, 0, 0);
    let added = epoll_add(set, ends[0] as u64, 1, 7);
    let quiet = epoll_wait(set, 0).0 == 0;
    write(ends[1] as u64, b"!");
    let (count, events, data) = epoll_wait(set, 1000);
    let seen = count == 1 && events & 1 != 0 && data == 7;
    // A timer wakes a wait by itself.
    let mut byte = [0u8; 1];
    call(nr::READ, ends[0] as u64, byte.as_mut_ptr() as u64, 1);
    let alarm = call(nr::TIMERFD_CREATE, 1, 0, 0) as u64;
    let soon = [0u64, 0, 0, 20_000_000];
    syscall(
        nr::TIMERFD_SETTIME,
        [alarm, 0, soon.as_ptr() as u64, 0, 0, 0],
    );
    let timed = epoll_add(set, alarm, 1, 9);
    let start = monotonic();
    let (count, _, data) = epoll_wait(set, 2000);
    let woke = timed && count == 1 && data == 9 && monotonic() - start < 1_000_000_000;
    for fd in [
        counter,
        semaphore,
        timer,
        set,
        alarm,
        ends[0] as u64,
        ends[1] as u64,
    ] {
        call(nr::CLOSE, fd, 0, 0);
    }
    checks.check(
        "epoll",
        added && quiet && seen && woke,
        "epoll did not report a readable pipe, or a timer did not wake it",
    );
}

/// A `struct sockaddr_un` for `name`; its length.
fn unix_address(name: &[u8], out: &mut [u8; 110]) -> u64 {
    out.fill(0);
    out[..2].copy_from_slice(&1u16.to_le_bytes());
    out[2..2 + name.len()].copy_from_slice(name);
    (2 + name.len() + usize::from(name.first() != Some(&0))) as u64
}

/// Unix domain stream sockets: a pair, a path, an abstract name.
fn unix_sockets(checks: &mut Checks) {
    const AF_UNIX: u64 = 1;
    let mut pair = [0i32; 2];
    let paired = syscall(
        nr::SOCKETPAIR,
        [AF_UNIX, SOCK_STREAM, 0, pair.as_mut_ptr() as u64, 0, 0],
    ) == 0;
    let (a, b) = (pair[0] as u64, pair[1] as u64);
    let mut got = [0u8; 8];
    let there = write(a, b"ping") == 4
        && call(nr::READ, b, got.as_mut_ptr() as u64, 8) == 4
        && &got[..4] == b"ping";
    let back = write(b, b"pong") == 4
        && call(nr::READ, a, got.as_mut_ptr() as u64, 8) == 4
        && &got[..4] == b"pong";
    call(nr::CLOSE, a, 0, 0);
    let ended = call(nr::READ, b, got.as_mut_ptr() as u64, 8) == 0;
    // MSG_NOSIGNAL: a closed peer is EPIPE, without SIGPIPE.
    let broken = syscall(nr::SENDTO, [b, b"x".as_ptr() as u64, 1, 0x4000, 0, 0]) == -32;
    call(nr::CLOSE, b, 0, 0);
    checks.check(
        "socketpair",
        paired && there && back && ended && broken,
        "a Unix socket pair did not carry data both ways and end",
    );

    let mut address = [0u8; 110];
    let len = unix_address(b"/tmp/linux-test.sock", &mut address);
    let server = call(nr::SOCKET, AF_UNIX, SOCK_STREAM, 0) as u64;
    let listening = call(nr::BIND, server, address.as_ptr() as u64, len) == 0
        && call(nr::LISTEN, server, 4, 0) == 0;
    let mut status = [0u8; 160];
    let node = stat("/tmp/linux-test.sock", &mut status) == 0
        && u32::from_le_bytes(
            status[nr::MODE_OFFSET..nr::MODE_OFFSET + 4]
                .try_into()
                .unwrap(),
        ) & 0o170000
            == 0o140000;
    let child = fork();
    if child == 0 {
        let client = call(nr::SOCKET, AF_UNIX, SOCK_STREAM, 0) as u64;
        let ok = call(nr::CONNECT, client, address.as_ptr() as u64, len) == 0
            && write(client, b"over a path") == 11;
        exit(if ok { 0 } else { 1 });
    }
    let accepted = call(nr::ACCEPT4, server, 0, 0);
    let mut message = [0u8; 16];
    let read = if accepted >= 0 {
        read_to_end(accepted as u64, 11, &mut message)
    } else {
        0
    };
    call(nr::CLOSE, accepted as u64, 0, 0);
    call(nr::CLOSE, server, 0, 0);
    let mut buffer = [0; 128];
    call(
        nr::UNLINKAT,
        AT_FDCWD,
        path("/tmp/linux-test.sock", &mut buffer),
        0,
    );
    checks.check(
        "unix sockets on a path",
        listening
            && node
            && read == 11
            && &message[..11] == b"over a path"
            && wait(child) == Some(0),
        "a child did not connect to a Unix socket on a path and be heard",
    );

    let len = unix_address(b"\0linux-test", &mut address);
    let server = call(nr::SOCKET, AF_UNIX, SOCK_STREAM, 0) as u64;
    let bound = call(nr::BIND, server, address.as_ptr() as u64, len) == 0
        && call(nr::LISTEN, server, 4, 0) == 0;
    let client = call(nr::SOCKET, AF_UNIX, SOCK_STREAM, 0) as u64;
    let connected = call(nr::CONNECT, client, address.as_ptr() as u64, len) == 0;
    let accepted = call(nr::ACCEPT4, server, 0, 0);
    let taken = call(nr::SOCKET, AF_UNIX, SOCK_STREAM, 0) as u64;
    let refused = call(nr::BIND, taken, address.as_ptr() as u64, len) == -98;
    for fd in [server, client, accepted as u64, taken] {
        call(nr::CLOSE, fd, 0, 0);
    }
    checks.check(
        "unix sockets on an abstract name",
        bound && connected && accepted >= 0 && refused,
        "an abstract Unix socket name did not connect, or was taken twice",
    );

    // Datagrams and sequenced packets keep their boundaries: a short read
    // takes one message and drops the rest of it.
    const SOCK_DGRAM: u64 = 2;
    const SOCK_SEQPACKET: u64 = 5;
    let mut kept = true;
    for kind in [SOCK_DGRAM, SOCK_SEQPACKET] {
        let paired = syscall(
            nr::SOCKETPAIR,
            [AF_UNIX, kind, 0, pair.as_mut_ptr() as u64, 0, 0],
        ) == 0;
        let (a, b) = (pair[0] as u64, pair[1] as u64);
        let sent = write(a, b"one") == 3 && write(a, b"three!") == 6;
        let first = call(nr::READ, b, got.as_mut_ptr() as u64, 2) == 2 && &got[..2] == b"on";
        let second = call(nr::READ, b, got.as_mut_ptr() as u64, 8) == 6 && &got[..6] == b"three!";
        call(nr::CLOSE, a, 0, 0);
        call(nr::CLOSE, b, 0, 0);
        kept &= paired && sent && first && second;
    }

    // A datagram to a name, from a socket with a name and from one
    // without: the receiver learns who sent each.
    let len = unix_address(b"\0linux-test-dgram", &mut address);
    let receiver = call(nr::SOCKET, AF_UNIX, SOCK_DGRAM, 0) as u64;
    let bound = call(nr::BIND, receiver, address.as_ptr() as u64, len) == 0;
    let mut sender_address = [0u8; 110];
    let sender_len = unix_address(b"\0linux-test-sender", &mut sender_address);
    let named = call(nr::SOCKET, AF_UNIX, SOCK_DGRAM, 0) as u64;
    let anonymous = call(nr::SOCKET, AF_UNIX, SOCK_DGRAM, 0) as u64;
    let named_bound = call(nr::BIND, named, sender_address.as_ptr() as u64, sender_len) == 0;
    let to = |fd: u64, data: &[u8]| {
        syscall(
            nr::SENDTO,
            [
                fd,
                data.as_ptr() as u64,
                data.len() as u64,
                0,
                address.as_ptr() as u64,
                len,
            ],
        ) == data.len() as i64
    };
    let sent = to(named, b"named") && to(anonymous, b"anon");
    let mut from = [0u8; 110];
    let mut from_len = 110u32;
    let mut receive = |from: &mut [u8; 110], from_len: &mut u32| {
        *from_len = 110;
        syscall(
            nr::RECVFROM,
            [
                receiver,
                got.as_mut_ptr() as u64,
                8,
                0,
                from.as_mut_ptr() as u64,
                from_len as *mut u32 as u64,
            ],
        )
    };
    let from_named = receive(&mut from, &mut from_len) == 5
        && from_len as u64 == sender_len
        && from[..sender_len as usize] == sender_address[..sender_len as usize];
    let from_anonymous = receive(&mut from, &mut from_len) == 4 && from_len == 2;
    // Nothing is bound there any more once the receiver is closed.
    call(nr::CLOSE, receiver, 0, 0);
    let refused = syscall(
        nr::SENDTO,
        [
            named,
            b"x".as_ptr() as u64,
            1,
            0,
            address.as_ptr() as u64,
            len,
        ],
    ) == -111;
    call(nr::CLOSE, named, 0, 0);
    call(nr::CLOSE, anonymous, 0, 0);
    checks.check(
        "unix datagrams",
        kept && bound && named_bound && sent && from_named && from_anonymous && refused,
        "Unix datagrams or packets lost their boundaries, their sender, or reached a closed socket",
    );
}

/// `rt_sigreturn` restores what the signal frame says when the handler
/// returns, changes the handler made included (C libraries change the
/// mask and the registers there to cancel threads).
fn signal_return(checks: &mut Checks) {
    const SA_SIGINFO: u64 = 4;
    let child = fork();
    if child == 0 {
        let action = [
            mask_changer as *const () as u64,
            SA_SIGINFO | SA_RESTORER,
            restorer as *const () as u64,
            0,
        ];
        let set = syscall(
            nr::RT_SIGACTION,
            [SIGUSR1, action.as_ptr() as u64, 0, 8, 0, 0],
        ) == 0;
        call(nr::KILL, call(nr::GETPID, 0, 0, 0) as u64, SIGUSR1, 0);
        let mut mask = 0u64;
        syscall(nr::RT_SIGPROCMASK, [0, 0, &raw mut mask as u64, 8, 0, 0]);
        exit(if set && mask & 1 << (SIGUSR2 - 1) != 0 {
            0
        } else {
            1
        });
    }
    checks.check(
        "signal return restores the frame",
        wait(child) == Some(0),
        "a handler's change to the mask in its frame was lost on return",
    );
}

/// `SCM_RIGHTS`: a pipe's read end passed over a Unix socket pair is the
/// same pipe at the other end, after the sender closed its own; without
/// room for it the receiver gets `MSG_CTRUNC` and no descriptor.
fn passing_files(checks: &mut Checks) {
    const AF_UNIX: u64 = 1;
    const MSG_CTRUNC: u32 = 8;
    let mut kept = true;
    for kind in [SOCK_STREAM, 2] {
        let mut pair = [0i32; 2];
        let mut pipe = [0i32; 2];
        let made = syscall(
            nr::SOCKETPAIR,
            [AF_UNIX, kind, 0, pair.as_mut_ptr() as u64, 0, 0],
        ) == 0
            && syscall(nr::PIPE2, [pipe.as_mut_ptr() as u64, 0, 0, 0, 0, 0]) == 0;
        // One control message: length, SOL_SOCKET, SCM_RIGHTS, the fd.
        let mut control = [0u8; 24];
        control[..8].copy_from_slice(&20u64.to_le_bytes());
        control[8..12].copy_from_slice(&1u32.to_le_bytes());
        control[12..16].copy_from_slice(&1u32.to_le_bytes());
        control[16..20].copy_from_slice(&pipe[0].to_le_bytes());
        let byte = *b"x";
        let iov = [byte.as_ptr() as u64, 1];
        // struct msghdr: name, namelen, iov, iovlen, control, controllen,
        // flags.
        let mut header = [0u64; 7];
        header[2] = iov.as_ptr() as u64;
        header[3] = 1;
        header[4] = control.as_ptr() as u64;
        header[5] = 20;
        let sent = syscall(
            nr::SENDMSG,
            [pair[0] as u64, header.as_ptr() as u64, 0, 0, 0, 0],
        ) == 1;
        call(nr::CLOSE, pipe[0] as u64, 0, 0);
        let mut got = [0u8; 4];
        let mut room = [0u8; 32];
        let in_iov = [got.as_mut_ptr() as u64, 4];
        let mut received = [0u64; 7];
        received[2] = in_iov.as_ptr() as u64;
        received[3] = 1;
        received[4] = room.as_mut_ptr() as u64;
        received[5] = 32;
        let read = syscall(
            nr::RECVMSG,
            [pair[1] as u64, received.as_mut_ptr() as u64, 0, 0, 0, 0],
        ) == 1;
        let fd = i32::from_le_bytes(room[16..20].try_into().unwrap());
        let shaped = received[5] == 20 && room[8] == 1 && room[12] == 1 && fd >= 0;
        let through = write(pipe[1] as u64, b"q") == 1
            && call(nr::READ, fd as u64, got.as_mut_ptr() as u64, 4) == 1
            && got[0] == b'q';
        // A descriptor that is not open is refused.
        control[16..20].copy_from_slice(&999i32.to_le_bytes());
        let resent = syscall(
            nr::SENDMSG,
            [pair[0] as u64, header.as_ptr() as u64, 0, 0, 0, 0],
        ) == -9;
        // Again, with no room for the descriptor.
        let mut control = [0u8; 24];
        control[..8].copy_from_slice(&20u64.to_le_bytes());
        control[8..12].copy_from_slice(&1u32.to_le_bytes());
        control[12..16].copy_from_slice(&1u32.to_le_bytes());
        control[16..20].copy_from_slice(&fd.to_le_bytes());
        header[4] = control.as_ptr() as u64;
        let again = syscall(
            nr::SENDMSG,
            [pair[0] as u64, header.as_ptr() as u64, 0, 0, 0, 0],
        ) == 1;
        received[5] = 8;
        let cut = syscall(
            nr::RECVMSG,
            [pair[1] as u64, received.as_mut_ptr() as u64, 0, 0, 0, 0],
        ) == 1
            && received[5] == 0
            && (received[6] as u32) & MSG_CTRUNC != 0;
        for fd in [pair[0], pair[1], pipe[1], fd] {
            call(nr::CLOSE, fd as u64, 0, 0);
        }
        kept &= made && sent && read && shaped && through && resent && again && cut;
    }
    checks.check(
        "passing files over unix sockets",
        kept,
        "SCM_RIGHTS did not pass a working descriptor, or did not report a cut",
    );
}

/// A loop device: a free one from `/dev/loop-control`, bound to a file,
/// reads that file and is as big as it.
fn loop_devices(checks: &mut Checks) {
    const LOOP_SET_FD: u64 = 0x4C00;
    const LOOP_CLR_FD: u64 = 0x4C01;
    const LOOP_CTL_GET_FREE: u64 = 0x4C82;
    const BLKGETSIZE64: u64 = 0x8008_1272;
    let file = open("/tmp/linux-test-loop", 0o102, 0o644);
    let mut data = [0u8; 4096];
    data[..5].copy_from_slice(b"loop!");
    let filled = file >= 0 && write(file as u64, &data) == 4096;
    let control = open("/dev/loop-control", 2, 0);
    let index = if control >= 0 {
        call(nr::IOCTL, control as u64, LOOP_CTL_GET_FREE, 0)
    } else {
        -1
    };
    let mut name = *b"/dev/loop0\0\0";
    if (0..10).contains(&index) {
        name[9] = b'0' + index as u8;
    }
    let device = open(core::str::from_utf8(&name[..10]).unwrap(), 2, 0);
    let bound = device >= 0 && call(nr::IOCTL, device as u64, LOOP_SET_FD, file as u64) == 0;
    let mut size = 0u64;
    let sized =
        call(nr::IOCTL, device as u64, BLKGETSIZE64, &raw mut size as u64) == 0 && size == 4096;
    let mut got = [0u8; 8];
    let read =
        call(nr::READ, device as u64, got.as_mut_ptr() as u64, 8) == 8 && &got[..5] == b"loop!";
    let busy = call(nr::IOCTL, device as u64, LOOP_SET_FD, file as u64) == -16;
    let cleared = call(nr::IOCTL, device as u64, LOOP_CLR_FD, 0) == 0;
    for fd in [file, control, device] {
        call(nr::CLOSE, fd as u64, 0, 0);
    }
    checks.check(
        "loop devices",
        filled && (0..10).contains(&index) && bound && sized && read && busy && cleared,
        "a loop device did not read the file it was bound to",
    );
}

/// Loop device partitions: with `LO_FLAGS_PARTSCAN` the MBR's partitions
/// become `/dev/loopNpM`, reading their part of the file; `BLKRRPART`
/// reads the table again; unbinding takes them away.
fn loop_partitions(checks: &mut Checks) {
    const LOOP_SET_FD: u64 = 0x4C00;
    const LOOP_CLR_FD: u64 = 0x4C01;
    const LOOP_SET_STATUS64: u64 = 0x4C04;
    const LOOP_CTL_GET_FREE: u64 = 0x4C82;
    const BLKRRPART: u64 = 0x125F;
    const LO_FLAGS_PARTSCAN: u32 = 8;
    let entry = |number: usize, start: u32, count: u32, image: &mut [u8]| {
        let at = 446 + 16 * (number - 1);
        image[at + 4] = 0x83;
        image[at + 8..at + 12].copy_from_slice(&start.to_le_bytes());
        image[at + 12..at + 16].copy_from_slice(&count.to_le_bytes());
    };
    let mut image = [0u8; 32 * 1024];
    entry(1, 8, 16, &mut image);
    image[510..512].copy_from_slice(&[0x55, 0xAA]);
    image[4096..4101].copy_from_slice(b"part1");
    let file = open("/tmp/linux-test-parts", 0o102, 0o644);
    let filled = file >= 0 && write(file as u64, &image) == image.len() as i64;
    let control = open("/dev/loop-control", 2, 0);
    let index = call(nr::IOCTL, control as u64, LOOP_CTL_GET_FREE, 0);
    if !(0..10).contains(&index) {
        checks.check("loop partitions", false, "no free loop device");
        return;
    }
    let digit = b'0' + index as u8;
    let name = |suffix: &[u8]| {
        let mut path = [0u8; 32];
        path[..9].copy_from_slice(b"/dev/loop");
        path[9] = digit;
        path[10..10 + suffix.len()].copy_from_slice(suffix);
        path
    };
    let device_path = name(b"");
    let device = open(core::str::from_utf8(&device_path[..10]).unwrap(), 2, 0);
    let bound = device >= 0 && call(nr::IOCTL, device as u64, LOOP_SET_FD, file as u64) == 0;
    let mut info = [0u8; 232];
    info[52..56].copy_from_slice(&LO_FLAGS_PARTSCAN.to_le_bytes());
    let scanned = call(
        nr::IOCTL,
        device as u64,
        LOOP_SET_STATUS64,
        info.as_ptr() as u64,
    ) == 0;
    let first = name(b"p1");
    let partition = open(core::str::from_utf8(&first[..12]).unwrap(), 0, 0);
    let mut got = [0u8; 5];
    let read = partition >= 0
        && call(nr::READ, partition as u64, got.as_mut_ptr() as u64, 5) == 5
        && &got == b"part1";
    call(nr::CLOSE, partition as u64, 0, 0);
    let mut sys = *b"/sys/block/loopX/loopXp1/start";
    sys[15] = digit;
    sys[21] = digit;
    let mut start = [0u8; 8];
    let placed =
        slurp(core::str::from_utf8(&sys).unwrap(), &mut start) == 2 && &start[..2] == b"8\n";
    // A second partition, then the table read again.
    entry(2, 40, 8, &mut image);
    let rewritten = syscall(
        nr::PWRITE64,
        [
            file as u64,
            image[446..462 + 16].as_ptr() as u64,
            32,
            446,
            0,
            0,
        ],
    ) == 32;
    let rescanned = call(nr::IOCTL, device as u64, BLKRRPART, 0) == 0;
    let second = name(b"p2");
    let both = open(core::str::from_utf8(&second[..12]).unwrap(), 0, 0);
    let added = both >= 0;
    call(nr::CLOSE, both as u64, 0, 0);
    let cleared = call(nr::IOCTL, device as u64, LOOP_CLR_FD, 0) == 0;
    let gone = open(core::str::from_utf8(&first[..12]).unwrap(), 0, 0) == -2;
    for fd in [file, control, device] {
        call(nr::CLOSE, fd as u64, 0, 0);
    }
    let mut buffer = [0u8; 128];
    call(
        nr::UNLINKAT,
        AT_FDCWD,
        path("/tmp/linux-test-parts", &mut buffer),
        0,
    );
    checks.check(
        "loop partitions",
        filled
            && bound
            && scanned
            && read
            && placed
            && rewritten
            && rescanned
            && added
            && cleared
            && gone,
        "a loop device's partitions were not found, read, rescanned or taken away",
    );
}

/// A pidfd: readable once its process has ended, and `waitid` with
/// `P_PIDFD` collects that process.
fn pidfds(checks: &mut Checks) {
    const P_PIDFD: u64 = 3;
    const WEXITED: u64 = 4;
    let mut pipe = [0i32; 2];
    let piped = syscall(nr::PIPE2, [pipe.as_mut_ptr() as u64, 0, 0, 0, 0, 0]) == 0;
    let child = fork();
    if child == 0 {
        // Ends once the parent says so.
        let mut byte = [0u8; 1];
        call(nr::READ, pipe[0] as u64, byte.as_mut_ptr() as u64, 1);
        exit(5);
    }
    let pidfd = syscall(nr::PIDFD_OPEN, [child as u64, 0, 0, 0, 0, 0]);
    let mut entry = [0u8; 8];
    entry[..4].copy_from_slice(&(pidfd as i32).to_le_bytes());
    entry[4..6].copy_from_slice(&1u16.to_le_bytes());
    // Not yet: the child waits.
    let early = syscall(
        nr::PPOLL,
        [
            entry.as_mut_ptr() as u64,
            1,
            [0u64, 0].as_ptr() as u64,
            0,
            8,
            0,
        ],
    ) == 0;
    write(pipe[1] as u64, b"x");
    let ready =
        syscall(nr::PPOLL, [entry.as_mut_ptr() as u64, 1, 0, 0, 8, 0]) == 1 && entry[6] & 1 != 0;
    let mut info = [0u8; 128];
    let collected = syscall(
        nr::WAITID,
        [
            P_PIDFD,
            pidfd as u64,
            info.as_mut_ptr() as u64,
            WEXITED,
            0,
            0,
        ],
    ) == 0
        && i32::from_le_bytes(info[16..20].try_into().unwrap()) == child as i32
        && i32::from_le_bytes(info[24..28].try_into().unwrap()) == 5;
    for fd in [pipe[0], pipe[1], pidfd as i32] {
        call(nr::CLOSE, fd as u64, 0, 0);
    }
    checks.check(
        "pidfds",
        piped && pidfd >= 0 && early && ready && collected,
        "a pidfd was not readable once its process ended, or waitid did not collect it",
    );
}

/// The mount API: a tmpfs made with `fsopen` and `fsconfig`, mounted
/// with `fsmount` and attached with `move_mount`, is a file system of its
/// own at the mount point.
fn mount_api(checks: &mut Checks) {
    const FSCONFIG_CMD_CREATE: u64 = 6;
    const MOVE_MOUNT_F_EMPTY_PATH: u64 = 4;
    const DEVICE_OFFSET: usize = 0;
    let mut buffer = [0; 128];
    call(
        nr::MKDIRAT,
        AT_FDCWD,
        path("/tmp/linux-test-mnt", &mut buffer),
        0o755,
    );
    let context = syscall(nr::FSOPEN, [b"tmpfs\0".as_ptr() as u64, 0, 0, 0, 0, 0]);
    let created = context >= 0
        && syscall(
            nr::FSCONFIG,
            [context as u64, FSCONFIG_CMD_CREATE, 0, 0, 0, 0],
        ) == 0;
    let mount = syscall(nr::FSMOUNT, [context as u64, 0, 0, 0, 0, 0]);
    let attached = mount >= 0
        && syscall(
            nr::MOVE_MOUNT,
            [
                mount as u64,
                b"\0".as_ptr() as u64,
                AT_FDCWD,
                path("/tmp/linux-test-mnt", &mut buffer),
                MOVE_MOUNT_F_EMPTY_PATH,
                0,
            ],
        ) == 0;
    let (mut below, mut above) = ([0u8; 160], [0u8; 160]);
    let device = |status: &[u8; 160]| {
        u64::from_le_bytes(status[DEVICE_OFFSET..DEVICE_OFFSET + 8].try_into().unwrap())
    };
    let other = stat("/tmp", &mut below) == 0
        && stat("/tmp/linux-test-mnt", &mut above) == 0
        && device(&below) != device(&above);
    let unmounted = call(nr::UMOUNT2, path("/tmp/linux-test-mnt", &mut buffer), 0, 0) == 0;
    for fd in [context, mount] {
        call(nr::CLOSE, fd as u64, 0, 0);
    }
    checks.check(
        "mount api",
        created && attached && other && unmounted,
        "fsopen, fsconfig, fsmount and move_mount did not mount a tmpfs",
    );
}

/// A thread that ends holding a robust futex leaves it marked: the lock
/// word gets `FUTEX_OWNER_DIED` in place of its identifier.
fn robust_futexes(checks: &mut Checks) {
    const SHARED_ANONYMOUS: u64 = 0x01 | 0x20;
    const OWNER_DIED: u32 = 0x4000_0000;
    let page = syscall(nr::MMAP, [0, 4096, 3, SHARED_ANONYMOUS, u64::MAX, 0]);
    if page <= 0 {
        checks.check("robust futexes", false, "mmap failed");
        return;
    }
    let page = page as u64;
    let lock = (page + 40) as *mut u32;
    let child = fork();
    if child == 0 {
        // The list's head (the first entry, the lock word's offset from an
        // entry, nothing pending), and one entry that leads back to it.
        let words = page as *mut u64;
        // SAFETY: the shared page is mapped readable and writable.
        unsafe {
            words.write_volatile(page + 32);
            words.add(1).write_volatile(8);
            words.add(2).write_volatile(0);
            words.add(4).write_volatile(page);
            lock.write_volatile(call(nr::GETTID, 0, 0, 0) as u32);
        }
        let set = syscall(nr::SET_ROBUST_LIST, [page, 24, 0, 0, 0, 0]) == 0;
        let refused = syscall(nr::SET_ROBUST_LIST, [page, 16, 0, 0, 0, 0]) == -22;
        let (mut head, mut len) = (0u64, 0u64);
        let got = syscall(
            nr::GET_ROBUST_LIST,
            [0, &raw mut head as u64, &raw mut len as u64, 0, 0, 0],
        ) == 0;
        exit(if set && refused && got && head == page && len == 24 {
            0
        } else {
            1
        });
    }
    let child_ok = wait(child) == Some(0);
    // SAFETY: as above.
    let left = unsafe { lock.read_volatile() };
    call(nr::MUNMAP, page, 4096, 0);
    checks.check(
        "robust futexes",
        child_ok && left == OWNER_DIED,
        "a robust futex held by a thread that ended was not marked",
    );
}

/// `sched_setaffinity` moves the caller to the CPUs it names, and a child
/// starts with them too.
fn affinity(checks: &mut Checks) {
    let cpu = || {
        let mut cpu = 0u32;
        syscall(nr::GETCPU, [&mut cpu as *mut u32 as u64, 0, 0, 0, 0, 0]);
        cpu
    };
    let mut all = 0u64;
    let got = syscall(
        nr::SCHED_GETAFFINITY,
        [0, 8, &mut all as *mut u64 as u64, 0, 0, 0],
    ) == 8;
    let count = all.count_ones();
    let mut moved = true;
    for target in 0..count.min(4) {
        let only = 1u64 << target;
        moved &= syscall(
            nr::SCHED_SETAFFINITY,
            [0, 8, &only as *const u64 as u64, 0, 0, 0],
        ) == 0
            && cpu() == target;
    }
    let last = 1u64 << (count - 1);
    let set = syscall(
        nr::SCHED_SETAFFINITY,
        [0, 8, &last as *const u64 as u64, 0, 0, 0],
    ) == 0;
    let child = fork();
    if child == 0 {
        let mut mine = 0u64;
        syscall(
            nr::SCHED_GETAFFINITY,
            [0, 8, &mut mine as *mut u64 as u64, 0, 0, 0],
        );
        exit(if mine == last && cpu() == count - 1 {
            0
        } else {
            1
        });
    }
    let inherited = wait(child) == Some(0);
    let none = 0u64;
    let refused = syscall(
        nr::SCHED_SETAFFINITY,
        [0, 8, &none as *const u64 as u64, 0, 0, 0],
    ) == -22;
    let back = syscall(
        nr::SCHED_SETAFFINITY,
        [0, 8, &all as *const u64 as u64, 0, 0, 0],
    ) == 0;
    checks.check(
        "cpu affinity",
        got && count > 0 && moved && set && inherited && refused && back,
        "sched_setaffinity did not move the caller, or a child did not inherit it",
    );
}

/// `fork` shares private pages copy-on-write: whoever writes one gets
/// it for itself, whether the program writes it, the kernel does (a
/// `read` into it), or it was read-only and made writable after the fork.
fn copy_on_write(checks: &mut Checks) {
    const PRIVATE_ANONYMOUS: u64 = 0x02 | 0x20;
    let page = syscall(nr::MMAP, [0, 3 * 4096, 3, PRIVATE_ANONYMOUS, u64::MAX, 0]);
    if page <= 0 {
        checks.check("copy-on-write fork", false, "mmap failed");
        return;
    }
    let page = page as u64;
    let word = |index: u64| (page + index * 4096) as *mut u64;
    for index in 0..3 {
        // SAFETY: the three pages were mapped readable and writable above.
        unsafe { word(index).write_volatile(index + 1) };
    }
    // The third page is read-only at the fork.
    let protected = call(nr::MPROTECT, page + 2 * 4096, 4096, 1) == 0;
    let mut pipe = [0i32; 2];
    let piped = syscall(nr::PIPE2, [pipe.as_mut_ptr() as u64, 0, 0, 0, 0, 0]) == 0;
    let child = fork();
    if child == 0 {
        // SAFETY: as above; the mapping was inherited.
        let saw = unsafe { word(0).read_volatile() == 1 && word(1).read_volatile() == 2 };
        // SAFETY: as above.
        unsafe { word(0).write_volatile(100) };
        // The kernel writes the second page.
        let read = call(nr::READ, pipe[0] as u64, word(1) as u64, 8) == 8;
        let writable = call(nr::MPROTECT, page + 2 * 4096, 4096, 3) == 0;
        // SAFETY: the page was made writable just now.
        unsafe { word(2).write_volatile(300) };
        // SAFETY: as above.
        let own = unsafe {
            word(0).read_volatile() == 100
                && word(1).read_volatile() == 200
                && word(2).read_volatile() == 300
        };
        exit(if saw && read && writable && own { 0 } else { 1 });
    }
    let fed = write(pipe[1] as u64, &200u64.to_le_bytes()) == 8;
    let child_ok = wait(child) == Some(0);
    // SAFETY: as above.
    let kept = unsafe {
        word(0).read_volatile() == 1 && word(1).read_volatile() == 2 && word(2).read_volatile() == 3
    };
    // The parent's pages are its own again: writing them works.
    // SAFETY: the first two pages are still readable and writable here.
    unsafe { word(0).write_volatile(7) };
    // SAFETY: as above.
    let wrote = unsafe { word(0).read_volatile() } == 7;
    call(nr::CLOSE, pipe[0] as u64, 0, 0);
    call(nr::CLOSE, pipe[1] as u64, 0, 0);
    call(nr::MUNMAP, page, 3 * 4096, 0);
    checks.check(
        "copy-on-write fork",
        protected && piped && fed && child_ok && kept && wrote,
        "a page written after fork was seen by the other process, or lost",
    );
}

/// `MAP_SHARED`: a page a child writes and its parent reads, and a file
/// mapping that writes back.
fn shared_memory(checks: &mut Checks) {
    const SHARED_ANONYMOUS: u64 = 0x01 | 0x20;
    let page = syscall(nr::MMAP, [0, 4096, 3, SHARED_ANONYMOUS, u64::MAX, 0]);
    let mapped = page > 0;
    if mapped {
        let child = fork();
        if child == 0 {
            // SAFETY: the page was mapped readable and writable above.
            unsafe { (page as *mut u64).write_volatile(0x5ade) };
            exit(0);
        }
        wait(child);
    }
    // SAFETY: as above.
    let seen = mapped && unsafe { (page as *const u64).read_volatile() } == 0x5ade;
    checks.check(
        "shared memory across fork",
        seen,
        "a MAP_SHARED page was not shared with a child",
    );

    let fd = open("/tmp/linux-test-map", 0o102, 0o644);
    let sized = fd >= 0 && call(nr::FTRUNCATE, fd as u64, 4096, 0) == 0;
    let map = syscall(nr::MMAP, [0, 4096, 3, 0x01, fd as u64, 0]);
    if map > 0 {
        // SAFETY: mapped readable and writable just now.
        unsafe {
            core::ptr::copy_nonoverlapping(b"through a mapping".as_ptr(), map as *mut u8, 17)
        };
        call(nr::MUNMAP, map as u64, 4096, 0);
    }
    let mut back = [0u8; 17];
    let read = syscall(
        nr::PREAD64,
        [fd as u64, back.as_mut_ptr() as u64, 17, 0, 0, 0],
    );
    call(nr::CLOSE, fd as u64, 0, 0);
    let mut buffer = [0; 128];
    call(
        nr::UNLINKAT,
        AT_FDCWD,
        path("/tmp/linux-test-map", &mut buffer),
        0,
    );
    checks.check(
        "shared file mapping",
        sized && map > 0 && read == 17 && &back == b"through a mapping",
        "what was written through a MAP_SHARED file mapping did not reach the file",
    );
}

/// Arguments at the edge of the address space and of time: errors, never
/// a kernel that falls over (the kernel once panicked on an overflow here).
fn hostile_arguments(checks: &mut Checks) {
    const FIXED_ANONYMOUS: u64 = 0x10 | 0x20 | 0x02;
    let top = syscall(
        nr::MMAP,
        [
            0xffff_ffff_ffff_f000,
            0x2000,
            3,
            FIXED_ANONYMOUS,
            u64::MAX,
            0,
        ],
    ) == -12;
    let mut pair = [0i32; 2];
    syscall(
        nr::SOCKETPAIR,
        [1, SOCK_STREAM, 0, pair.as_mut_ptr() as u64, 0, 0],
    );
    write(pair[0] as u64, b"x");
    let edge = syscall(nr::RECVMSG, [pair[1] as u64, u64::MAX - 4, 0x40, 0, 0, 0]) == -14;
    call(nr::CLOSE, pair[0] as u64, 0, 0);
    call(nr::CLOSE, pair[1] as u64, 0, 0);
    let timer = call(nr::TIMERFD_CREATE, 1, 0, 0) as u64;
    let forever = [i64::MAX as u64, 999_999_999, i64::MAX as u64, 999_999_999];
    let armed = syscall(
        nr::TIMERFD_SETTIME,
        [timer, 0, forever.as_ptr() as u64, 0, 0, 0],
    ) == 0;
    call(nr::CLOSE, timer, 0, 0);
    checks.check(
        "hostile arguments",
        top && edge && armed,
        "an mmap past the top, a message at the end of memory, or an endless timer was not refused or taken",
    );
}

/// `reboot(2)` refuses what it should, without restarting anything:
/// wrong magic numbers, unknown commands, and callers that are not
/// root; it takes the Ctrl-Alt-Del settings.
fn reboot_refusals(checks: &mut Checks) {
    const MAGIC1: u64 = 0xfee1_dead;
    const MAGIC2: u64 = 672_274_793;
    const RESTART: u64 = 0x0123_4567;
    const EINVAL: i64 = -22;
    const EPERM: i64 = -1;
    let bad_magic = call(nr::REBOOT, 0xdead, MAGIC2, RESTART) == EINVAL
        && call(nr::REBOOT, MAGIC1, 1, RESTART) == EINVAL;
    let unknown = call(nr::REBOOT, MAGIC1, MAGIC2, 0x1234_5678) == EINVAL;
    // Ctrl-Alt-Del on, then off.
    let cad = call(nr::REBOOT, MAGIC1, MAGIC2, 0x89ab_cdef) == 0
        && call(nr::REBOOT, MAGIC1, MAGIC2, 0) == 0;
    let child = fork();
    if child == 0 {
        let dropped = call(nr::SETUID, 65534, 0, 0) == 0;
        let refused = call(nr::REBOOT, MAGIC1, MAGIC2, RESTART) == EPERM;
        exit(u64::from(!(dropped && refused)));
    }
    let unprivileged = wait(child) == Some(0);
    checks.check(
        "reboot",
        bad_magic && unknown && cad && unprivileged,
        "reboot(2) took a request it should refuse",
    );
}

fn monotonic() -> u64 {
    let mut time = [0u64; 2];
    call(nr::CLOCK_GETTIME, 1, time.as_mut_ptr() as u64, 0);
    time[0] * 1_000_000_000 + time[1]
}

/// How long the cheapest system call takes, for the log: a line
/// `measure: getppid N ns`, which the self-test prints.
fn measure_system_calls() {
    const CALLS: u64 = 100_000;
    let start = monotonic();
    for _ in 0..CALLS {
        call(nr::GETPPID, 0, 0, 0);
    }
    let took = monotonic() - start;
    print("measure: getppid ");
    print_number(took / CALLS);
    print(" ns\n");
}

#[unsafe(no_mangle)]
extern "C" fn program_main(stack: *const u64) -> ! {
    // SAFETY: the kernel laid the stack out as Linux does: argc, the
    // argument pointers, a null, the environment pointers, a null, then
    // the auxiliary vector.
    let argc = unsafe { *stack } as usize;
    let argument = |index: usize| c_string(unsafe { *stack.add(1 + index) } as *const u8);
    let hwcap2 = {
        // SAFETY: as above: past the arguments and the environment come
        // the auxiliary vector's pairs, up to AT_NULL.
        let mut at = unsafe { stack.add(argc + 2) };
        while unsafe { *at } != 0 {
            at = unsafe { at.add(1) };
        }
        at = unsafe { at.add(1) };
        let mut found = 0;
        while unsafe { *at } != 0 {
            if unsafe { *at } == 26 {
                found = unsafe { *at.add(1) };
            }
            at = unsafe { at.add(2) };
        }
        found
    };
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
    if argc >= 6 && argument(1) == b"zero" {
        exit(zero(
            argument(2),
            number(argument(3)),
            number(argument(4)),
            argument(5),
        ));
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
    // Again, ending inside a page (as LTP's brk01 does), with the last
    // byte written; then a page of the heap made read-only, and the heap
    // grown past it (brk02).
    let end = start + 2 * 4096 - 1;
    let regrown = call(nr::BRK, end, 0, 0) as u64 == end;
    // SAFETY: the heap reaches `end` now.
    unsafe { (end as *mut u8).write_volatile(3) };
    let protected = call(nr::MPROTECT, start + 4096, 4096, 1) == 0;
    let past = call(nr::BRK, start + 3 * 4096, 0, 0) as u64 == start + 3 * 4096;
    call(nr::BRK, start, 0, 0);
    checks.check(
        "brk",
        grown == start + 100_000 && filled && shrunk == start && regrown && protected && past,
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
            path("/usr/test/link", &mut buffer),
            link.as_mut_ptr() as u64,
            64,
            0,
            0,
        ],
    );
    checks.check(
        "readlink",
        len == 18 && &link[..18] == b"../../etc/hostname",
        "/usr/test/link does not point at ../../etc/hostname",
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

    processes(&mut checks);
    rings(&mut checks);
    disk_files(&mut checks);
    network(&mut checks);
    socket_options(&mut checks);
    lingering(&mut checks);
    tcp_info(&mut checks);
    tcp_settings(&mut checks);
    network6(&mut checks);
    ping_socket(&mut checks);
    leases(&mut checks);
    asynchronous_io(&mut checks);
    uts_namespace(&mut checks);
    ipc_namespace(&mut checks);
    time_namespace(&mut checks);
    mount_namespace(&mut checks);
    pid_namespace(&mut checks);
    user_namespace(&mut checks);
    network_namespace(&mut checks);
    timers(&mut checks);
    threads(&mut checks);
    shared_memory_process(&mut checks);
    system_files(&mut checks);
    event_files(&mut checks);
    unix_sockets(&mut checks);
    signal_return(&mut checks);
    copy_on_write(&mut checks);
    affinity(&mut checks);
    robust_futexes(&mut checks);
    passing_files(&mut checks);
    mount_api(&mut checks);
    pidfds(&mut checks);
    loop_devices(&mut checks);
    loop_partitions(&mut checks);
    shared_memory(&mut checks);
    fifos(&mut checks);
    limits(&mut checks);
    credentials(&mut checks);
    system_v_memory(&mut checks);
    memory_advice(&mut checks);
    select_priority_clock(&mut checks);
    job_control(&mut checks);
    core_dumps(&mut checks);
    splicing(&mut checks);
    message_queues(&mut checks);
    cpu_time(&mut checks);
    change_root(&mut checks);
    tracing(&mut checks);
    hostile_arguments(&mut checks);
    reboot_refusals(&mut checks);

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
        // With FSGSBASE (AT_HWCAP2 bit 1) a program sets its base itself,
        // and the kernel keeps what it set.
        if hwcap2 & 2 != 0 {
            static mut OTHER: [u64; 2] = [0x7E57_0002, 0];
            let other = &raw mut OTHER as u64;
            // SAFETY: points %fs at another block of this program's.
            unsafe { asm!("wrfsbase {}", in(reg) other) };
            call(nr::GETPPID, 0, 0, 0);
            let mut told = 0u64;
            call(nr::ARCH_PRCTL, 0x1003, &raw mut told as u64, 0);
            let kept: u64;
            // SAFETY: reads the first word of the block %fs points at.
            unsafe { asm!("mov {}, fs:[0]", out(reg) kept) };
            call(nr::ARCH_PRCTL, 0x1002, base, 0);
            checks.check(
                "wrfsbase",
                told == other && kept == 0x7E57_0002,
                "a base the program set itself was lost or not reported",
            );
        }
    }
    let _ = hwcap2;
    let _ = nr::ARCH_PRCTL;
    measure_system_calls();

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

// Where a signal handler returns: `rt_sigreturn`.
#[cfg(target_arch = "x86_64")]
global_asm!(
    ".globl restorer",
    "restorer:",
    "mov eax, 15",
    "syscall",
    "ud2"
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
    fn _start();
    fn restorer();
    fn thread_clone(flags: u64, stack: u64, parent_tid: u64, child_tid: u64, tls: u64) -> i64;
}

#[panic_handler]
fn panic(_: &core::panic::PanicInfo) -> ! {
    print("linux-test: panic\n");
    exit(99)
}
