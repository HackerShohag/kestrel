// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! What differs between the architectures in the Linux ABI: system call
//! numbers, the layout of `struct stat`, the `open` flags.

use kestrel_vfs::{Metadata, OpenOptions};

/// A system call, whatever the architecture calls it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Call {
    Read,
    Write,
    Readv,
    Writev,
    Preadv,
    Pwritev,
    Preadv2,
    Pwritev2,
    Pread64,
    Open,
    Openat,
    Close,
    Lseek,
    Stat,
    Lstat,
    Fstat,
    Newfstatat,
    Getdents64,
    Getcwd,
    Chdir,
    Fchdir,
    Mount,
    Umount2,
    Shmget,
    Shmat,
    Shmdt,
    Shmctl,
    Semget,
    Semop,
    Semtimedop,
    Semctl,
    Msgget,
    Msgsnd,
    Msgrcv,
    Msgctl,
    Faccessat2,
    Mkdir,
    Mkdirat,
    Mknod,
    Mknodat,
    Personality,
    RtSigpending,
    RtSigtimedwait,
    RtSigqueueinfo,
    RtTgsigqueueinfo,
    ClockGetres,
    Rmdir,
    Unlink,
    Unlinkat,
    Readlink,
    Readlinkat,
    Access,
    Faccessat,
    Dup,
    Dup2,
    Dup3,
    Fcntl,
    Ioctl,
    Brk,
    Mmap,
    Munmap,
    Mprotect,
    Madvise,
    Uname,
    Getpid,
    Getppid,
    Gettid,
    Getuid,
    Geteuid,
    Getgid,
    Getegid,
    Setuid,
    Setgid,
    Setreuid,
    Setregid,
    Setresuid,
    Setresgid,
    Getresuid,
    Getresgid,
    Setfsuid,
    Setfsgid,
    Getgroups,
    Setgroups,
    SetTidAddress,
    SetRobustList,
    RtSigaction,
    RtSigprocmask,
    ArchPrctl,
    Prctl,
    Sethostname,
    Setdomainname,
    Flock,
    Splice,
    MqOpen,
    MqUnlink,
    MqTimedsend,
    MqTimedreceive,
    MqNotify,
    MqGetsetattr,
    Tee,
    Vmsplice,
    CopyFileRange,
    ClockGettime,
    Nanosleep,
    ClockNanosleep,
    SchedYield,
    Getrandom,
    Prlimit64,
    Getrlimit,
    Setrlimit,
    Exit,
    ExitGroup,
    Fork,
    Vfork,
    Clone,
    Execve,
    Wait4,
    Waitid,
    Kill,
    Tkill,
    Tgkill,
    Pipe,
    Pipe2,
    Setpgid,
    Getpgid,
    Getpgrp,
    Setsid,
    Getsid,
    RtSigreturn,
    RtSigsuspend,
    Sigaltstack,
    Pause,
    Umask,
    Getrusage,
    Times,
    Gettimeofday,
    Settimeofday,
    ClockSettime,
    Getpriority,
    Setpriority,
    Mlock,
    Mremap,
    Mlock2,
    Munlock,
    Mlockall,
    Munlockall,
    Mincore,
    Fadvise64,
    Select,
    Pselect6,
    Sysinfo,
    Truncate,
    Ftruncate,
    Symlink,
    Symlinkat,
    Link,
    Linkat,
    /// Calls that succeed and do nothing here: ownership, modes, times,
    /// syncing, user and group changes (everything runs as root).
    Ignored,
    Poll,
    Ppoll,
    Sendfile,
    /// Calls C libraries probe for and do without: `ENOSYS`, as from a
    /// kernel that predates them, and not logged (`rseq`).
    Unsupported,
    Pwrite64,
    /// `fsync` and `fdatasync`.
    Fsync,
    /// `sync` and `syncfs`.
    Sync,
    /// Kestrel's own: `kq` queues (`crate::ring`). The same numbers on
    /// every architecture, above Linux's.
    KqSetup,
    KqEnter,
    Rename,
    Renameat,
    Renameat2,
    Chmod,
    Fchmod,
    Setxattr,
    Lsetxattr,
    Fsetxattr,
    Getxattr,
    Lgetxattr,
    Fgetxattr,
    Listxattr,
    Llistxattr,
    Flistxattr,
    Removexattr,
    Lremovexattr,
    Fremovexattr,
    Fchmodat,
    Chown,
    Fchown,
    Lchown,
    Fchownat,
    Utimensat,
    Statfs,
    Fstatfs,
    Eventfd,
    Eventfd2,
    Signalfd,
    Signalfd4,
    TimerfdCreate,
    TimerfdSettime,
    TimerfdGettime,
    EpollCreate,
    EpollCreate1,
    EpollCtl,
    EpollWait,
    EpollPwait,
    Msync,
    Fallocate,
    Futex,
    SchedGetaffinity,
    Statx,
    SchedSetaffinity,
    Alarm,
    Getitimer,
    Setitimer,
    Socket,
    Socketpair,
    Bind,
    Listen,
    Accept,
    Accept4,
    Connect,
    Getsockname,
    Getpeername,
    Sendto,
    Recvfrom,
    Sendmsg,
    Recvmsg,
    Shutdown,
    Setsockopt,
    Getsockopt,
}

/// The numbers of Kestrel's own calls.
pub const KQ_SETUP: u64 = 1000;
pub const KQ_ENTER: u64 = 1001;

/// The call with number `number` on this architecture.
#[cfg(not(target_arch = "aarch64"))]
pub fn call(number: u64) -> Option<Call> {
    use Call::*;
    Some(match number {
        0 => Read,
        1 => Write,
        2 => Open,
        3 => Close,
        4 => Stat,
        5 => Fstat,
        6 => Lstat,
        7 => Poll,
        202 => Futex,
        26 => Msync,
        285 => Fallocate,
        284 => Eventfd,
        290 => Eventfd2,
        282 => Signalfd,
        289 => Signalfd4,
        283 => TimerfdCreate,
        286 => TimerfdSettime,
        287 => TimerfdGettime,
        213 => EpollCreate,
        291 => EpollCreate1,
        233 => EpollCtl,
        232 => EpollWait,
        281 => EpollPwait,
        203 => SchedSetaffinity,
        204 => SchedGetaffinity,
        332 => Statx,
        36 => Getitimer,
        37 => Alarm,
        38 => Setitimer,
        41 => Socket,
        42 => Connect,
        43 => Accept,
        44 => Sendto,
        45 => Recvfrom,
        46 => Sendmsg,
        47 => Recvmsg,
        48 => Shutdown,
        49 => Bind,
        50 => Listen,
        51 => Getsockname,
        52 => Getpeername,
        53 => Socketpair,
        54 => Setsockopt,
        55 => Getsockopt,
        288 => Accept4,
        74 | 75 => Fsync,
        162 | 306 => Sync,
        18 => Pwrite64,
        KQ_SETUP => KqSetup,
        KQ_ENTER => KqEnter,
        8 => Lseek,
        40 => Sendfile,
        271 => Ppoll,
        334 => Unsupported,
        9 => Mmap,
        10 => Mprotect,
        11 => Munmap,
        12 => Brk,
        13 => RtSigaction,
        14 => RtSigprocmask,
        16 => Ioctl,
        17 => Pread64,
        19 => Readv,
        20 => Writev,
        188 => Setxattr,
        189 => Lsetxattr,
        190 => Fsetxattr,
        191 => Getxattr,
        192 => Lgetxattr,
        193 => Fgetxattr,
        194 => Listxattr,
        195 => Llistxattr,
        196 => Flistxattr,
        197 => Removexattr,
        198 => Lremovexattr,
        199 => Fremovexattr,
        295 => Preadv,
        296 => Pwritev,
        327 => Preadv2,
        328 => Pwritev2,
        21 => Access,
        24 => SchedYield,
        28 => Madvise,
        32 => Dup,
        33 => Dup2,
        35 => Nanosleep,
        39 => Getpid,
        60 => Exit,
        63 => Uname,
        72 => Fcntl,
        79 => Getcwd,
        80 => Chdir,
        81 => Fchdir,
        165 => Mount,
        164 => Settimeofday,
        227 => ClockSettime,
        140 => Getpriority,
        141 => Setpriority,
        149 => Mlock,
        25 => Mremap,
        150 => Munlock,
        151 => Mlockall,
        152 => Munlockall,
        325 => Mlock2,
        27 => Mincore,
        221 => Fadvise64,
        23 => Select,
        270 => Pselect6,
        29 => Shmget,
        30 => Shmat,
        31 => Shmctl,
        67 => Shmdt,
        64 => Semget,
        65 => Semop,
        66 => Semctl,
        68 => Msgget,
        69 => Msgsnd,
        70 => Msgrcv,
        71 => Msgctl,
        220 => Semtimedop,
        166 => Umount2,
        439 => Faccessat2,
        133 => Mknod,
        135 => Personality,
        127 => RtSigpending,
        128 => RtSigtimedwait,
        129 => RtSigqueueinfo,
        297 => RtTgsigqueueinfo,
        229 => ClockGetres,
        259 => Mknodat,
        83 => Mkdir,
        84 => Rmdir,
        87 => Unlink,
        89 => Readlink,
        102 => Getuid,
        104 => Getgid,
        107 => Geteuid,
        108 => Getegid,
        110 => Getppid,
        158 => ArchPrctl,
        157 => Prctl,
        170 => Sethostname,
        171 => Setdomainname,
        73 => Flock,
        275 => Splice,
        240 => MqOpen,
        241 => MqUnlink,
        242 => MqTimedsend,
        243 => MqTimedreceive,
        244 => MqNotify,
        245 => MqGetsetattr,
        276 => Tee,
        278 => Vmsplice,
        326 => CopyFileRange,
        186 => Gettid,
        217 => Getdents64,
        218 => SetTidAddress,
        228 => ClockGettime,
        230 => ClockNanosleep,
        231 => ExitGroup,
        257 => Openat,
        258 => Mkdirat,
        262 => Newfstatat,
        263 => Unlinkat,
        267 => Readlinkat,
        269 => Faccessat,
        273 => SetRobustList,
        292 => Dup3,
        302 => Prlimit64,
        97 => Getrlimit,
        160 => Setrlimit,
        318 => Getrandom,
        56 => Clone,
        57 => Fork,
        58 => Vfork,
        59 => Execve,
        61 => Wait4,
        247 => Waitid,
        62 => Kill,
        200 => Tkill,
        234 => Tgkill,
        22 => Pipe,
        293 => Pipe2,
        109 => Setpgid,
        121 => Getpgid,
        111 => Getpgrp,
        112 => Setsid,
        124 => Getsid,
        15 => RtSigreturn,
        130 => RtSigsuspend,
        131 => Sigaltstack,
        34 => Pause,
        95 => Umask,
        98 => Getrusage,
        100 => Times,
        96 => Gettimeofday,
        99 => Sysinfo,
        76 => Truncate,
        77 => Ftruncate,
        88 => Symlink,
        266 => Symlinkat,
        86 => Link,
        265 => Linkat,
        // setuid, setgid, setreuid, setregid, setresuid, setresgid,
        // getgroups, setgroups.
        105 => Setuid,
        106 => Setgid,
        113 => Setreuid,
        114 => Setregid,
        115 => Getgroups,
        116 => Setgroups,
        117 => Setresuid,
        118 => Getresuid,
        119 => Setresgid,
        120 => Getresgid,
        122 => Setfsuid,
        123 => Setfsgid,
        82 => Rename,
        264 => Renameat,
        316 => Renameat2,
        90 => Chmod,
        91 => Fchmod,
        268 => Fchmodat,
        92 => Chown,
        93 => Fchown,
        94 => Lchown,
        260 => Fchownat,
        280 => Utimensat,
        137 => Statfs,
        138 => Fstatfs,
        _ => return None,
    })
}

/// The call with number `number` on this architecture: the generic table
/// newer architectures share, which has only the `*at` forms.
#[cfg(target_arch = "aarch64")]
pub fn call(number: u64) -> Option<Call> {
    use Call::*;
    Some(match number {
        17 => Getcwd,
        23 => Dup,
        24 => Dup3,
        25 => Fcntl,
        29 => Ioctl,
        34 => Mkdirat,
        35 => Unlinkat,
        48 => Faccessat,
        49 => Chdir,
        50 => Fchdir,
        40 => Mount,
        170 => Settimeofday,
        112 => ClockSettime,
        141 => Getpriority,
        140 => Setpriority,
        228 => Mlock,
        216 => Mremap,
        229 => Munlock,
        230 => Mlockall,
        231 => Munlockall,
        284 => Mlock2,
        232 => Mincore,
        223 => Fadvise64,
        72 => Pselect6,
        194 => Shmget,
        195 => Shmctl,
        196 => Shmat,
        197 => Shmdt,
        186 => Msgget,
        187 => Msgctl,
        188 => Msgrcv,
        189 => Msgsnd,
        190 => Semget,
        191 => Semctl,
        192 => Semtimedop,
        193 => Semop,
        39 => Umount2,
        439 => Faccessat2,
        33 => Mknodat,
        92 => Personality,
        136 => RtSigpending,
        137 => RtSigtimedwait,
        138 => RtSigqueueinfo,
        240 => RtTgsigqueueinfo,
        114 => ClockGetres,
        56 => Openat,
        57 => Close,
        61 => Getdents64,
        62 => Lseek,
        63 => Read,
        64 => Write,
        65 => Readv,
        66 => Writev,
        5 => Setxattr,
        6 => Lsetxattr,
        7 => Fsetxattr,
        8 => Getxattr,
        9 => Lgetxattr,
        10 => Fgetxattr,
        11 => Listxattr,
        12 => Llistxattr,
        13 => Flistxattr,
        14 => Removexattr,
        15 => Lremovexattr,
        16 => Fremovexattr,
        69 => Preadv,
        70 => Pwritev,
        286 => Preadv2,
        287 => Pwritev2,
        67 => Pread64,
        78 => Readlinkat,
        79 => Newfstatat,
        80 => Fstat,
        93 => Exit,
        94 => ExitGroup,
        96 => SetTidAddress,
        99 => SetRobustList,
        101 => Nanosleep,
        113 => ClockGettime,
        115 => ClockNanosleep,
        124 => SchedYield,
        134 => RtSigaction,
        135 => RtSigprocmask,
        160 => Uname,
        172 => Getpid,
        173 => Getppid,
        174 => Getuid,
        175 => Geteuid,
        176 => Getgid,
        177 => Getegid,
        178 => Gettid,
        214 => Brk,
        215 => Munmap,
        222 => Mmap,
        226 => Mprotect,
        233 => Madvise,
        261 => Prlimit64,
        163 => Getrlimit,
        164 => Setrlimit,
        278 => Getrandom,
        220 => Clone,
        221 => Execve,
        260 => Wait4,
        95 => Waitid,
        167 => Prctl,
        161 => Sethostname,
        162 => Setdomainname,
        32 => Flock,
        76 => Splice,
        180 => MqOpen,
        181 => MqUnlink,
        182 => MqTimedsend,
        183 => MqTimedreceive,
        184 => MqNotify,
        185 => MqGetsetattr,
        77 => Tee,
        75 => Vmsplice,
        285 => CopyFileRange,
        129 => Kill,
        130 => Tkill,
        131 => Tgkill,
        59 => Pipe2,
        154 => Setpgid,
        155 => Getpgid,
        157 => Setsid,
        156 => Getsid,
        139 => RtSigreturn,
        133 => RtSigsuspend,
        132 => Sigaltstack,
        166 => Umask,
        165 => Getrusage,
        153 => Times,
        169 => Gettimeofday,
        179 => Sysinfo,
        45 => Truncate,
        46 => Ftruncate,
        36 => Symlinkat,
        37 => Linkat,
        // setgid, setuid, setreuid, setregid, setresuid, setresgid,
        // getgroups, setgroups.
        143 => Setregid,
        144 => Setgid,
        145 => Setreuid,
        146 => Setuid,
        147 => Setresuid,
        148 => Getresuid,
        149 => Setresgid,
        150 => Getresgid,
        151 => Setfsuid,
        152 => Setfsgid,
        158 => Getgroups,
        159 => Setgroups,
        38 => Renameat,
        276 => Renameat2,
        52 => Fchmod,
        53 => Fchmodat,
        54 => Fchownat,
        55 => Fchown,
        88 => Utimensat,
        43 => Statfs,
        44 => Fstatfs,
        71 => Sendfile,
        98 => Futex,
        227 => Msync,
        47 => Fallocate,
        19 => Eventfd2,
        74 => Signalfd4,
        85 => TimerfdCreate,
        86 => TimerfdSettime,
        87 => TimerfdGettime,
        20 => EpollCreate1,
        21 => EpollCtl,
        22 => EpollPwait,
        122 => SchedSetaffinity,
        123 => SchedGetaffinity,
        291 => Statx,
        102 => Getitimer,
        103 => Setitimer,
        198 => Socket,
        199 => Socketpair,
        200 => Bind,
        201 => Listen,
        202 => Accept,
        203 => Connect,
        204 => Getsockname,
        205 => Getpeername,
        206 => Sendto,
        207 => Recvfrom,
        208 => Setsockopt,
        209 => Getsockopt,
        210 => Shutdown,
        211 => Sendmsg,
        212 => Recvmsg,
        242 => Accept4,
        82 | 83 => Fsync,
        81 | 267 => Sync,
        68 => Pwrite64,
        KQ_SETUP => KqSetup,
        KQ_ENTER => KqEnter,
        73 => Ppoll,
        293 => Unsupported,
        _ => return None,
    })
}

/// `open` flags. Access mode and the common bits are the same everywhere.
pub const O_ACCMODE: u64 = 3;
pub const O_CREAT: u64 = 0o100;
pub const O_EXCL: u64 = 0o200;
pub const O_TRUNC: u64 = 0o1000;
pub const O_APPEND: u64 = 0o2000;
pub const O_CLOEXEC: u64 = 0o2000000;
pub const O_NONBLOCK: u64 = 0o4000;
pub const O_PATH: u64 = 0o10000000;
#[cfg(not(target_arch = "aarch64"))]
pub const O_DIRECTORY: u64 = 0o200000;
#[cfg(not(target_arch = "aarch64"))]
pub const O_NOFOLLOW: u64 = 0o400000;
#[cfg(target_arch = "aarch64")]
pub const O_DIRECTORY: u64 = 0o40000;
#[cfg(target_arch = "aarch64")]
pub const O_NOFOLLOW: u64 = 0o100000;

/// What `open`'s `flags` and `mode` ask the VFS for.
pub fn open_options(flags: u64, mode: u64) -> OpenOptions {
    // O_PATH keeps only O_DIRECTORY and O_NOFOLLOW (and O_CLOEXEC, which is
    // the descriptor's), as on Linux.
    if flags & O_PATH != 0 {
        return OpenOptions {
            directory: flags & O_DIRECTORY != 0,
            no_follow: flags & O_NOFOLLOW != 0,
            path: true,
            ..OpenOptions::default()
        };
    }
    let access = flags & O_ACCMODE;
    OpenOptions {
        read: access == 0 || access == 2,
        write: access == 1 || access == 2,
        append: flags & O_APPEND != 0,
        create: flags & O_CREAT != 0,
        exclusive: flags & O_EXCL != 0,
        truncate: flags & O_TRUNC != 0,
        directory: flags & O_DIRECTORY != 0,
        no_follow: flags & O_NOFOLLOW != 0,
        path: false,
        permissions: (mode & 0o7777) as u16,
    }
}

/// A device number as user space sees it (glibc's 64-bit `dev_t`).
/// `struct statx` for `metadata`: the basic fields (`STATX_BASIC_STATS`)
/// and the mount, as `mask` says they are there.
pub fn statx(metadata: &Metadata) -> [u8; 256] {
    const STATX_BASIC_STATS: u32 = 0x7FF;
    const STATX_MNT_ID: u32 = 0x1000;
    let mut out = [0u8; 256];
    let mut put = |at: usize, bytes: &[u8]| out[at..at + bytes.len()].copy_from_slice(bytes);
    let mode = metadata.kind.mode_bits() as u16 | metadata.permissions;
    put(0, &(STATX_BASIC_STATS | STATX_MNT_ID).to_le_bytes());
    put(4, &4096u32.to_le_bytes());
    put(16, &metadata.links.to_le_bytes());
    put(20, &metadata.uid.to_le_bytes());
    put(24, &metadata.gid.to_le_bytes());
    put(28, &mode.to_le_bytes());
    put(32, &metadata.inode.to_le_bytes());
    put(40, &metadata.size.to_le_bytes());
    put(48, &metadata.size.div_ceil(512).to_le_bytes());
    for (at, time) in [
        (64, metadata.times.accessed),
        (96, metadata.times.changed),
        (112, metadata.times.modified),
    ] {
        put(at, &time.as_secs().to_le_bytes());
        put(at + 8, &time.subsec_nanos().to_le_bytes());
    }
    put(128, &metadata.rdev.0.to_le_bytes());
    put(132, &metadata.rdev.1.to_le_bytes());
    // The file system's device, as major and minor of its number.
    let device = metadata.device;
    let major = ((device >> 8) & 0xFFF | (device >> 32) & !0xFFF) as u32;
    let minor = (device & 0xFF | (device >> 12) & !0xFF) as u32;
    put(136, &major.to_le_bytes());
    put(140, &minor.to_le_bytes());
    put(144, &device.to_le_bytes());
    out
}

pub fn device_number(major: u32, minor: u32) -> u64 {
    let (major, minor) = (u64::from(major), u64::from(minor));
    (major & 0xFFFF_F000) << 32
        | (major & 0xFFF) << 8
        | (minor & 0xFFFF_FF00) << 12
        | (minor & 0xFF)
}

/// The size of `struct stat`.
#[cfg(not(target_arch = "aarch64"))]
pub const STAT_SIZE: usize = 144;
#[cfg(target_arch = "aarch64")]
pub const STAT_SIZE: usize = 128;

/// `struct stat` for `metadata`.
pub fn stat(metadata: &Metadata) -> [u8; STAT_SIZE] {
    let mut out = [0u8; STAT_SIZE];
    let mut put = |at: usize, bytes: &[u8]| out[at..at + bytes.len()].copy_from_slice(bytes);
    let mode = metadata.kind.mode_bits() | u32::from(metadata.permissions);
    let rdev = device_number(metadata.rdev.0, metadata.rdev.1);
    let blocks = metadata.size.div_ceil(512);
    let block_size: u32 = 4096;
    put(0, &metadata.device.to_le_bytes());
    put(8, &metadata.inode.to_le_bytes());
    #[cfg(not(target_arch = "aarch64"))]
    {
        put(16, &u64::from(metadata.links).to_le_bytes());
        put(24, &mode.to_le_bytes());
        put(28, &metadata.uid.to_le_bytes());
        put(32, &metadata.gid.to_le_bytes());
        put(40, &rdev.to_le_bytes());
        put(48, &metadata.size.to_le_bytes());
        put(56, &u64::from(block_size).to_le_bytes());
        put(64, &blocks.to_le_bytes());
    }
    // The times are at the same places on both.
    for (at, time) in [
        (72, metadata.times.accessed),
        (88, metadata.times.modified),
        (104, metadata.times.changed),
    ] {
        put(at, &time.as_secs().to_le_bytes());
        put(at + 8, &u64::from(time.subsec_nanos()).to_le_bytes());
    }
    #[cfg(target_arch = "aarch64")]
    {
        put(16, &mode.to_le_bytes());
        put(20, &metadata.links.to_le_bytes());
        put(24, &metadata.uid.to_le_bytes());
        put(28, &metadata.gid.to_le_bytes());
        put(32, &rdev.to_le_bytes());
        put(48, &metadata.size.to_le_bytes());
        put(56, &block_size.to_le_bytes());
        put(64, &blocks.to_le_bytes());
    }
    out
}

/// The machine name `uname` reports, and `AT_PLATFORM`.
#[cfg(not(target_arch = "aarch64"))]
pub const MACHINE_NAME: &str = "x86_64";
#[cfg(target_arch = "aarch64")]
pub const MACHINE_NAME: &str = "aarch64";
