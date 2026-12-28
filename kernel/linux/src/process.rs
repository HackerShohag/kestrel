// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! A Linux process: loading a program, running it, and its system calls.
//!
//! A process runs on the task that calls [`Process::run`], which returns
//! when the program exits or is killed; a process made by `fork` runs on a
//! task of its own. One thread per process for now. Signals are delivered
//! on the way back to user mode, through a frame on the user stack.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, Ordering};
use core::time::Duration;

use kestrel_core::arch::user::{ReturnReason, UserContext};
use kestrel_core::mm::vm::{self, VmPerms, VmSpace};
use kestrel_core::sync::{Mutex, MutexGuard, SpinLock};
use kestrel_core::time;
use kestrel_vfs::{Change, Credentials, Errno, FileType, Inode, Location, Result, Vfs, Whence};

use crate::abi::{self, Call};
use crate::alarm;

/// Log every system call and its result, as `strace` does: the kernel
/// command line option `linux.trace` (set by `init`).
pub static TRACE: AtomicBool = AtomicBool::new(false);
use crate::elf;
use crate::events::{self, Epoll, EventFd, TimerFd};
use crate::family::{self, Shared, Thread};
use crate::file::{File, FileTable, Files, FilesGuard, VfsFile, open_device};
use crate::futex;
use crate::io::{self, Mode};
use crate::kq::{self, Op};
use crate::limits::{self, Limit, Limits};
use crate::locks;
use crate::memory::{Fork, Memory, Protection, STACK_SIZE, STACK_TOP, page_down, page_up};
use crate::netdev;
use crate::poll::{self, PollFd};
use crate::ring::Kq;

#[cfg(not(target_arch = "aarch64"))]
const EPOLL_EVENT: usize = 12;
#[cfg(target_arch = "aarch64")]
const EPOLL_EVENT: usize = 16;
use crate::mountapi;
use crate::packet;
use crate::signal::{
    self, Action, SA_NODEFER, SA_ONSTACK, SA_RESETHAND, SA_RESTART, SA_RESTORER, SIG_DFL, SIG_IGN,
    SIGPROF, SIGVTALRM,
};
use crate::socket::{PacketFile, SocketFile};
use crate::stack::{self, Start};
use crate::unix::{self, UnixSocket};
use kestrel_net::{Endpoint, Family, Kind};

pub use crate::family::Exit;
pub use crate::signal::{SIGBUS, SIGFPE, SIGILL, SIGSEGV, SIGTRAP};

/// A page above the stack with the code a signal handler returns to when
/// the program gave no restorer: `rt_sigreturn`.
const TRAMPOLINE: u64 = STACK_TOP;
#[cfg(not(target_arch = "aarch64"))]
const TRAMPOLINE_CODE: &[u8] = &[0xB8, 0x0F, 0, 0, 0, 0x0F, 0x05];
#[cfg(target_arch = "aarch64")]
const TRAMPOLINE_CODE: &[u8] = &[0x68, 0x11, 0x80, 0xD2, 0x01, 0x00, 0x00, 0xD4];
/// How deep signal handlers may nest before the oldest saved context is
/// forgotten (a handler that leaves by `longjmp` never returns its own).
const MAX_SAVED: usize = 64;
/// How many levels of `#!` scripts an `execve` follows.
const MAX_INTERPRETERS: usize = 2;
/// The largest executable the loader reads.
const MAX_EXECUTABLE: u64 = 256 << 20;
/// The longest path a system call takes.
const PATH_MAX: usize = 4096;
/// `AT_FDCWD`: relative to the working directory.
const AT_FDCWD: u64 = (-100i64) as u64;
const AT_SYMLINK_NOFOLLOW: u64 = 0x100;
const AT_REMOVEDIR: u64 = 0x200;
const AT_EMPTY_PATH: u64 = 0x1000;
/// `personality`'s flag for programs that want a 2.6 version number.
const UNAME26: u32 = 0x0020000;
/// `at` moved by `nanos`, never below zero.
fn shift_time(at: Duration, nanos: i64) -> Duration {
    let moved = at.as_nanos() as i128 + i128::from(nanos);
    Duration::from_nanos(moved.clamp(0, i128::from(u64::MAX)) as u64)
}

/// System V shared memory attached: where, how long, which segment, of
/// which IPC namespace.
type Attachment = (u64, u64, i32, Arc<crate::ipc::Space>);
/// A semaphore set that may hold `SEM_UNDO` sums to take back at exit:
/// the namespace, the set and the process (the set keeps the sums).
type Adjustment = (Arc<crate::ipc::Space>, i32, u32);

/// What the socket options of an Internet socket depend on.
#[derive(Clone, Copy)]
struct Inet {
    kind: Kind,
    family: Family,
    v6_only: bool,
    header_included: Option<bool>,
    icmp_filter: Option<[u32; 8]>,
    reuse: bool,
    broadcast: bool,
    /// The interface it is bound to, or 0.
    device: u32,
    options: kestrel_net::tcp::Options,
    max_segment: usize,
    tcp_info: Option<kestrel_net::tcp::Info>,
}

impl Inet {
    fn of(socket: &SocketFile) -> Inet {
        let socket = socket.socket();
        Inet {
            kind: socket.kind(),
            family: socket.family(),
            v6_only: socket.v6_only(),
            header_included: socket.header_included(),
            icmp_filter: socket.icmp_filter(),
            reuse: socket.reuse_address(),
            broadcast: socket.broadcast(),
            device: socket.device(),
            options: socket.options(),
            max_segment: socket.max_segment(),
            tcp_info: socket.tcp_info(),
        }
    }
}

/// Options of `SOL_SOCKET` that bind to an interface, by name or index.
const SO_BINDTODEVICE: u64 = 25;
const SO_BINDTOIFINDEX: u64 = 62;

/// Apply `setsockopt` of `value` at `level`, `name` to `options`, as
/// Linux checks it: buffers doubled within bounds, keepalive times in
/// whole seconds of at most 32767, at most 127 probes, a segment size
/// from 88 to 32767.
fn tcp_option(
    options: &mut kestrel_net::tcp::Options,
    level: u64,
    name: u64,
    value: i32,
    kind: Kind,
) -> Result<()> {
    use kestrel_net::tcp;
    const SOL_SOCKET: u64 = 1;
    let seconds = |value: i32| {
        if (1..=32767).contains(&value) {
            Ok(Duration::from_secs(value as u64))
        } else {
            Err(Errno::EINVAL)
        }
    };
    match (level, name) {
        // A buffer set is a buffer kept: TCP no longer sizes it by itself
        // (Linux's `SOCK_SNDBUF_LOCK` and `SOCK_RCVBUF_LOCK`).
        (SOL_SOCKET, 7 | 32) => {
            options.snd_buf = tcp::buffer_size(value, tcp::MIN_SNDBUF);
            options.snd_locked = true;
        }
        (SOL_SOCKET, 8 | 33) => {
            options.rcv_buf = tcp::buffer_size(value, tcp::MIN_RCVBUF);
            options.rcv_locked = true;
        }
        (SOL_SOCKET, 9) => options.keepalive = value != 0,
        _ if kind != Kind::Stream => return Err(Errno::ENOPROTOOPT),
        (_, 1) => options.nodelay = value != 0,
        (_, 2) => {
            let size = usize::try_from(value).map_err(|_| Errno::EINVAL)?;
            // 0 is "no limit", as Linux takes it.
            if size == 0 {
                options.max_seg = None;
            } else if (tcp::MIN_MSS..=tcp::MAX_MSS).contains(&size) {
                options.max_seg = Some(size);
            } else {
                return Err(Errno::EINVAL);
            }
        }
        (_, 3) => options.cork = value != 0,
        (_, 4) => options.keep_idle = seconds(value)?,
        (_, 5) => options.keep_interval = seconds(value)?,
        // TCP_USER_TIMEOUT, in milliseconds.
        (_, 18) => {
            let ms = u64::try_from(value).map_err(|_| Errno::EINVAL)?;
            options.user_timeout = Duration::from_millis(ms);
        }
        _ => {
            if !(1..=127).contains(&value) {
                return Err(Errno::EINVAL);
            }
            options.keep_count = value as u32;
        }
    }
    Ok(())
}

/// The size of socket option `name` at `level` on a socket of `kind`
/// (`None`: a Unix stream). An option no layer knows is `ENOPROTOOPT`; a
/// level the socket's protocols do not have is `EOPNOTSUPP` to get and
/// `ENOPROTOOPT` to set, as Linux's IP layer answers.
///
/// `inet` is `None` for a Unix socket.
fn socket_option(level: u64, name: u64, inet: Option<Inet>, set: bool) -> Result<usize> {
    const SOL_SOCKET: u64 = 1;
    const IPPROTO_IP: u64 = 0;
    const IPPROTO_TCP: u64 = 6;
    const IPPROTO_UDP: u64 = 17;
    const IPPROTO_IPV6: u64 = 41;
    const IPPROTO_ICMPV6: u64 = 58;
    const SOL_RAW: u64 = 255;
    let known = |range: core::ops::RangeInclusive<u64>| {
        if range.contains(&name) {
            Ok(4)
        } else {
            Err(Errno::ENOPROTOOPT)
        }
    };
    let kind = inet.map(|inet| inet.kind);
    match (level, kind) {
        (SOL_SOCKET, _) => match name {
            // SO_LINGER, SO_PEERCRED, SO_RCVTIMEO and SO_SNDTIMEO
            13 => Ok(8),
            17 => Ok(12),
            20 | 21 => Ok(16),
            _ => known(1..=80),
        },
        (IPPROTO_IP, Some(_)) => known(1..=50),
        (IPPROTO_IPV6, Some(_)) if inet.is_some_and(|inet| inet.family == Family::V6) => {
            known(1..=80)
        }
        // TCP_INFO
        (IPPROTO_TCP, Some(Kind::Stream)) if name == 11 => Ok(crate::tcpinfo::SIZE),
        (IPPROTO_TCP, Some(Kind::Stream)) => known(1..=40),
        (IPPROTO_UDP, Some(Kind::Datagram)) => known(1..=110),
        // ICMP_FILTER, IPV6_CHECKSUM
        (SOL_RAW, Some(Kind::Raw(_))) => known(1..=10),
        // ICMP6_FILTER is 256 bits.
        (IPPROTO_ICMPV6, Some(Kind::Raw(58))) if name == 1 => Ok(32),
        (IPPROTO_ICMPV6, Some(Kind::Raw(58))) => Err(Errno::ENOPROTOOPT),
        (_, Some(_)) if set => Err(Errno::ENOPROTOOPT),
        _ => Err(Errno::EOPNOTSUPP),
    }
}

/// Whether `file` was opened for reading (not `O_PATH`, which is neither).
/// The kind of Unix domain socket a `socket` type asks for; a raw one is
/// a datagram socket, as on Linux.
fn unix_style(kind: u64) -> unix::Style {
    match kind & 0xf {
        1 => unix::Style::Stream,
        5 => unix::Style::Packet,
        _ => unix::Style::Datagram,
    }
}

fn readable(file: &Arc<dyn File>) -> bool {
    file.access_mode() != 1 && !file.vfs().is_some_and(|open| open.options().path)
}

/// Whether `file` was opened for writing.
fn writable(file: &Arc<dyn File>) -> bool {
    file.access_mode() != 0 && !file.vfs().is_some_and(|open| open.options().path)
}

/// Scheduling policies.
const SCHED_OTHER: u32 = 0;
const SCHED_FIFO: u32 = 1;
const SCHED_RR: u32 = 2;
const SCHED_BATCH: u32 = 3;
const SCHED_IDLE: u32 = 5;
const SCHED_DEADLINE: u32 = 6;

/// The files `name_to_handle_at` gave handles for, by file system and
/// inode, for `open_by_handle_at`.
static HANDLES: SpinLock<BTreeMap<(u64, u64), Arc<Location>>> = SpinLock::new(BTreeMap::new());

/// What `adjtimex` keeps: the NTP discipline's values.
#[derive(Clone, Copy)]
struct Timex {
    offset: i64,
    frequency: i64,
    max_error: i64,
    estimated_error: i64,
    status: i32,
    constant: i64,
    tick: i64,
    tai: i32,
}

/// Linux's at boot: not synchronised, a tick of 1/USER_HZ.
static TIMEX: SpinLock<Timex> = SpinLock::new(Timex {
    offset: 0,
    frequency: 0,
    max_error: 16_000_000,
    estimated_error: 16_000_000,
    status: 0x40,
    constant: 2,
    tick: 10_000,
    tai: 0,
});

/// `F_SETOWN_EX`'s kinds of owner.
const F_OWNER_TID: i32 = 0;
const F_OWNER_PID: i32 = 1;
const F_OWNER_PGRP: i32 = 2;
/// `F_GETLEASE` without a lease.
const F_UNLCK: u64 = 2;

/// What `fcntl` sets on an open file description: who gets its `SIGIO`
/// (kind and id) and which signal. Its lease is in [`crate::lease`].
#[derive(Clone, Copy, Default)]
struct DescriptionState {
    owner: Option<(i32, i32)>,
    signal: u8,
}

/// By the description's address, with a weak reference to know it is
/// still the same description.
type Descriptions = BTreeMap<usize, (Weak<dyn File>, DescriptionState)>;
static DESCRIPTIONS: SpinLock<Descriptions> = SpinLock::new(BTreeMap::new());

fn description_key(file: &Arc<dyn File>) -> usize {
    Arc::as_ptr(file) as *const u8 as usize
}

fn owner_of(file: &Arc<dyn File>) -> DescriptionState {
    DESCRIPTIONS
        .lock()
        .get(&description_key(file))
        .filter(|(weak, _)| weak.strong_count() > 0)
        .map(|(_, state)| *state)
        .unwrap_or_default()
}

fn change_owner(file: &Arc<dyn File>, change: impl FnOnce(&mut DescriptionState)) {
    let mut table = DESCRIPTIONS.lock();
    // Descriptions that went leave their entries: drop those first.
    table.retain(|_, (weak, _)| weak.strong_count() > 0);
    let entry = table
        .entry(description_key(file))
        .or_insert_with(|| (Arc::downgrade(file), DescriptionState::default()));
    change(&mut entry.1);
}

/// `/dev/zero`'s device number: mapping it gives anonymous memory.
const ZERO_DEVICE: (u32, u32) = (1, 5);
/// `wait4`'s and `waitid`'s options about threads (`__WNOTHREAD`,
/// `__WALL`, `__WCLONE`), taken and meaningless while every child is a
/// process.
const THREAD_OPTIONS: u32 = 0xE000_0000;
/// `statfs`'s magic numbers for what is on none of the VFS's file systems.
const PIPEFS_MAGIC: u64 = 0x5049_5045;
const SOCKFS_MAGIC: u64 = 0x534F_434B;
const ANON_INODE_FS_MAGIC: u64 = 0x0904_1934;
/// The wall clock at boot: 2026-11-17 00:00 UTC, until there is a real
/// clock to read.
const BOOT_EPOCH: u64 = 1_794_873_600;

/// How far `settimeofday` and `clock_settime` have moved the wall clock
/// from `BOOT_EPOCH`, in nanoseconds.
static REALTIME_SHIFT: AtomicI64 = AtomicI64::new(0);

/// The wall clock: the fixed date the kernel starts at, or what the
/// real-time clock said at boot (see `set_wall_clock`), as far as it has
/// been set since, plus the time since boot. File times use it too.
pub fn wall_clock() -> Duration {
    realtime_base() + time::now()
}

/// What the wall clock read at boot: `CLOCK_REALTIME` minus
/// `CLOCK_MONOTONIC`.
pub(crate) fn realtime_base() -> Duration {
    let base =
        (BOOT_EPOCH as i128) * 1_000_000_000 + REALTIME_SHIFT.load(Ordering::Relaxed) as i128;
    Duration::from_nanos(base.clamp(0, u64::MAX as i128) as u64)
}

/// Sets the wall clock to `to`, since 1970.
pub fn set_wall_clock(to: Duration) {
    let shift = to.as_nanos() as i128
        - time::now().as_nanos() as i128
        - (BOOT_EPOCH as i128) * 1_000_000_000;
    let shift = shift.clamp(i64::MIN as i128, i64::MAX as i128) as i64;
    REALTIME_SHIFT.store(shift, Ordering::Relaxed);
}

/// `base + offset` for an address a program gave: `EFAULT`, as Linux has
/// it, when it would run past the end of the address space. Arithmetic on
/// what a program passes is never left to overflow (a debug kernel would
/// panic, a release kernel wrap).
fn user_address(base: u64, offset: u64) -> Result<u64> {
    base.checked_add(offset).ok_or(Errno::EFAULT)
}

/// `chown`'s owner and group; -1 leaves one as it is.
fn owner(uid: u64, gid: u64) -> Change {
    let id = |value: u64| (value as u32 != u32::MAX).then_some(value as u32);
    Change {
        uid: id(uid),
        gid: id(gid),
        ..Change::default()
    }
}

static RANDOM: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);

/// Bytes that are hard to guess from outside, not cryptographic.
pub(crate) fn random_bytes(out: &mut [u8]) {
    for chunk in out.chunks_mut(8) {
        let mut x = RANDOM.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed)
            ^ time::now().as_nanos() as u64;
        x ^= x >> 30;
        x = x.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        x ^= x >> 27;
        x = x.wrapping_mul(0x94D0_49BB_1331_11EB);
        x ^= x >> 31;
        chunk.copy_from_slice(&x.to_le_bytes()[..chunk.len()]);
    }
}

/// What to run.
pub struct Program<'a> {
    pub path: &'a str,
    pub arguments: &'a [&'a [u8]],
    pub environment: &'a [&'a [u8]],
    /// The descriptors it starts with: standard input, output, error.
    pub files: Files,
}

/// What the threads of a process share. Every part has its own lock,
/// taken for one step and never across a wait: a thread blocked in `read`
/// holds nothing the others need.
pub struct Group {
    /// The tree of its mount namespace, for naming its files.
    vfs: SpinLock<crate::namespace::VfsRef>,
    /// Its memory: its own, or (`CLONE_VM` without `CLONE_THREAD`, as
    /// `vfork` and `posix_spawn` do) its parent's, until it runs a program.
    memory: SpinLock<Arc<Mutex<Memory>>>,
    files: FileTable,
    cwd: SpinLock<Arc<Location>>,
    /// Its root directory (`chroot`), `None` for the file system's.
    root: SpinLock<Option<kestrel_vfs::Root>>,
    /// What each signal does.
    actions: SpinLock<[Action; signal::NSIG as usize]>,
    umask: AtomicU32,
    /// `personality`: which Linux the process asked to look like.
    personality: AtomicU32,
    /// `getrlimit` and the rest.
    limits: SpinLock<Limits>,
    /// System V shared memory attached: where, how long, which segment
    /// of which IPC namespace.
    shm: SpinLock<Vec<Attachment>>,
    /// System V semaphore changes to take back at exit (`SEM_UNDO`).
    sem_undo: SpinLock<Vec<Adjustment>>,
    /// `ITIMER_VIRTUAL`, `ITIMER_PROF` and where `RLIMIT_CPU` stands.
    cpu_timers: SpinLock<CpuTimers>,
    /// Asynchronous I/O contexts (`io_setup`).
    aio: crate::aio::Contexts,
}

/// The process's CPU-time timers: `ITIMER_VIRTUAL` (user time) and
/// `ITIMER_PROF` (all), each when (in that CPU time) and then how often;
/// and the CPU time at which `RLIMIT_CPU`'s next `SIGXCPU` goes.
#[derive(Clone, Copy, Default)]
struct CpuTimers {
    user: Option<(Duration, Duration)>,
    all: Option<(Duration, Duration)>,
    next_xcpu: Option<Duration>,
}

impl CpuTimers {
    fn armed(&self) -> bool {
        self.user.is_some() || self.all.is_some()
    }
}

/// A timer of CPU time `now` has reached: it goes off, and comes again
/// after its interval (past `now`), or is done.
fn fire(timer: &mut Option<(Duration, Duration)>, now: Duration) -> bool {
    let Some((at, every)) = *timer else {
        return false;
    };
    if now < at {
        return false;
    }
    *timer = (!every.is_zero()).then(|| {
        let mut next = at + every;
        if next <= now {
            next = now + every;
        }
        (next, every)
    });
    true
}

impl Drop for Group {
    /// The process's memory goes, and with it its attachments.
    fn drop(&mut self) {
        let now = wall_clock().as_secs();
        for (_, _, id, space) in self.shm.get_mut().iter() {
            space.detach(*id, 0, now);
        }
        for (space, id, pid) in self.sem_undo.get_mut().iter() {
            space.undo(*id, *pid);
        }
    }
}

impl Group {
    fn new(
        vfs: crate::namespace::VfsRef,
        memory: Arc<Mutex<Memory>>,
        files: Files,
        cwd: Arc<Location>,
        actions: [Action; signal::NSIG as usize],
        umask: u32,
    ) -> Arc<Group> {
        Arc::new(Group {
            vfs: SpinLock::new(vfs),
            memory: SpinLock::new(memory),
            files: FileTable::new(files),
            cwd: SpinLock::new(cwd),
            root: SpinLock::new(None),
            actions: SpinLock::new(actions),
            umask: AtomicU32::new(umask),
            personality: AtomicU32::new(0),
            limits: SpinLock::new(Limits::new(STACK_SIZE, crate::file::MAX_FILES as u64)),
            shm: SpinLock::new(Vec::new()),
            sem_undo: SpinLock::new(Vec::new()),
            cpu_timers: SpinLock::new(CpuTimers::default()),
            aio: crate::aio::Contexts::default(),
        })
    }

    /// The memory, for `futex`, whose keys are addresses in it.
    pub fn memory(&self) -> Arc<Mutex<Memory>> {
        self.memory.lock().clone()
    }
}

impl family::Inspect for Group {
    fn file(&self, fd: u64) -> Option<Arc<dyn File>> {
        self.files.lock().get(fd).ok()
    }

    fn limit(&self, resource: usize) -> Result<Limit> {
        self.limits.lock().get(resource)
    }

    fn set_limit(&self, resource: usize, new: Limit) -> Result<()> {
        self.limits
            .lock()
            .set(resource, new, true, crate::file::MAX_FILES as u64)?;
        if resource == limits::RLIMIT_NOFILE {
            self.files
                .lock()
                .set_limit(usize::try_from(new.soft).unwrap_or(usize::MAX));
        }
        Ok(())
    }

    fn files(&self) -> Vec<(usize, String)> {
        let files = self.files.lock().entries();
        // Neither lock is held while the files are described: a file
        // system may sleep to find a path.
        let vfs = self.vfs.lock().clone();
        files
            .into_iter()
            .map(|(fd, file)| (fd, file.describe(&vfs)))
            .collect()
    }

    fn peek(&self, address: u64) -> Result<u64> {
        let mut word = [0u8; 8];
        self.memory().lock().read(address, &mut word)?;
        Ok(u64::from_le_bytes(word))
    }

    fn poke(&self, address: u64, value: u64) -> Result<()> {
        // As a debugger writes code: what the program may only read too.
        self.memory().lock().fill(address, &value.to_le_bytes())
    }

    fn fd_info(&self, fd: usize) -> Option<String> {
        let (file, close_on_exec, nonblocking) = {
            let files = self.files.lock();
            let file = files.get(fd as u64).ok()?;
            (
                file,
                files.close_on_exec(fd as u64).unwrap_or(false),
                files.nonblocking(fd as u64),
            )
        };
        let metadata = file.metadata();
        let position = file.vfs().map_or(0, |open| open.position());
        let mut flags = file.access_mode();
        if close_on_exec {
            flags |= abi::O_CLOEXEC;
        }
        if nonblocking {
            flags |= abi::O_NONBLOCK;
        }
        Some(alloc::format!(
            "pos:\t{position}\nflags:\t0{flags:o}\nmnt_id:\t{}\nino:\t{}\n",
            metadata.device,
            metadata.inode
        ))
    }

    fn cwd(&self) -> String {
        let cwd = self.cwd.lock().clone();
        self.vfs
            .lock()
            .path_of(&cwd)
            .unwrap_or_else(|_| String::from("/"))
    }

    fn region_use(&self) -> alloc::collections::BTreeMap<u64, (u64, bool)> {
        self.memory().lock().usage()
    }

    fn memory_use(&self) -> (u64, u64) {
        let memory = self.memory();
        let memory = memory.lock();
        (memory.mapped(), memory.locked())
    }

    fn maps(&self) -> Vec<(u64, u64, [u8; 4])> {
        let regions = self.memory().lock().regions();
        regions
            .into_iter()
            .map(|(start, end, protection, shared)| {
                let kind = if shared { b's' } else { b'p' };
                let perms = match protection.0 {
                    None => [b'-', b'-', b'-', kind],
                    Some(perms) => [
                        if protection.1 { b'r' } else { b'-' },
                        if perms.write { b'w' } else { b'-' },
                        if perms.execute { b'x' } else { b'-' },
                        kind,
                    ],
                };
                (start, end, perms)
            })
            .collect()
    }
}

/// Let `/proc` see `group` and what `shared` runs.
fn publish(shared: &Shared, group: &Arc<Group>, path: &str, arguments: &[&[u8]]) {
    let inspect: Arc<dyn family::Inspect> = group.clone();
    shared.set_inspect(Arc::downgrade(&inspect));
    shared.set_command(family::Command {
        path: String::from(path),
        arguments: arguments.iter().map(|argument| argument.to_vec()).collect(),
    });
}

/// A thread of a process; a process starts as one.
pub struct Process {
    /// The tree of its mount namespace.
    vfs: crate::namespace::VfsRef,
    group: Arc<Group>,
    /// The group's memory, held here so that it is reached without the
    /// group's lock; `execve` replaces both.
    memory: Arc<Mutex<Memory>>,
    /// The address space, to run in without the memory's lock.
    vm: VmSpace,
    context: UserContext,
    shared: Arc<Shared>,
    thread: Arc<Thread>,
    clear_tid: u64,
    /// The contexts signal handlers interrupted, and the masks then, for
    /// `rt_sigreturn`.
    saved: Vec<(UserContext, u64)>,
    /// The mask to put back once `rt_sigsuspend`'s signal is delivered.
    restore_mask: Option<u64>,
    /// A call a signal interrupted, and how it may be restarted: its
    /// number and arguments.
    restart: Option<(Restart, u64, [u64; 6])>,
    /// `sigaltstack`: the alternate signal stack's base and size, and
    /// whether it is disarmed while a handler runs on it
    /// (`SS_AUTODISARM`).
    alt_stack: Option<(u64, u64, bool)>,
    /// A `vfork` child: what its parent waits on until it runs a new
    /// program or ends.
    vfork: Option<Arc<Vfork>>,
}

/// A parent waiting for its `vfork` child (`CLONE_VFORK`).
#[derive(Default)]
struct Vfork {
    done: core::sync::atomic::AtomicBool,
    queue: kestrel_sync::WaitQueue,
}

impl Vfork {
    fn release(&self) {
        self.done.store(true, Ordering::Release);
        self.queue.wake_all();
    }

    fn wait(&self) {
        self.queue
            .wait_until(|| self.done.load(Ordering::Acquire).then_some(()));
    }
}

/// How an interrupted call may be restarted, as Linux does it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Restart {
    /// After a handler with `SA_RESTART`, or when no handler runs
    /// (`ERESTARTSYS`): reads, writes, waits for children and futexes.
    Restartable,
    /// Only when no handler runs (`ERESTARTNOHAND`): `poll`, sleeps, and
    /// `pause` and `rt_sigsuspend`, which a handler always ends.
    WithoutHandler,
}

fn restart_kind(call: Call) -> Option<Restart> {
    use Call::*;
    match call {
        Read | Write | Readv | Writev | Preadv | Pwritev | Preadv2 | Pwritev2 | Pread64
        | Pwrite64 | Wait4 | Futex | Accept | Accept4 | Recvfrom | Sendto | Recvmsg | Sendmsg
        | Sendfile | Open | Openat | Ioctl | Fcntl => Some(Restart::Restartable),
        Poll | Ppoll | EpollWait | EpollPwait | Nanosleep | ClockNanosleep | Pause
        | RtSigsuspend => Some(Restart::WithoutHandler),
        _ => None,
    }
}

/// A program loaded into a new address space, ready to start.
struct Loaded {
    memory: Memory,
    context: UserContext,
    /// The user and group a set-user-ID or set-group-ID program runs as.
    set_ids: (Option<u32>, Option<u32>),
}

/// Read the whole file at `location`.
fn read_file(location: &Location, creds: &Credentials) -> Result<Vec<u8>> {
    let metadata = location.inode().metadata();
    if metadata.kind != FileType::Regular {
        return Err(Errno::EACCES);
    }
    creds.check(&metadata, kestrel_vfs::permission::EXECUTE)?;
    if metadata.size > MAX_EXECUTABLE {
        return Err(Errno::ENOMEM);
    }
    // Ask for the memory rather than assume it: a failed allocation must
    // be the program's ENOMEM, not the kernel's panic.
    let mut image = Vec::new();
    image
        .try_reserve_exact(metadata.size as usize)
        .map_err(|_| Errno::ENOMEM)?;
    image.resize(metadata.size as usize, 0);
    let mut read = 0;
    while read < image.len() {
        let got = location.inode().read_at(read as u64, &mut image[read..])?;
        if got == 0 {
            break;
        }
        read += got;
    }
    image.truncate(read);
    Ok(image)
}

/// Where an interpreter (a dynamic linker) is loaded: above where `mmap`
/// looks for space, in the gap below the stack. A program has to fit
/// below it.
const INTERPRETER_BASE: u64 = crate::memory::MMAP_TOP;

/// Map the segments of `parsed` (read from `image`) into `memory` and fill
/// them; the end of the highest page, where a program's heap starts.
fn map_segments(memory: &mut Memory, image: &[u8], parsed: &elf::Image) -> Result<u64> {
    // Pages of the segments, with what they allow; a page two segments
    // share allows what either does.
    let mut pages: alloc::collections::BTreeMap<u64, VmPerms> = alloc::collections::BTreeMap::new();
    for segment in &parsed.segments {
        let perms = VmPerms {
            write: segment.access.write,
            execute: segment.access.execute,
        };
        let end = segment
            .address
            .checked_add(segment.memory_size)
            .and_then(page_up)
            .ok_or(Errno::ENOEXEC)?;
        let mut page = page_down(segment.address);
        while page < end {
            let entry = pages.entry(page).or_insert(perms);
            entry.write |= perms.write;
            entry.execute |= perms.execute;
            page += 4096;
        }
    }
    let mut top = 0;
    for (&page, &perms) in &pages {
        memory.add(page, page + 4096, Protection::of(perms))?;
        top = top.max(page + 4096);
    }
    for segment in &parsed.segments {
        let start = segment.file_offset as usize;
        let bytes = &image[start..start + segment.file_size as usize];
        memory.fill(segment.address, bytes)?;
    }
    Ok(top)
}

/// The part of a signal frame's `ucontext` that the registers and the mask
/// take on either architecture.
const UCONTEXT_SIZE: usize = 1024;

/// Write `context`'s registers and the signal mask `mask` into `uc`, a
/// `ucontext` as Linux lays it out (x86-64: `uc_mcontext.gregs` at 40 in
/// the order of `<sys/ucontext.h>`, `uc_sigmask` at 296).
#[cfg(not(target_arch = "aarch64"))]
fn write_registers(context: &UserContext, uc: &mut [u8], mask: u64) {
    let registers = [
        context.r8,
        context.r9,
        context.r10,
        context.r11,
        context.r12,
        context.r13,
        context.r14,
        context.r15,
        context.rdi,
        context.rsi,
        context.rbp,
        context.rbx,
        context.rdx,
        context.rax,
        context.rcx,
        context.rsp,
        context.rip,
        context.rflags,
    ];
    for (index, value) in registers.iter().enumerate() {
        let at = 40 + index * 8;
        uc[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }
    // `oldmask`, after cs/gs/fs, err and trapno.
    uc[40 + 21 * 8..40 + 22 * 8].copy_from_slice(&mask.to_le_bytes());
    uc[296..304].copy_from_slice(&mask.to_le_bytes());
}

/// Take the registers and the mask back from `uc` (see
/// [`write_registers`]); the rest of `context` stays. The core checks the
/// registers before it runs them.
#[cfg(not(target_arch = "aarch64"))]
fn read_registers(context: &mut UserContext, uc: &[u8]) -> u64 {
    let word = |index: usize| {
        let at = 40 + index * 8;
        u64::from_le_bytes(uc[at..at + 8].try_into().expect("8 bytes"))
    };
    let registers = [
        &mut context.r8,
        &mut context.r9,
        &mut context.r10,
        &mut context.r11,
        &mut context.r12,
        &mut context.r13,
        &mut context.r14,
        &mut context.r15,
        &mut context.rdi,
        &mut context.rsi,
        &mut context.rbp,
        &mut context.rbx,
        &mut context.rdx,
        &mut context.rax,
        &mut context.rcx,
        &mut context.rsp,
        &mut context.rip,
        &mut context.rflags,
    ];
    for (index, register) in registers.into_iter().enumerate() {
        *register = word(index);
    }
    u64::from_le_bytes(uc[296..304].try_into().expect("8 bytes"))
}

/// AArch64: `uc_sigmask` at 40, `uc_mcontext` at 176 (fault address, x0
/// to x30, sp, pc, pstate; its reserved area, zero, ends with no records).
#[cfg(target_arch = "aarch64")]
fn write_registers(context: &UserContext, uc: &mut [u8], mask: u64) {
    uc[40..48].copy_from_slice(&mask.to_le_bytes());
    let values = context
        .x
        .iter()
        .copied()
        .chain([context.sp, context.pc, context.pstate]);
    for (index, value) in values.enumerate() {
        let at = 184 + index * 8;
        uc[at..at + 8].copy_from_slice(&value.to_le_bytes());
    }
}

#[cfg(target_arch = "aarch64")]
fn read_registers(context: &mut UserContext, uc: &[u8]) -> u64 {
    let word = |index: usize| {
        let at = 184 + index * 8;
        u64::from_le_bytes(uc[at..at + 8].try_into().expect("8 bytes"))
    };
    for (index, register) in context.x.iter_mut().enumerate() {
        *register = word(index);
    }
    context.sp = word(31);
    context.pc = word(32);
    context.pstate = word(33);
    u64::from_le_bytes(uc[40..48].try_into().expect("8 bytes"))
}

/// Load the program at `path` into a new address space: an ELF executable,
/// or a script whose `#!` line names its interpreter.
fn load(
    vfs: &Vfs,
    creds: &Credentials,
    cwd: &Arc<Location>,
    path: &str,
    arguments: &[&[u8]],
    environment: &[&[u8]],
    depth: usize,
) -> Result<Loaded> {
    let location = vfs.resolve_as(creds, cwd, path, true)?;
    load_found(
        vfs,
        creds,
        cwd,
        location,
        path,
        arguments,
        environment,
        depth,
    )
}

/// [`load`] of the file at `location`, already found; `path` is what the
/// program is called (what a script's interpreter is given).
#[allow(clippy::too_many_arguments)]
fn load_found(
    vfs: &Vfs,
    creds: &Credentials,
    cwd: &Arc<Location>,
    location: Arc<Location>,
    path: &str,
    arguments: &[&[u8]],
    environment: &[&[u8]],
    depth: usize,
) -> Result<Loaded> {
    let metadata = location.inode().metadata();
    // Nothing runs from a noexec mount.
    let mount = vfs.flags_of(metadata.device);
    if mount & kestrel_vfs::vfs::MOUNT_NO_EXEC != 0 {
        return Err(Errno::EACCES);
    }
    let image = read_file(&location, creds)?;
    if image.starts_with(b"#!") {
        if depth >= MAX_INTERPRETERS {
            return Err(Errno::ELOOP);
        }
        let end = image
            .iter()
            .position(|&byte| byte == b'\n')
            .unwrap_or(image.len())
            .min(256);
        let line = core::str::from_utf8(&image[2..end])
            .map_err(|_| Errno::ENOEXEC)?
            .trim();
        let (interpreter, argument) = match line.split_once([' ', '\t']) {
            Some((interpreter, argument)) => (interpreter, Some(argument.trim())),
            None => (line, None),
        };
        if interpreter.is_empty() {
            return Err(Errno::ENOEXEC);
        }
        // The interpreter, its argument, the script, then the arguments
        // after the script's own name.
        let mut list: Vec<&[u8]> = alloc::vec![interpreter.as_bytes()];
        list.extend(
            argument
                .filter(|argument| !argument.is_empty())
                .map(str::as_bytes),
        );
        list.push(path.as_bytes());
        list.extend(arguments.iter().skip(1));
        // A script's set-ID bits mean nothing, as on Linux.
        return load(vfs, creds, cwd, interpreter, &list, environment, depth + 1).map(|loaded| {
            Loaded {
                set_ids: (None, None),
                ..loaded
            }
        });
    }
    let parsed = elf::parse(&image, elf::MACHINE, INTERPRETER_BASE)?;

    let mut memory = Memory::new()?;
    memory.program = Some(crate::file::text::Running::new(location.inode())?);
    let top = map_segments(&mut memory, &image, &parsed)?;
    // A dynamically linked program: its interpreter runs first, from its
    // own place, and is told where the program is (`AT_ENTRY`, `AT_PHDR`)
    // and where it is itself (`AT_BASE`).
    let interpreter = match &parsed.interpreter {
        Some(path) => {
            let path = core::str::from_utf8(path).map_err(|_| Errno::ENOEXEC)?;
            let location = vfs.resolve_as(creds, cwd, path, true)?;
            if location.inode().metadata().kind != FileType::Regular {
                return Err(Errno::EACCES);
            }
            let image = read_file(&location, creds)?;
            let loaded = elf::parse_at(
                &image,
                elf::MACHINE,
                STACK_TOP - STACK_SIZE,
                INTERPRETER_BASE,
            )
            .map_err(|_| Errno::ELIBBAD)?;
            // Its own interpreter, if it names one, is not loaded.
            map_segments(&mut memory, &image, &loaded)?;
            Some(loaded)
        }
        None => None,
    };
    memory.set_brk_start(top);
    memory.add(
        STACK_TOP - STACK_SIZE,
        STACK_TOP,
        Protection::of(VmPerms::READ_WRITE),
    )?;
    memory.add(
        TRAMPOLINE,
        TRAMPOLINE + 4096,
        Protection::of(VmPerms::READ_EXECUTE),
    )?;
    memory.fill(TRAMPOLINE, TRAMPOLINE_CODE)?;

    let auxiliary = [
        (stack::AT_PHDR, parsed.headers),
        (stack::AT_PHENT, u64::from(parsed.header_size)),
        (stack::AT_PHNUM, u64::from(parsed.header_count)),
        (stack::AT_PAGESZ, 4096),
        (
            stack::AT_BASE,
            interpreter.as_ref().map_or(0, |loaded| loaded.bias),
        ),
        (stack::AT_FLAGS, 0),
        (stack::AT_ENTRY, parsed.entry),
        (stack::AT_UID, 0),
        (stack::AT_EUID, 0),
        (stack::AT_GID, 0),
        (stack::AT_EGID, 0),
        (stack::AT_HWCAP, 0),
        (stack::AT_HWCAP2, kestrel_core::arch::user::hwcap2()),
        (stack::AT_CLKTCK, 100),
        (stack::AT_SECURE, 0),
    ];
    let mut random = [0; 16];
    random_bytes(&mut random);
    let start = Start {
        arguments,
        environment,
        auxiliary: &auxiliary,
        platform: abi::MACHINE_NAME.as_bytes(),
        random,
        path: path.as_bytes(),
    };
    let (stack_image, pointer) = stack::build(STACK_TOP, &start)?;
    memory.write(pointer, &stack_image)?;

    let mut context = UserContext::new();
    context.set_pc(
        interpreter
            .as_ref()
            .map_or(parsed.entry, |loaded| loaded.entry),
    );
    context.set_stack_pointer(pointer);
    use kestrel_vfs::permission::{SET_GID, SET_UID};
    // Set-ID bits mean nothing on a nosuid mount.
    let honoured = mount & kestrel_vfs::vfs::MOUNT_NO_SUID == 0;
    let set_ids = (
        (honoured && metadata.permissions & SET_UID != 0).then_some(metadata.uid),
        // Set-group-ID without group execute is mandatory locking, not
        // an identity, as on Linux.
        (honoured && metadata.permissions & SET_GID != 0 && metadata.permissions & 0o010 != 0)
            .then_some(metadata.gid),
    );
    Ok(Loaded {
        memory,
        context,
        set_ids,
    })
}

fn errno_result(result: Result<u64>) -> u64 {
    match result {
        Ok(value) => value,
        Err(errno) => (-i64::from(errno.0)) as u64,
    }
}

impl Process {
    /// Load the program `program.path` (resolved from `cwd`) into a new
    /// process, ready to run. It has no parent: nobody waits for it.
    pub fn start(vfs: &'static Vfs, cwd: Arc<Location>, program: Program<'_>) -> Result<Process> {
        Process::start_in(vfs, None, cwd, program)
    }

    /// [`start`](Process::start), with `root` as the process's root
    /// directory, as if it had called `chroot` (where Linux's boot puts
    /// the root file system it mounted on `/root`).
    pub fn start_in(
        vfs: &'static Vfs,
        root: Option<Arc<Location>>,
        cwd: Arc<Location>,
        program: Program<'_>,
    ) -> Result<Process> {
        let first_tree = crate::namespace::started_in(vfs);
        let creds = Credentials {
            root: root.clone().map(kestrel_vfs::Root),
            ..kestrel_vfs::permission::ROOT
        };
        let loaded = load(
            vfs,
            &creds,
            &cwd,
            program.path,
            program.arguments,
            program.environment,
            0,
        )?;
        let shared = Shared::new_root();
        if !first_tree {
            let mut set = shared.namespaces();
            set.mount = crate::namespace::Namespace::new_mount(vfs);
            shared.set_namespaces(set);
        }
        let vfs = shared.namespaces().mount.vfs();
        let thread = shared.new_thread(0);
        let vm = loaded.memory.vm.clone();
        let actions = [Action::default(); signal::NSIG as usize];
        let memory = Arc::new(Mutex::new(loaded.memory));
        let group = Group::new(
            vfs.clone(),
            memory.clone(),
            program.files,
            cwd,
            actions,
            0o022,
        );
        *group.root.lock() = root.map(kestrel_vfs::Root);
        publish(&shared, &group, program.path, program.arguments);
        Ok(Process {
            vfs,
            group,
            memory,
            vm,
            context: loaded.context,
            shared,
            thread,
            clear_tid: 0,
            saved: Vec::new(),
            restore_mask: None,
            restart: None,
            alt_stack: None,
            vfork: None,
        })
    }

    fn memory(&self) -> MutexGuard<'_, Memory> {
        self.memory.lock()
    }

    fn files(&self) -> FilesGuard<'_> {
        self.group.files.lock()
    }

    fn cwd(&self) -> Arc<Location> {
        self.group.cwd.lock().clone()
    }

    fn umask(&self) -> u32 {
        self.group.umask.load(Ordering::Relaxed)
    }

    /// Update the signals the process ignores, after its actions changed.
    fn actions_changed(&self) {
        let (ignored, child) = {
            let actions = self.group.actions.lock();
            (
                signal::ignored(&*actions),
                actions[usize::from(signal::SIGCHLD - 1)],
            )
        };
        self.shared.set_ignored(ignored);
        self.shared.set_child_action(
            child.flags & signal::SA_NOCLDSTOP == 0,
            child.handler == SIG_IGN || child.flags & signal::SA_NOCLDWAIT != 0,
        );
    }

    /// The process identifier.
    pub fn pid(&self) -> u32 {
        self.shared.pid
    }

    /// Run the program until it exits or is killed.
    ///
    /// The thread is consumed: what it holds is dropped before anyone
    /// hears it ended. As on Linux, a parent woken by `wait4` finds the
    /// child's memory freed and its descriptors closed.
    /// [`run`](Process::run) on a task of its own, started by the
    /// scheduling policy as every other thread is (so that its nice value
    /// and CPU affinity apply), and wait for it: for the first program,
    /// which the kernel starts from a task of its own.
    pub fn run_as_task(self) -> Exit {
        let exit = Arc::new(SpinLock::new(None));
        let result = exit.clone();
        let Some(task) = kestrel_sched::spawn("linux process", move || {
            let ended = self.run();
            *result.lock() = Some(ended);
        }) else {
            return Exit::Signal(signal::SIGKILL);
        };
        task.join();
        let ended = exit.lock().take();
        ended.unwrap_or(Exit::Signal(signal::SIGKILL))
    }

    pub fn run(mut self) -> Exit {
        let exit = self.run_thread();
        if let Some(vfork) = self.vfork.take() {
            vfork.release();
        }
        // How large it was, for its parent's RUSAGE_CHILDREN.
        let resident = self.memory().present_pages().len() as u64 * 4096;
        self.shared.note_resident(resident);
        let shared = self.shared.clone();
        let thread = self.thread.clone();
        let group = Arc::downgrade(&self.group);
        drop(self);
        if shared.thread_exited(&thread) == 0 {
            // The other threads dropped their part before saying they
            // ended; nothing should hold the group now.
            while group.strong_count() > 0 {
                kestrel_sched::sleep(Duration::from_millis(1));
            }
            locks::release(locks::Owner::Process(shared.pid), None);
            crate::posixtimer::delete_all(shared.pid);
            // A PID namespace ends with its first process: the others in it
            // (and below) are killed, as on Linux.
            let namespace = shared.namespaces().pid;
            if namespace.parent.is_some() && namespace.local_pid(shared.pid) == Some(1) {
                for process in family::all() {
                    if process.pid != shared.pid && namespace.local_pid(process.pid).is_some() {
                        process.send(signal::SIGKILL);
                    }
                }
            }
            shared.exit(exit);
        }
        exit
    }

    fn run_thread(&mut self) -> Exit {
        self.thread.attach();
        let exit = loop {
            if let Some(exit) = self.deliver_signals() {
                break exit;
            }
            let before = kestrel_core::task::Task::current().cpu_time();
            let reason = self.context.execute(&self.vm);
            let ran = kestrel_core::task::Task::current()
                .cpu_time()
                .saturating_sub(before);
            self.thread.add_user_time(ran);
            self.cpu_time_passed();
            match reason {
                ReturnReason::Syscall => {
                    if let Some(exit) = self.system_call() {
                        break exit;
                    }
                }
                ReturnReason::Interrupted => {}
                reason => {
                    if let Some(address) = reason.memory_fault()
                        && self.memory().fault(address as u64, reason.fault_access())
                    {
                        continue;
                    }
                    // A handler for the fault's signal that it does not
                    // block runs, with where it happened; otherwise the
                    // fault ends the whole process (Linux forces it even
                    // when the signal is blocked or ignored).
                    let number = signal_for(reason);
                    let action = self.group.actions.lock()[usize::from(number - 1)];
                    let blocked = self.thread.blocked() & signal::bit(number) != 0;
                    if !matches!(action.handler, SIG_DFL | SIG_IGN) && !blocked {
                        let address = reason.memory_fault().unwrap_or(self.context.pc() as usize);
                        let code = if number != SIGSEGV {
                            0
                        } else if self.memory().is_mapped(address as u64) {
                            SEGV_ACCERR
                        } else {
                            SEGV_MAPERR
                        };
                        let info = signal::SigInfo {
                            code,
                            address: Some(address as u64),
                            ..signal::SigInfo::kernel(number)
                        };
                        if self.push_frame(info, action).is_ok() {
                            continue;
                        }
                    }
                    // Say where, as Linux logs segfaults.
                    let exit = self.killed_by(number);
                    kestrel_core::warn!(
                        "linux: thread {} of process {} killed by signal {} at {:#x}: {:?}",
                        self.thread.tid,
                        self.shared.pid,
                        number,
                        self.context.pc(),
                        reason
                    );
                    self.shared.exit_group(exit);
                    break exit;
                }
            }
        };
        // The robust futexes it held are marked as left by a dead owner,
        // and one waiter of each is woken: also when the whole process
        // ends, since waiters may be in other processes.
        self.release_robust_futexes();
        // `CLONE_CHILD_CLEARTID`: the thread's identifier word becomes 0,
        // and whoever waits on it (`pthread_join`) is woken.
        if self.clear_tid != 0 && self.shared.group_exit().is_none() {
            let _ = self.memory().write(self.clear_tid, &0u32.to_le_bytes());
            futex::wake(&self.group, self.clear_tid, 1, u32::MAX);
        }
        // The CPU lets go of the address space, so that it goes with the
        // process.
        vm::leave_user_space();
        self.shared.group_exit().unwrap_or(exit)
    }

    /// Deliver the signals that are pending and not blocked: run their
    /// default action, or set the program up to run its handler. Returns
    /// how the process ends if one ends it.
    fn deliver_signals(&mut self) -> Option<Exit> {
        // Most returns to the program have nothing to do here: found out
        // without a lock.
        if self.restart.is_none()
            && self.restore_mask.is_none()
            && !self.thread.has_work(&self.shared)
        {
            return None;
        }
        if let Some(exit) = self.shared.group_exit() {
            return Some(exit);
        }
        if self.thread.doomed() {
            return Some(Exit::Code(0));
        }
        // Another thread took a stop signal: this one stops too.
        if self.shared.is_stopped() {
            self.shared.wait_while_stopped(&self.thread);
            if let Some(exit) = self.shared.group_exit() {
                return Some(exit);
            }
        }
        let mut restart = self.restart.take();
        while let Some(mut info) = self.thread.take_signal() {
            // A traced process stops for its tracer first, which says what
            // is delivered then: this signal, another, or none.
            if info.number != signal::SIGKILL && self.shared.tracer().is_some() {
                match self.shared.ptrace_stop(&self.thread, info) {
                    _ if self.shared.group_exit().is_some() => {
                        return self.shared.group_exit();
                    }
                    None => continue,
                    Some(number) if number == info.number => {}
                    Some(number) => info = signal::SigInfo::kernel(number),
                }
            }
            let number = info.number;
            let action = self.group.actions.lock()[usize::from(number - 1)];
            match action.handler {
                SIG_IGN => continue,
                SIG_DFL => match signal::default_action(number) {
                    signal::Default::Terminate => {
                        let exit = Exit::Signal(number);
                        self.shared.exit_group(exit);
                        return Some(exit);
                    }
                    signal::Default::Core => {
                        let exit = self.killed_by(number);
                        self.shared.exit_group(exit);
                        return Some(exit);
                    }
                    signal::Default::Stop => {
                        // Until SIGCONT; then the signals that came
                        // meanwhile (SIGKILL among them) are looked at.
                        self.shared.stop(number);
                        self.shared.wait_while_stopped(&self.thread);
                        if let Some(exit) = self.shared.group_exit() {
                            return Some(exit);
                        }
                        continue;
                    }
                    _ => continue,
                },
                _ => {
                    // A handler runs: the interrupted call starts again
                    // after it only if both allow it.
                    if let Some((kind, call, arguments)) = restart.take()
                        && kind == Restart::Restartable
                        && action.flags & SA_RESTART != 0
                    {
                        self.rewind(call, arguments);
                    }
                    if self.push_frame(info, action).is_err() {
                        return Some(Exit::Signal(SIGSEGV));
                    }
                    break;
                }
            }
        }
        // No handler ran: the call goes on as if never interrupted.
        if let Some((_, call, arguments)) = restart {
            self.rewind(call, arguments);
        }
        if let Some(mask) = self.restore_mask.take() {
            self.thread.set_blocked(mask);
        }
        None
    }

    /// Make the program call `action`'s handler for signal `number`, on its
    /// stack, returning to its restorer (or the trampoline), which calls
    /// `rt_sigreturn`. A fault's `siginfo` says what and where (`si_code`,
    /// `si_addr`).
    fn push_frame(&mut self, info: signal::SigInfo, action: Action) -> Result<()> {
        let number = info.number;
        let mask = self
            .restore_mask
            .take()
            .unwrap_or_else(|| self.thread.blocked());
        // On the alternate stack if the handler asks for it and the thread
        // is not on it already; else below the red zone of the stack it
        // runs on.
        let sp = self.context.stack_pointer();
        let on_alternate = self.on_alt_stack(sp);
        let top = match self.alt_stack {
            Some((base, size, disarm)) if action.flags & SA_ONSTACK != 0 && !on_alternate => {
                if disarm {
                    self.alt_stack = None;
                }
                base + size
            }
            _ => sp,
        };
        // siginfo (128 bytes), then the ucontext.
        let base = top.checked_sub(128 + 1152).ok_or(Errno::EFAULT)? & !15;
        let mut frame = alloc::vec![0u8; 1152];
        let shown = crate::namespace::info_seen_in(info, &self.shared.namespaces());
        frame[..128].copy_from_slice(&shown.to_bytes());
        // ucontext: uc_stack (what the alternate stack is), uc_mcontext (the
        // registers of the interrupted code) and uc_sigmask (its mask),
        // where each architecture has them. `rt_sigreturn` takes the
        // registers and the mask back from there: a handler may change
        // them (C libraries do, to cancel a thread).
        let uc = 128;
        write_registers(&self.context, &mut frame[uc..], mask);
        if let Some((stack, size, _)) = self.alt_stack {
            frame[uc + 16..uc + 24].copy_from_slice(&stack.to_le_bytes());
            let flags: i32 = if on_alternate { 1 } else { 0 };
            frame[uc + 24..uc + 28].copy_from_slice(&flags.to_le_bytes());
            frame[uc + 32..uc + 40].copy_from_slice(&size.to_le_bytes());
        } else {
            // SS_DISABLE.
            frame[uc + 24..uc + 28].copy_from_slice(&2i32.to_le_bytes());
        }
        self.memory().write(base, &frame)?;
        let restorer = if action.flags & SA_RESTORER != 0 {
            action.restorer
        } else {
            TRAMPOLINE
        };
        let saved = self.context.clone();
        #[cfg(not(target_arch = "aarch64"))]
        {
            // As after a call: the return address on top, the stack 16-byte
            // aligned above it.
            let top = base - 8;
            self.memory().write(top, &restorer.to_le_bytes())?;
            self.context.set_stack_pointer(top);
        }
        #[cfg(target_arch = "aarch64")]
        {
            self.context.x[30] = restorer;
            self.context.set_stack_pointer(base);
        }
        self.context
            .set_syscall_arguments([u64::from(number), base, base + 128, 0, 0, 0]);
        self.context.set_pc(action.handler);
        if self.saved.len() == MAX_SAVED {
            self.saved.remove(0);
        }
        self.saved.push((saved, mask));
        let mut blocked = mask | action.mask;
        if action.flags & SA_NODEFER == 0 {
            blocked |= signal::bit(number);
        }
        self.thread.set_blocked(blocked);
        // SA_RESETHAND: the default action comes back; the flags stay, as
        // on Linux.
        if action.flags & SA_RESETHAND != 0 {
            self.group.actions.lock()[usize::from(number - 1)].handler = SIG_DFL;
            self.actions_changed();
        }
        Ok(())
    }

    /// Whether `sp` is on the alternate signal stack.
    fn on_alt_stack(&self, sp: u64) -> bool {
        self.alt_stack
            .is_some_and(|(base, size, _)| sp > base && sp <= base + size)
    }

    /// `sigaltstack`: report the alternate stack to `old`, then set it from
    /// `new` (a `stack_t`: base, flags, size). Not while running on it
    /// (`EPERM`); smaller than `MINSIGSTKSZ` is `ENOMEM`.
    fn sigaltstack(&mut self, new: u64, old: u64) -> Result<u64> {
        const SS_ONSTACK: i32 = 1;
        const SS_DISABLE: i32 = 2;
        const SS_AUTODISARM: i32 = 1 << 31;
        #[cfg(not(target_arch = "aarch64"))]
        const MINSIGSTKSZ: u64 = 2048;
        #[cfg(target_arch = "aarch64")]
        const MINSIGSTKSZ: u64 = 5120;
        let wanted = if new != 0 {
            let mut bytes = [0u8; 24];
            self.memory().read(new, &mut bytes)?;
            Some((
                u64::from_le_bytes(bytes[..8].try_into().expect("8 bytes")),
                i32::from_le_bytes(bytes[8..12].try_into().expect("4 bytes")),
                u64::from_le_bytes(bytes[16..].try_into().expect("8 bytes")),
            ))
        } else {
            None
        };
        let on = self.on_alt_stack(self.context.stack_pointer());
        if old != 0 {
            let mut bytes = [0u8; 24];
            match self.alt_stack {
                Some((base, size, disarm)) => {
                    bytes[..8].copy_from_slice(&base.to_le_bytes());
                    let flags =
                        if on { SS_ONSTACK } else { 0 } | if disarm { SS_AUTODISARM } else { 0 };
                    bytes[8..12].copy_from_slice(&flags.to_le_bytes());
                    bytes[16..].copy_from_slice(&size.to_le_bytes());
                }
                None => bytes[8..12].copy_from_slice(&SS_DISABLE.to_le_bytes()),
            }
            self.memory().write(old, &bytes)?;
        }
        if let Some((base, flags, size)) = wanted {
            if on {
                return Err(Errno::EPERM);
            }
            match flags & !SS_AUTODISARM {
                SS_DISABLE => self.alt_stack = None,
                0 | SS_ONSTACK => {
                    if size < MINSIGSTKSZ {
                        return Err(Errno::ENOMEM);
                    }
                    self.alt_stack = Some((base, size, flags & SS_AUTODISARM != 0));
                }
                _ => return Err(Errno::EINVAL),
            }
        }
        Ok(0)
    }

    /// Wait until a signal is pending: for `pause` and `rt_sigsuspend`.
    fn wait_for_signal(&self) {
        while !self.thread.interrupted() {
            kestrel_core::task::park();
        }
    }

    /// A copy of this process, as `fork` makes it: the same memory, files,
    /// working directory and signal actions; it returns 0 from the call.
    fn fork(
        &mut self,
        flags: u64,
        stack: u64,
        parent_tid: u64,
        child_tid: u64,
        tls: u64,
    ) -> Result<u64> {
        const CLONE_VM: u64 = 0x0000_0100;
        const CLONE_SIGHAND: u64 = 0x0000_0800;
        const CLONE_THREAD: u64 = 0x0001_0000;
        const CLONE_SETTLS: u64 = 0x0008_0000;
        const CLONE_PARENT_SETTID: u64 = 0x0010_0000;
        const CLONE_CHILD_CLEARTID: u64 = 0x0020_0000;
        const CLONE_CHILD_SETTID: u64 = 0x0100_0000;
        const CLONE_PARENT: u64 = 0x0000_8000;
        const CLONE_VFORK: u64 = 0x0000_4000;
        const CLONE_FS: u64 = 0x0000_0200;
        const CLONE_NEWNS: u64 = 0x0002_0000;
        let thread = flags & CLONE_THREAD != 0;
        // A thread shares signal actions, and signal actions are shared
        // only with memory, as Linux requires; a new mount namespace
        // cannot share the file system context.
        if (thread && flags & CLONE_SIGHAND == 0)
            || (flags & CLONE_SIGHAND != 0 && flags & CLONE_VM == 0)
            || flags & (CLONE_FS | CLONE_NEWNS) == CLONE_FS | CLONE_NEWNS
        {
            return Err(Errno::EINVAL);
        }
        // New namespaces for a new process: privileged (CAP_SYS_ADMIN),
        // never for a thread, and only of the kinds kept apart.
        let new_namespaces = flags & crate::namespace::all_flags();
        let namespaces = if new_namespaces != 0 {
            const CLONE_NEWUSER: u64 = 0x1000_0000;
            if thread {
                return Err(Errno::EINVAL);
            }
            if self.shared.ids().euid != 0 && new_namespaces & !CLONE_NEWUSER != 0 {
                return Err(Errno::EPERM);
            }
            // Made as unshare makes them, then the child's view: a new
            // PID or time namespace is the child's own.
            let mut set = self.shared.namespaces();
            set.unshare(new_namespaces, self.shared.ids().euid)?;
            Some(set.for_child())
        } else {
            None
        };
        let mut context = self.context.clone();
        context.set_syscall_result(0);
        if stack != 0 {
            context.set_stack_pointer(stack);
        }
        if flags & CLONE_SETTLS != 0 {
            #[cfg(not(target_arch = "aarch64"))]
            {
                context.fs_base = tls;
            }
            #[cfg(target_arch = "aarch64")]
            {
                context.tpidr = tls;
            }
        }
        // The new thread's or process's id goes to the caller's memory
        // first (CLONE_PARENT_SETTID), so that a child with the memory
        // as it is now sees it too.
        let id = family::new_tid();
        // Numbered in its PID namespace and every one above: a thread in
        // the caller's, a process in the one the caller's children go to
        // (or the new one).
        let child_namespace = if thread {
            self.pid_namespace()
        } else {
            namespaces.as_ref().map_or_else(
                || self.shared.namespaces().pid_for_children,
                |set| set.pid.clone(),
            )
        };
        child_namespace.add_pid(id);
        if flags & CLONE_PARENT_SETTID != 0 {
            self.memory()
                .write(parent_tid, &self.local_id(id).to_le_bytes())?;
        }
        // Without CLONE_THREAD (fork, vfork, posix_spawn's CLONE_VM |
        // CLONE_VFORK): a new process with a copy of everything.
        let (group, shared, vm) = if thread {
            (self.group.clone(), self.shared.clone(), self.vm.clone())
        } else {
            // CLONE_VM: the very memory, else a copy-on-write copy.
            let (memory, vm) = if flags & CLONE_VM != 0 {
                (self.memory.clone(), self.vm.clone())
            } else {
                let copy = self.memory().duplicate()?;
                let vm = copy.vm.clone();
                (Arc::new(Mutex::new(copy)), vm)
            };
            let files = self.files().clone();
            let actions = *self.group.actions.lock();
            let tree = namespaces
                .as_ref()
                .map_or_else(|| self.vfs.clone(), |set| set.mount.vfs());
            let group = Group::new(tree, memory, files, self.cwd(), actions, self.umask());
            // The child has the same root.
            let root = self.group.root.lock().clone();
            *group.root.lock() = root;
            group.personality.store(
                self.group.personality.load(Ordering::Relaxed),
                Ordering::Relaxed,
            );
            // Bound first: both locks are of one class.
            let limits = self.group.limits.lock().clone();
            *group.limits.lock() = limits;
            // The child has the parent's shared memory attached too.
            let shm = self.group.shm.lock().clone();
            for (_, _, id, space) in &shm {
                space.attached_again(*id);
            }
            *group.shm.lock() = shm;
            // CLONE_PARENT: a sibling, the caller's parent's child.
            let parent = if flags & CLONE_PARENT != 0 {
                family::find(self.shared.parent_pid()).unwrap_or_else(|| self.shared.clone())
            } else {
                self.shared.clone()
            };
            let shared = Shared::new_child_with_id(&parent, id);
            // Its namespaces are the caller's (also with CLONE_PARENT),
            // new ones where asked for.
            shared.set_namespaces(
                namespaces
                    .clone()
                    .unwrap_or_else(|| self.shared.namespaces().for_child()),
            );
            // The signal the parent gets when it ends: clone's low byte.
            shared
                .exit_signal
                .store((flags & 0xFF) as u8, Ordering::Relaxed);
            shared.set_ignored(signal::ignored(&actions));
            let inspect: Arc<dyn family::Inspect> = group.clone();
            shared.set_inspect(Arc::downgrade(&inspect));
            shared.set_command(self.shared.command());
            (group, shared, vm)
        };
        let child_thread = shared.new_thread_with_id(self.thread.blocked(), id);
        // As nice as the thread that made it.
        child_thread.set_nice(self.thread.nice());
        let id = u64::from(child_thread.tid);
        let tree = group.vfs.lock().clone();
        let memory = group.memory();
        let child = Process {
            vfs: tree,
            group,
            memory,
            vm,
            context,
            shared: shared.clone(),
            thread: child_thread.clone(),
            clear_tid: if flags & CLONE_CHILD_CLEARTID != 0 {
                child_tid
            } else {
                0
            },
            saved: Vec::new(),
            restore_mask: None,
            restart: None,
            // A child process has its parent's alternate stack; a thread
            // (sharing memory) none, as on Linux.
            alt_stack: if flags & CLONE_VM == 0 {
                self.alt_stack
            } else {
                None
            },
            vfork: (flags & CLONE_VFORK != 0).then(|| Arc::new(Vfork::default())),
        };
        let vfork = child.vfork.clone();
        if flags & CLONE_CHILD_SETTID != 0 {
            // As the child sees itself.
            let own = child_namespace.local_pid(id as u32).unwrap_or(0);
            child.memory().write(child_tid, &own.to_le_bytes())?;
        }
        let spawned = kestrel_sched::spawn_like(
            if thread {
                "linux thread"
            } else {
                "linux process"
            },
            // It runs where its parent may, weighed as its parent is.
            &kestrel_core::task::Task::current(),
            move || {
                child.run();
            },
        );
        if spawned.is_none() {
            if shared.thread_exited(&child_thread) == 0 {
                shared.exit(Exit::Signal(signal::SIGKILL));
            }
            return Err(Errno::EAGAIN);
        }
        // CLONE_VFORK: the parent goes on once the child runs a new
        // program or ends.
        if let Some(vfork) = vfork {
            vfork.wait();
        }
        Ok(u64::from(self.local_id(id as u32)))
    }

    /// `clone3`: `clone` with its arguments in a `struct clone_args`
    /// (flags, pidfd, child_tid, parent_tid, exit_signal, stack,
    /// stack_size, tls, set_tid, set_tid_size, cgroup) of `size` bytes.
    fn clone3(&mut self, arguments: u64, size: u64) -> Result<u64> {
        const VERSION_0: usize = 64;
        const CLONE_PIDFD: u64 = 0x1000;
        const CLONE_THREAD: u64 = 0x0001_0000;
        const CLONE_PARENT: u64 = 0x0000_8000;
        let size = size as usize;
        if size < VERSION_0 {
            return Err(Errno::EINVAL);
        }
        if size > 4096 {
            return Err(Errno::E2BIG);
        }
        let mut raw = alloc::vec![0u8; size];
        self.memory().read(arguments, &mut raw)?;
        // A newer structure than this one knows: fine while what it adds
        // is zero.
        if raw.len() > 88 && raw[88..].iter().any(|&byte| byte != 0) {
            return Err(Errno::E2BIG);
        }
        raw.resize(raw.len().max(88), 0);
        let word = |index: usize| {
            u64::from_le_bytes(raw[index * 8..index * 8 + 8].try_into().expect("8 bytes"))
        };
        let (flags, child_tid, parent_tid, exit_signal) = (word(0), word(2), word(3), word(4));
        let (stack, stack_size, tls, set_tid_size) = (word(5), word(6), word(7), word(9));
        // The exit signal has a field of its own here, not the low byte of
        // the flags; a thread or a sibling has none.
        if flags & 0xFF != 0
            || exit_signal > 64
            || (exit_signal != 0 && flags & (CLONE_THREAD | CLONE_PARENT) != 0)
            || (stack == 0) != (stack_size == 0)
        {
            return Err(Errno::EINVAL);
        }
        // Choosing the child's id is not supported; a pidfd for a thread
        // is Linux's PIDFD_THREAD, not here.
        if set_tid_size != 0 || (flags & CLONE_PIDFD != 0 && flags & CLONE_THREAD != 0) {
            return Err(Errno::EINVAL);
        }
        // CLONE_PIDFD: where the pidfd goes has to be writable before there
        // is a child, as on Linux.
        let pidfd_at = word(1);
        if flags & CLONE_PIDFD != 0 {
            self.memory().write(pidfd_at, &0i32.to_le_bytes())?;
        }
        let top = if stack == 0 {
            0
        } else {
            stack.checked_add(stack_size).ok_or(Errno::EINVAL)?
        };
        let child = self.fork(
            (flags & !CLONE_PIDFD) | exit_signal,
            top,
            parent_tid,
            child_tid,
            tls,
        )?;
        if flags & CLONE_PIDFD != 0 {
            let fd = match family::find(child as u32) {
                Some(process) => {
                    let pidfd = Arc::new(crate::pidfd::PidFd { process });
                    self.add_file(pidfd, abi::O_CLOEXEC)?
                }
                None => return Ok(child),
            };
            self.memory().write(pidfd_at, &(fd as i32).to_le_bytes())?;
        }
        Ok(child)
    }

    /// `pidfd_open`: a descriptor for process `pid` (not one of its other
    /// threads), close-on-exec, non-blocking with `PIDFD_NONBLOCK`.
    fn pidfd_open(&mut self, pid: u64, flags: u64) -> Result<u64> {
        if flags & !abi::O_NONBLOCK != 0 || pid as i32 <= 0 {
            return Err(Errno::EINVAL);
        }
        let process = self.find_local(pid as u32).ok_or_else(|| {
            if self.find_thread_local(pid as u32).is_some() {
                Errno::EINVAL
            } else {
                Errno::ESRCH
            }
        })?;
        let pidfd = Arc::new(crate::pidfd::PidFd { process });
        self.add_file(pidfd, abi::O_CLOEXEC | (flags & abi::O_NONBLOCK))
    }

    /// The process the pidfd at `fd` stands for (`EBADF` if it is not one).
    fn pidfd_process(&self, fd: u64) -> Result<Arc<Shared>> {
        let file = self.files().get(fd)?;
        let pidfd = file.pidfd().ok_or(Errno::EBADF)?;
        Ok(pidfd.process.clone())
    }

    /// [`pidfd_process`](Process::pidfd_process), where a `/proc/<pid>`
    /// directory counts as a pidfd too, as `pidfd_send_signal` has it
    /// (`ESRCH` once its process has ended).
    fn signal_target(&self, fd: u64) -> Result<Arc<Shared>> {
        let file = self.files().get(fd)?;
        if let Some(pidfd) = file.pidfd() {
            return Ok(pidfd.process.clone());
        }
        let open = file.vfs().ok_or(Errno::EBADF)?;
        let inode = open.inode();
        let proc = inode
            .as_any()
            .downcast_ref::<crate::procfs::ProcInode>()
            .ok_or(Errno::EBADF)?;
        if proc.kind() != FileType::Directory {
            return Err(Errno::EBADF);
        }
        proc.process().ok_or(Errno::ESRCH)
    }

    /// `pidfd_send_signal`: as `kill` to the pidfd's process, with the
    /// `siginfo` at `info` if there is one (as `rt_sigqueueinfo` takes it).
    fn pidfd_send_signal(&mut self, fd: u64, number: u64, info: u64, flags: u64) -> Result<u64> {
        if flags != 0 {
            return Err(Errno::EINVAL);
        }
        let target = self.signal_target(fd)?;
        if number > u64::from(signal::NSIG) {
            return Err(Errno::EINVAL);
        }
        if target.is_zombie() {
            return Err(Errno::ESRCH);
        }
        let me = self.shared.ids();
        if !me.may_signal(&target.ids()) {
            return Err(Errno::EPERM);
        }
        if number == 0 {
            return Ok(0);
        }
        let info = if info == 0 {
            signal::SigInfo::from_process(number as u8, signal::SI_USER, self.shared.pid, me.ruid)
        } else {
            let mut bytes = [0u8; 128];
            self.memory().read(info, &mut bytes)?;
            let signo = i32::from_le_bytes(bytes[..4].try_into().expect("4 bytes"));
            if signo != number as i32 {
                return Err(Errno::EINVAL);
            }
            let info = signal::SigInfo::from_bytes(number as u8, &bytes);
            // Only the kernel and a process itself may claim a code of
            // kill or tkill.
            if (info.code >= 0 || info.code == signal::SI_TKILL) && target.pid != self.shared.pid {
                return Err(Errno::EPERM);
            }
            info
        };
        if target.send_info(info) {
            Ok(0)
        } else {
            Err(Errno::EAGAIN)
        }
    }

    /// `pidfd_getfd`: a copy of the pidfd's process's descriptor `target`,
    /// close-on-exec, for a caller that may trace it (same user, or
    /// privileged).
    fn pidfd_getfd(&mut self, fd: u64, target: u64, flags: u64) -> Result<u64> {
        if flags != 0 {
            return Err(Errno::EINVAL);
        }
        let process = self.pidfd_process(fd)?;
        let (mine, theirs) = (self.shared.ids(), process.ids());
        if mine.euid != 0 && (mine.euid != theirs.ruid || mine.euid != theirs.euid) {
            return Err(Errno::EPERM);
        }
        if process.is_zombie() {
            return Err(Errno::ESRCH);
        }
        let inspect = process.inspect().ok_or(Errno::ESRCH)?;
        let file = inspect.file(target).ok_or(Errno::EBADF)?;
        self.add_file(file, abi::O_CLOEXEC)
    }

    /// `execve`: replace the program, keeping the process.
    fn exec(&mut self, path: u64, arguments: u64, environment: u64) -> Result<u64> {
        self.exec_at(AT_FDCWD, path, arguments, environment, 0)
    }

    /// `execveat`: the program at `path` from the directory `directory`
    /// (`AT_FDCWD`: the working one), the file `directory` is itself with
    /// `AT_EMPTY_PATH` and an empty path, a final symbolic link refused
    /// (`ELOOP`) with `AT_SYMLINK_NOFOLLOW`.
    fn exec_at(
        &mut self,
        directory: u64,
        path: u64,
        arguments: u64,
        environment: u64,
        flags: u64,
    ) -> Result<u64> {
        if flags & !(AT_EMPTY_PATH | AT_SYMLINK_NOFOLLOW) != 0 {
            return Err(Errno::EINVAL);
        }
        let path = self.path(path)?;
        let fd_relative = directory != AT_FDCWD && directory as i32 != -100;
        let (location, name) = if path.is_empty() && flags & AT_EMPTY_PATH != 0 {
            let file = self.files().get(directory)?;
            let location = file.vfs().ok_or(Errno::EACCES)?.location().clone();
            (location, alloc::format!("/dev/fd/{}", directory as i32))
        } else {
            let base = self.base(directory, &path)?;
            let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
            let location = self.vfs.resolve_as(&self.creds(), &base, &path, follow)?;
            if !follow && location.inode().kind() == FileType::Symlink {
                return Err(Errno::ELOOP);
            }
            // What a script is told it is, as Linux names it.
            let name = if fd_relative && !path.starts_with('/') {
                alloc::format!("/dev/fd/{}/{path}", directory as i32)
            } else {
                path.clone()
            };
            (location, name)
        };
        let mut arguments = self.string_list(arguments)?;
        // No arguments at all: an empty one, as Linux gives since 5.18,
        // so that argv[0] is there.
        if arguments.is_empty() {
            arguments.push(Vec::new());
        }
        let environment = self.string_list(environment)?;
        let arguments: Vec<&[u8]> = arguments.iter().map(Vec::as_slice).collect();
        let environment: Vec<&[u8]> = environment.iter().map(Vec::as_slice).collect();
        let tree = self.vfs.clone();
        let loaded = load_found(
            &tree,
            &self.creds(),
            &self.cwd(),
            location,
            &name,
            &arguments,
            &environment,
            0,
        )?;
        // With PR_SET_NO_NEW_PRIVS, set-ID bits grant nothing.
        let (uid, gid) = if self.shared.controls().no_new_privileges {
            (None, None)
        } else {
            loaded.set_ids
        };
        // The new program's name is its own.
        self.shared.with_controls(|controls| controls.name = None);
        self.shared.executed.store(true, Ordering::Relaxed);
        // Timers are the old program's.
        crate::posixtimer::delete_all(self.shared.pid);
        // A traced process stops after execve, with SIGTRAP, as on Linux.
        if self.shared.tracer().is_some() {
            self.thread.send(signal::SIGTRAP);
        }
        self.shared.with_ids(|ids| ids.exec(uid, gid));
        // The other threads end first, as on Linux; this one becomes the
        // process's only thread.
        self.shared.doom_others(&self.thread);
        while self.shared.thread_count() > 1 {
            kestrel_sched::sleep(Duration::from_millis(1));
        }
        // Its robust futexes are in the old program's memory.
        self.release_robust_futexes();
        self.vm = loaded.memory.vm.clone();
        // Memory of its own, also when it shared its parent's.
        let fresh = Arc::new(Mutex::new(loaded.memory));
        *self.group.memory.lock() = fresh.clone();
        self.memory = fresh;
        // A vfork child's parent goes on.
        if let Some(vfork) = self.vfork.take() {
            vfork.release();
        }
        publish(&self.shared, &self.group, &path, &arguments);
        self.context = loaded.context;
        self.files().close_on_exec_all();
        // Handlers are code of the old program; ignoring stays.
        for action in self.group.actions.lock().iter_mut() {
            if action.handler != SIG_IGN {
                *action = Action::default();
            }
        }
        self.actions_changed();
        self.saved.clear();
        self.alt_stack = None;
        // The old program's memory is gone, its attachments and
        // asynchronous I/O contexts with it.
        drop(self.group.aio.clear());
        let attached = core::mem::take(&mut *self.group.shm.lock());
        let now = wall_clock().as_secs();
        for (_, _, id, space) in attached {
            space.detach(id, self.shared.pid, now);
        }
        self.clear_tid = 0;
        Ok(0)
    }

    /// Walk the thread's robust futex list (`set_robust_list`): each lock
    /// word whose owner is this thread gets `FUTEX_OWNER_DIED`, keeps
    /// `FUTEX_WAITERS`, and if it has waiters one of them is woken, as
    /// Linux does when a thread ends or runs a new program. The list is
    /// the program's and may be anything: at most `ROBUST_LIST_LIMIT`
    /// entries are looked at, and a word that cannot be read ends the walk.
    fn release_robust_futexes(&mut self) {
        const ROBUST_LIST_LIMIT: usize = 2048;
        const WAITERS: u32 = 0x8000_0000;
        const OWNER_DIED: u32 = 0x4000_0000;
        const TID_MASK: u32 = 0x3FFF_FFFF;
        let head = self.thread.robust_list.swap(0, Ordering::Relaxed);
        if head == 0 {
            return;
        }
        let word = |memory: &mut Memory, at: u64| -> Option<u64> {
            let mut bytes = [0u8; 8];
            memory.read(at, &mut bytes).ok()?;
            Some(u64::from_le_bytes(bytes))
        };
        // Futex words hold TIDs as the program sees them.
        let tid = self.local_id(self.thread.tid);
        let release = |process: &mut Process, lock: u64| {
            let mut memory = process.memory();
            let mut bytes = [0u8; 4];
            if memory.read(lock, &mut bytes).is_err() {
                return;
            }
            let mut value = u32::from_le_bytes(bytes);
            while value & TID_MASK == tid {
                let new = (value & WAITERS) | OWNER_DIED;
                match memory.compare_exchange_u32(lock, value, new) {
                    Ok(Ok(_)) => {
                        drop(memory);
                        if value & WAITERS != 0 {
                            futex::wake(&process.group, lock, 1, u32::MAX);
                        }
                        return;
                    }
                    Ok(Err(found)) => value = found,
                    Err(_) => return,
                }
            }
        };
        let (first, offset, pending) = {
            let mut memory = self.memory();
            let (Some(first), Some(offset), Some(pending)) = (
                word(&mut memory, head),
                word(&mut memory, head.wrapping_add(8)),
                word(&mut memory, head.wrapping_add(16)),
            ) else {
                return;
            };
            (first, offset, pending)
        };
        // Entries point at the next one; the lock word is `offset` bytes
        // from its entry. The list ends where it comes back to the head.
        let mut entry = first;
        let mut seen = 0;
        while entry != head && entry != 0 && seen < ROBUST_LIST_LIMIT {
            let next = word(&mut self.memory(), entry);
            // The one being taken or released right now is done last.
            if entry != pending {
                release(self, entry.wrapping_add(offset));
            }
            let Some(next) = next else {
                break;
            };
            entry = next;
            seen += 1;
        }
        if pending != 0 {
            release(self, pending.wrapping_add(offset));
        }
    }

    /// A list of strings in the program's memory: pointers up to a null.
    fn string_list(&mut self, address: u64) -> Result<Vec<Vec<u8>>> {
        let mut list = Vec::new();
        if address == 0 {
            return Ok(list);
        }
        let mut total = 0;
        loop {
            let mut pointer = [0u8; 8];
            self.memory()
                .read(user_address(address, 8 * list.len() as u64)?, &mut pointer)?;
            let pointer = u64::from_le_bytes(pointer);
            if pointer == 0 {
                return Ok(list);
            }
            let string = self.memory().read_string(pointer, stack::MAX_STACK_IMAGE)?;
            total += string.len() + 1;
            if total > stack::MAX_STACK_IMAGE || list.len() > 4096 {
                return Err(Errno::E2BIG);
            }
            list.push(string);
        }
    }

    fn system_call(&mut self) -> Option<Exit> {
        let number = self.context.syscall_number();
        let arguments = self.context.syscall_arguments();
        let Some(call) = abi::call(number) else {
            kestrel_core::warn!(
                "linux: process {} made unknown system call {}",
                self.shared.pid,
                number
            );
            self.context
                .set_syscall_result((-i64::from(Errno::ENOSYS.0)) as u64);
            return None;
        };
        match call {
            // `exit` ends the thread; the process ends with its last one.
            Call::Exit => return Some(Exit::Code(arguments[0] as u8)),
            Call::ExitGroup => {
                let exit = Exit::Code(arguments[0] as u8);
                self.shared.exit_group(exit);
                return Some(exit);
            }
            // The context comes back whole, result register included.
            Call::RtSigreturn => {
                // The frame is at the stack pointer once the handler has
                // returned to the restorer; what the kernel kept of the
                // interrupted code only says that a handler ran.
                if self.saved.pop().is_none() {
                    return Some(Exit::Signal(SIGSEGV));
                }
                let base = self.context.stack_pointer();
                let mut uc = alloc::vec![0u8; UCONTEXT_SIZE];
                if self.memory().read(base + 128, &mut uc).is_err() {
                    return Some(Exit::Signal(SIGSEGV));
                }
                let mask = read_registers(&mut self.context, &uc);
                self.thread.set_blocked(mask);
                return None;
            }
            _ => {}
        }
        if TRACE.load(Ordering::Relaxed) {
            // Before the call too: one that waits shows where it waits.
            kestrel_core::kprintln!(
                "[{}] {:?}({:#x}, {:#x}, {:#x}, {:#x}) ...",
                self.shared.pid,
                call,
                arguments[0],
                arguments[1],
                arguments[2],
                arguments[3]
            );
        }
        self.thread.in_call.store(number + 1, Ordering::Relaxed);
        let result = self.dispatch(call, arguments);
        self.thread.in_call.store(0, Ordering::Relaxed);
        if TRACE.load(Ordering::Relaxed) {
            kestrel_core::kprintln!("[{}] {:?} = {:?}", self.shared.pid, call, result);
        }
        if result == Err(Errno::EINTR) {
            self.restart = restart_kind(call).map(|kind| (kind, number, arguments));
        }
        self.context.set_syscall_result(errno_result(result));
        None
    }

    /// Run the interrupted call again on the way back: the program counter
    /// back on the system call instruction, and the registers the result
    /// overwrote as they were.
    fn rewind(&mut self, number: u64, arguments: [u64; 6]) {
        #[cfg(not(target_arch = "aarch64"))]
        {
            // `syscall` is two bytes; the number goes back into rax.
            let _ = arguments;
            self.context.set_pc(self.context.pc() - 2);
            self.context.rax = number;
        }
        #[cfg(target_arch = "aarch64")]
        {
            // `svc` is four bytes; x8 still holds the number, x0 had the
            // first argument.
            let _ = number;
            self.context.set_pc(self.context.pc() - 4);
            self.context.x[0] = arguments[0];
        }
    }

    fn path(&mut self, address: u64) -> Result<String> {
        let bytes = self.memory().read_string(address, PATH_MAX)?;
        String::from_utf8(bytes).map_err(|_| Errno::ENOENT)
    }

    /// The credentials file systems see this process with.
    fn creds(&self) -> Credentials {
        Credentials {
            root: self.group.root.lock().clone(),
            ..self.shared.ids().fs()
        }
    }

    /// Where `path` starts for an `*at` call with descriptor `directory`.
    /// An absolute path ignores the descriptor, whatever it is, as on
    /// Linux.
    /// An empty path (without `AT_EMPTY_PATH`, which callers handle) is
    /// `ENOENT` before the descriptor is looked at.
    fn base(&self, directory: u64, path: &str) -> Result<Arc<Location>> {
        if path.is_empty() {
            return Err(Errno::ENOENT);
        }
        if path.starts_with('/') || directory == AT_FDCWD || directory as i32 == -100 {
            return Ok(self.cwd());
        }
        let file = self.files().get(directory)?;
        let location = file.vfs().ok_or(Errno::ENOTDIR)?.location().clone();
        if location.inode().kind() != FileType::Directory {
            return Err(Errno::ENOTDIR);
        }
        Ok(location)
    }

    fn dispatch(&mut self, call: Call, a: [u64; 6]) -> Result<u64> {
        match call {
            // The POSIX calls that are operations of a `kq` queue go the
            // same way, waiting where a queue would not.
            Call::Read | Call::Write | Call::Pread64 | Call::Pwrite64 | Call::Close => {
                // Closing any descriptor of a file drops the process's
                // locks on it, as POSIX has it.
                if call == Call::Close {
                    let file = self.files().get(a[0]);
                    if let Ok(file) = file {
                        let metadata = file.metadata();
                        locks::release(
                            locks::Owner::Process(self.shared.pid),
                            Some((metadata.device, metadata.inode)),
                        );
                        // The last close of a stream with `SO_LINGER` on
                        // for a time says goodbye and waits, that long at
                        // most, for the goodbye to be acknowledged, as
                        // Linux's `inet_release` does; a signal ends the
                        // wait. (For no time, the stack resets it.)
                        let last = Arc::strong_count(&file) == 2;
                        if let Some(socket) = file.socket().filter(|_| last)
                            && let Some(time) = socket
                                .socket()
                                .options()
                                .linger
                                .filter(|time| !time.is_zero())
                        {
                            let socket = socket.socket();
                            if socket.shutdown(true).is_ok() {
                                poll::wait_on(&[socket.key()], Some(time), || {
                                    !socket.closing() || family::interrupted()
                                });
                            }
                        }
                    }
                }
                let mut len = u32::try_from(a[2]).unwrap_or(u32::MAX);
                if matches!(call, Call::Pread64 | Call::Pwrite64) && (a[3] as i64) < 0 {
                    return Err(Errno::EINVAL);
                }
                // RLIMIT_FSIZE, for writes to regular files. The table is
                // let go before the file is asked where it writes: a guard
                // in the condition would live through the whole `if`.
                let written = matches!(call, Call::Write | Call::Pwrite64)
                    .then(|| self.files().get(a[0]).ok())
                    .flatten();
                if let Some(file) = written
                    && let Some(position) = match call {
                        Call::Pwrite64 => Some(a[3]),
                        _ => write_position(&*file),
                    }
                {
                    len = self.file_size_allows(&*file, position, len as usize)? as u32;
                }
                let op = match call {
                    Call::Read => Op::Read {
                        fd: a[0],
                        address: a[1],
                        len,
                        offset: None,
                    },
                    Call::Write => Op::Write {
                        fd: a[0],
                        address: a[1],
                        len,
                        offset: None,
                    },
                    Call::Pread64 => Op::Read {
                        fd: a[0],
                        address: a[1],
                        len,
                        offset: Some(a[3]),
                    },
                    Call::Pwrite64 => Op::Write {
                        fd: a[0],
                        address: a[1],
                        len,
                        offset: Some(a[3]),
                    },
                    _ => Op::Close { fd: a[0] },
                };
                // A non-blocking descriptor tries once, as a queue does.
                let mode = if self.files().nonblocking(a[0]) {
                    Mode::Try
                } else {
                    Mode::Wait
                };
                io::execute(&self.memory, &self.group.files, &op, mode)
                    .unwrap_or(Err(Errno::EAGAIN))
            }
            Call::Fsync => io::execute(
                &self.memory,
                &self.group.files,
                &Op::Fsync { fd: a[0] },
                Mode::Wait,
            )
            .expect("waiting gives a result"),
            Call::Sync => self.vfs.sync_all().map(|()| 0),
            Call::Rename => {
                let (old, new) = (self.path(a[0])?, self.path(a[1])?);
                self.vfs
                    .rename_as(&self.creds(), &self.cwd(), &old, &self.cwd(), &new)
                    .map(|()| 0)
            }
            Call::Renameat => self.rename(a[0], a[1], a[2], a[3], 0),
            Call::Renameat2 => self.rename(a[0], a[1], a[2], a[3], a[4]),
            Call::Chmod => self.change(
                AT_FDCWD,
                a[0],
                0,
                Change {
                    permissions: Some(a[1] as u16),
                    ..Change::default()
                },
            ),
            Call::Fchmod => {
                self.not_path_only(a[0])?;
                self.change(
                    a[0],
                    0,
                    AT_EMPTY_PATH,
                    Change {
                        permissions: Some(a[1] as u16),
                        ..Change::default()
                    },
                )
            }
            Call::Fchmodat => self.change(
                a[0],
                a[1],
                a[3],
                Change {
                    permissions: Some(a[2] as u16),
                    ..Change::default()
                },
            ),
            Call::Chown => self.change(AT_FDCWD, a[0], 0, self.owner_change(a[1], a[2])?),
            Call::Fchown => {
                self.not_path_only(a[0])?;
                self.change(a[0], 0, AT_EMPTY_PATH, self.owner_change(a[1], a[2])?)
            }
            Call::Setxattr
            | Call::Lsetxattr
            | Call::Getxattr
            | Call::Lgetxattr
            | Call::Listxattr
            | Call::Llistxattr
            | Call::Removexattr
            | Call::Lremovexattr => {
                let path = self.path(a[0])?;
                let follow = !matches!(
                    call,
                    Call::Lsetxattr | Call::Lgetxattr | Call::Llistxattr | Call::Lremovexattr
                );
                self.vfs
                    .resolve_as(&self.creds(), &self.cwd(), &path, follow)?;
                self.xattr(call)
            }
            Call::Fsetxattr | Call::Fgetxattr | Call::Flistxattr | Call::Fremovexattr => {
                self.not_path_only(a[0])?;
                self.xattr(call)
            }
            Call::Lchown => self.change(
                AT_FDCWD,
                a[0],
                AT_SYMLINK_NOFOLLOW,
                self.owner_change(a[1], a[2])?,
            ),
            Call::Fchownat => {
                if a[4] & !(AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 {
                    return Err(Errno::EINVAL);
                }
                self.change(a[0], a[1], a[4], self.owner_change(a[2], a[3])?)
            }
            Call::Utimensat => {
                // A null path is the descriptor itself, but not the
                // working directory: EFAULT then, as on Linux.
                if a[1] == 0 && a[0] == AT_FDCWD {
                    return Err(Errno::EFAULT);
                }
                // The descriptor itself cannot be "not followed".
                if a[1] == 0 && a[3] & AT_SYMLINK_NOFOLLOW != 0 {
                    return Err(Errno::EINVAL);
                }
                let (change, explicit) = self.times_change(a[2])?;
                // A null path: the descriptor itself (`futimens`).
                let flags = if a[1] == 0 {
                    a[3] | AT_EMPTY_PATH
                } else {
                    a[3]
                };
                let inode = self.change_target(a[0], a[1], flags)?;
                self.apply_change(&inode, change, explicit)
            }
            Call::Statfs => {
                let path = self.path(a[0])?;
                let location = self
                    .vfs
                    .resolve_as(&self.creds(), &self.cwd(), &path, true)?;
                let stats = location.inode().statfs()?;
                let flags = self.vfs.flags_of(location.inode().metadata().device);
                self.write_statfs(a[1], &stats, flags)
            }
            Call::Fstatfs => {
                let file = self.files().get(a[0])?;
                let stats = match file.vfs() {
                    Some(open) => open.inode().statfs()?,
                    // Pipes and sockets are on Linux's internal file
                    // systems; what else has no file system is an
                    // anonymous inode.
                    None => kestrel_vfs::FsStats {
                        kind: match file.metadata().kind {
                            FileType::Fifo => PIPEFS_MAGIC,
                            FileType::Socket => SOCKFS_MAGIC,
                            _ => ANON_INODE_FS_MAGIC,
                        },
                        block_size: kestrel_core::mm::PAGE_SIZE as u64,
                        blocks: 0,
                        free_blocks: 0,
                        files: 0,
                        free_files: 0,
                        name_max: 255,
                    },
                };
                let flags = self.vfs.flags_of(file.metadata().device);
                self.write_statfs(a[1], &stats, flags)
            }
            Call::Alarm => {
                let after = (a[0] != 0).then(|| (Duration::from_secs(a[0]), Duration::ZERO));
                let old = alarm::set(self.shared.pid, after);
                // Whole seconds left, rounded up, as Linux does.
                Ok(old.map_or(0, |(left, _)| {
                    left.as_secs() + u64::from(left.subsec_nanos() > 0)
                }))
            }
            Call::Getitimer => {
                let now = match a[0] {
                    0 => alarm::get(self.shared.pid),
                    1 | 2 => self.cpu_itimer(a[0], None),
                    _ => return Err(Errno::EINVAL),
                };
                self.write_itimer(a[1], now)
            }
            Call::Setitimer => {
                // ITIMER_REAL, ITIMER_VIRTUAL, ITIMER_PROF.
                if a[0] > 2 {
                    return Err(Errno::EINVAL);
                }
                let mut value = [0u8; 32];
                self.memory().read(a[1], &mut value)?;
                let field = |at: usize| -> Result<Duration> {
                    let seconds =
                        i64::from_le_bytes(value[at..at + 8].try_into().expect("8 bytes"));
                    let micros =
                        i64::from_le_bytes(value[at + 8..at + 16].try_into().expect("8 bytes"));
                    if seconds < 0 || !(0..1_000_000).contains(&micros) {
                        return Err(Errno::EINVAL);
                    }
                    Ok(Duration::new(seconds as u64, micros as u32 * 1000))
                };
                let (interval, after) = (field(0)?, field(16)?);
                let old = if a[0] == 0 {
                    let timer = (!after.is_zero()).then_some((after, interval));
                    alarm::set(self.shared.pid, timer)
                } else {
                    self.cpu_itimer(a[0], Some((interval, after)))
                };
                if a[2] != 0 {
                    self.write_itimer(a[2], old)?;
                }
                Ok(0)
            }
            Call::Socket => self.socket(a[0], a[1], a[2]),
            Call::Socketpair => {
                const AF_UNIX: u64 = 1;
                const AF_INET: u64 = 2;
                const AF_INET6: u64 = 10;
                // Linux's order: the domain, the type, the protocol, and
                // only then whether the domain makes pairs.
                let kind = a[1] & 0xf;
                if !matches!(a[0], AF_UNIX | AF_INET | AF_INET6) {
                    return Err(Errno::EAFNOSUPPORT);
                }
                if !matches!(kind, 1 | 2 | 3 | 5)
                    || a[1] & !(0xf | abi::O_CLOEXEC | abi::O_NONBLOCK) != 0
                {
                    return Err(Errno::EINVAL);
                }
                let protocol_fits = match a[0] {
                    AF_UNIX => a[2] == 0 || a[2] == 1,
                    // TCP for streams, UDP for datagrams.
                    // Protocol 0 is never a raw socket.
                    _ => {
                        (a[2] == 0 && kind != 3)
                            || (kind, a[2]) == (1, 6)
                            || (kind, a[2]) == (2, 17)
                    }
                };
                if !protocol_fits {
                    return Err(Errno::EPROTONOSUPPORT);
                }
                if a[0] != AF_UNIX {
                    return Err(Errno::EOPNOTSUPP);
                }
                let (first, second) = UnixSocket::pair(unix_style(kind));
                let first = self.add_file(Arc::new(first), a[1])?;
                let second = match self.add_file(Arc::new(second), a[1]) {
                    Ok(fd) => fd,
                    Err(error) => {
                        let _ = { self.files().close(first) };
                        return Err(error);
                    }
                };
                let mut out = [0u8; 8];
                out[..4].copy_from_slice(&(first as i32).to_le_bytes());
                out[4..].copy_from_slice(&(second as i32).to_le_bytes());
                self.memory().write(a[3], &out)?;
                Ok(0)
            }
            // Unix domain and packet sockets answer these themselves.
            Call::Bind
            | Call::Listen
            | Call::Accept
            | Call::Accept4
            | Call::Connect
            | Call::Getsockname
            | Call::Getpeername
            | Call::Sendto
            | Call::Recvfrom
            | Call::Sendmsg
            | Call::Recvmsg
            | Call::Shutdown
            | Call::Setsockopt
            | Call::Getsockopt
                if self.answers_itself(a[0]) =>
            {
                if self.is_unix(a[0]) {
                    self.unix_call(call, a)
                } else {
                    self.packet_call(call, a)
                }
            }
            Call::Bind => {
                let family = self.family_of(a[0])?;
                let endpoint = self.read_sockaddr(a[1], a[2], family)?;
                // Ports below 1024 are root's (CAP_NET_BIND_SERVICE).
                if (1..1024).contains(&endpoint.port) && self.shared.ids().euid != 0 {
                    self.with_socket(a[0], |_| Ok(()))?;
                    return Err(Errno::EACCES);
                }
                self.with_socket(a[0], |socket| socket.socket().bind(endpoint))
                    .map(|()| 0)
            }
            Call::Listen => self
                .with_socket(a[0], |socket| socket.socket().listen(a[1] as usize))
                .map(|()| 0),
            Call::Accept => self.accept(a[0], a[1], a[2], 0),
            Call::Accept4 => self.accept(a[0], a[1], a[2], a[3]),
            Call::Connect => {
                let family = self.family_of(a[0])?;
                // AF_UNSPEC (a family of 0) takes the peer away.
                if (a[2] as i32) < 2 {
                    return Err(Errno::EINVAL);
                }
                let mut unspec = [0u8; 2];
                self.memory().read(a[1], &mut unspec)?;
                if unspec == [0, 0] {
                    return self
                        .with_socket(a[0], |socket| socket.socket().disconnect())
                        .map(|()| 0);
                }
                let peer = self.read_sockaddr(a[1], a[2], family)?;
                let nonblocking = self.files().nonblocking(a[0]);
                self.with_socket(a[0], |socket| socket.connect(peer, nonblocking))
                    .map(|()| 0)
            }
            Call::Getsockname => {
                let (local, family) = self.with_socket(a[0], |socket| {
                    Ok((socket.socket().local(), socket.socket().family()))
                })?;
                self.name_room(a[1], a[2])?;
                self.write_sockaddr(a[1], a[2], local, family).map(|()| 0)
            }
            Call::Getpeername => {
                let (peer, family) = self.with_socket(a[0], |socket| {
                    Ok((socket.socket().peer()?, socket.socket().family()))
                })?;
                self.name_room(a[1], a[2])?;
                self.write_sockaddr(a[1], a[2], peer, family).map(|()| 0)
            }
            Call::Sendto => {
                const MSG_OOB: u64 = 1;
                let (kind, family) = self.with_socket(a[0], |socket| {
                    Ok((socket.socket().kind(), socket.socket().family()))
                })?;
                // No out-of-band data on a datagram socket.
                if !kind.is_stream() && a[3] & MSG_OOB != 0 {
                    return Err(Errno::EOPNOTSUPP);
                }
                // A connected stream takes no address: it is read (and may
                // fault) but not looked at, as on Linux.
                let peer = if a[4] != 0 && kind == Kind::Stream {
                    if a[5] as i32 > 128 || (a[5] as i32) < 0 {
                        return Err(Errno::EINVAL);
                    }
                    let mut raw = alloc::vec![0u8; a[5] as usize];
                    self.memory().read(a[4], &mut raw)?;
                    None
                } else if a[4] != 0 {
                    Some(self.read_sockaddr(a[4], a[5], family)?)
                } else {
                    None
                };
                let mut data = alloc::vec![0; (a[2] as usize).min(io::MAX_TRANSFER)];
                self.memory().read(a[1], &mut data)?;
                self.send_on(a[0], &data, peer, a[3])
            }
            Call::Recvfrom => {
                if a[4] != 0 {
                    self.name_room(a[4], a[5])?;
                }
                let mut data = alloc::vec![0; (a[2] as usize).min(io::MAX_TRANSFER)];
                let (len, from) = self.recv_on(a[0], &mut data, a[3])?;
                self.memory().write(a[1], &data[..len])?;
                if let (Some(from), true) = (from, a[4] != 0) {
                    let family = self.family_of(a[0])?;
                    self.write_sockaddr(a[4], a[5], from, family)?;
                }
                Ok(len as u64)
            }
            Call::Sendmsg => self.sendmsg(a[0], a[1], a[2]),
            Call::Recvmsg => self.recvmsg(a[0], a[1], a[2]),
            Call::Shutdown => {
                // SHUT_RD 0, SHUT_WR 1, SHUT_RDWR 2.
                if a[1] > 2 {
                    return Err(Errno::EINVAL);
                }
                self.with_socket(a[0], |socket| socket.socket().shutdown(a[1] != 0))
                    .map(|()| 0)
            }
            // Options are checked and accepted; only the IPv6 ones a
            // dual-stack program relies on have an effect.
            Call::Setsockopt => {
                const IPPROTO_IP: u64 = 0;
                const IP_HDRINCL: u64 = 3;
                const IPPROTO_IPV6: u64 = 41;
                const IPV6_ADDRFORM: u64 = 1;
                const IPV6_V6ONLY: u64 = 26;
                let inet = self.with_socket(a[0], |socket| Ok(Inet::of(socket)))?;
                if (a[1], a[2]) == (1, SO_BINDTODEVICE) {
                    let index = self.device_named(a[3], a[4])?;
                    return self.bind_to_device(a[0], inet, index);
                }
                let value = self.setsockopt(Some(inet), a[1], a[2], a[3], a[4])?;
                let int = value.get(..4).map_or(0, |bytes| {
                    i32::from_le_bytes(bytes.try_into().expect("4 bytes"))
                });
                let words = |count: usize| {
                    let mut blocked = [0u32; 8];
                    for (word, bytes) in
                        blocked.iter_mut().zip(value.as_chunks::<4>().0).take(count)
                    {
                        *word = u32::from_le_bytes(*bytes);
                    }
                    blocked
                };
                match (a[1], a[2]) {
                    // ICMP_FILTER, ICMP6_FILTER
                    (255, 1) if inet.family == Family::V4 => {
                        let blocked = words(1);
                        self.with_socket(a[0], |socket| socket.socket().set_icmp_filter(blocked))?;
                    }
                    (58, 1) => {
                        let blocked = words(8);
                        self.with_socket(a[0], |socket| socket.socket().set_icmp_filter(blocked))?;
                    }
                    (IPPROTO_IP, IP_HDRINCL) => {
                        self.with_socket(a[0], |socket| {
                            socket.socket().set_header_included(int != 0)
                        })?;
                    }
                    // SO_REUSEADDR
                    (1, 2) => {
                        self.with_socket(a[0], |socket| {
                            socket.socket().set_reuse_address(int != 0);
                            Ok(())
                        })?;
                    }
                    // SO_BROADCAST
                    (1, 6) => {
                        self.with_socket(a[0], |socket| {
                            socket.socket().set_broadcast(int != 0);
                            Ok(())
                        })?;
                    }
                    (1, SO_BINDTOIFINDEX) => {
                        let index = u32::try_from(int).map_err(|_| Errno::EINVAL)?;
                        return self.bind_to_device(a[0], inet, index);
                    }
                    // SO_LINGER: a `struct linger`, the time in seconds; a
                    // time too large for the scheduler is forever.
                    (1, 13) => {
                        if value.len() < 8 {
                            return Err(Errno::EINVAL);
                        }
                        let seconds = u32::from_le_bytes(value[4..8].try_into().expect("4 bytes"));
                        let mut options = inet.options;
                        options.linger =
                            (int != 0).then(|| Duration::from_secs(u64::from(seconds)));
                        self.with_socket(a[0], |socket| {
                            socket.socket().set_options(options);
                            Ok(())
                        })?;
                    }
                    // SO_SNDBUF, SO_RCVBUF, SO_KEEPALIVE, SO_SNDBUFFORCE,
                    // SO_RCVBUFFORCE; the TCP options of a stream.
                    (1, 7 | 8 | 9 | 32 | 33) | (6, 1..=6 | 18) => {
                        // SO_SNDBUFFORCE and SO_RCVBUFFORCE are
                        // CAP_NET_ADMIN's.
                        if a[1] == 1 && a[2] >= 32 && self.shared.ids().euid != 0 {
                            return Err(Errno::EPERM);
                        }
                        let mut options = inet.options;
                        tcp_option(&mut options, a[1], a[2], int, inet.kind)?;
                        self.with_socket(a[0], |socket| {
                            socket.socket().set_options(options);
                            Ok(())
                        })?;
                    }
                    (IPPROTO_IPV6, IPV6_V6ONLY) => {
                        self.with_socket(a[0], |socket| socket.socket().set_v6_only(int != 0))?;
                    }
                    (IPPROTO_IPV6, IPV6_ADDRFORM) => {
                        // Only to AF_INET.
                        if int != 2 {
                            return Err(Errno::EINVAL);
                        }
                        self.with_socket(a[0], |socket| socket.socket().make_v4())?;
                    }
                    _ => {}
                }
                Ok(0)
            }
            Call::Getsockopt => self.getsockopt(a[0], a[1], a[2], a[3], a[4]),
            Call::KqSetup => self.kq_setup(a[0], a[1]),
            Call::KqEnter => {
                let file = self.files().get(a[0])?;
                let queue = file.kq().ok_or(Errno::EBADF)?;
                let (submit, complete) = (
                    u32::try_from(a[1]).map_err(|_| Errno::EINVAL)?,
                    u32::try_from(a[2]).map_err(|_| Errno::EINVAL)?,
                );
                queue.enter(
                    self.shared.pid,
                    &self.memory,
                    &self.group.files,
                    submit,
                    complete,
                    a[3],
                )
            }
            Call::Readv
            | Call::Writev
            | Call::Preadv
            | Call::Pwritev
            | Call::Preadv2
            | Call::Pwritev2 => self.vectored(call, a),
            Call::Open => self.open(AT_FDCWD, a[0], a[1], a[2]),
            Call::Openat => self.open(a[0], a[1], a[2], a[3]),
            Call::Lseek => {
                let whence = match a[2] {
                    0 => Whence::Start,
                    1 => Whence::Current,
                    2 => Whence::End,
                    3 => Whence::Data,
                    4 => Whence::Hole,
                    _ => return Err(Errno::EINVAL),
                };
                // The table is not held across the call: the file's own
                // locks come after it elsewhere (reading /proc).
                let file = self.files().get(a[0])?;
                file.seek(a[1] as i64, whence)
            }
            Call::Fstat => {
                let file = self.files().get(a[0])?;
                let metadata = file.metadata();
                let metadata = self.shown_metadata(metadata);
                self.memory().write(a[1], &abi::stat(&metadata))?;
                Ok(0)
            }
            Call::Stat | Call::Lstat => self.stat(
                AT_FDCWD,
                a[0],
                a[1],
                if call == Call::Lstat {
                    AT_SYMLINK_NOFOLLOW
                } else {
                    0
                },
            ),
            Call::Newfstatat => self.stat(a[0], a[1], a[2], a[3]),
            Call::TimerCreate => self.timer_create(a[0], a[1], a[2]),
            Call::Adjtimex => self.adjtimex(a[0]),
            Call::NameToHandleAt => self.name_to_handle(a[0], a[1], a[2], a[3], a[4]),
            Call::OpenByHandleAt => self.open_by_handle(a[0], a[1], a[2]),
            Call::Ptrace => self.ptrace(a[0], a[1], a[2], a[3]),
            Call::Unshare => {
                const CLONE_NEWTIME: u64 = 0x80;
                const CLONE_VM: u64 = 0x100;
                const CLONE_FS: u64 = 0x200;
                const CLONE_FILES: u64 = 0x400;
                const CLONE_SIGHAND: u64 = 0x800;
                const CLONE_THREAD: u64 = 0x1_0000;
                const CLONE_NEWNS: u64 = 0x2_0000;
                const CLONE_SYSVSEM: u64 = 0x4_0000;
                const CLONE_NEWCGROUP: u64 = 0x200_0000;
                const CLONE_NEWUTS: u64 = 0x400_0000;
                const CLONE_NEWIPC: u64 = 0x800_0000;
                const CLONE_NEWUSER: u64 = 0x1000_0000;
                const CLONE_NEWPID: u64 = 0x2000_0000;
                const CLONE_NEWNET: u64 = 0x4000_0000;
                let namespaces = CLONE_NEWTIME
                    | CLONE_NEWNS
                    | CLONE_NEWCGROUP
                    | CLONE_NEWUTS
                    | CLONE_NEWIPC
                    | CLONE_NEWUSER
                    | CLONE_NEWPID
                    | CLONE_NEWNET;
                let known = namespaces
                    | CLONE_VM
                    | CLONE_FS
                    | CLONE_FILES
                    | CLONE_SIGHAND
                    | CLONE_THREAD
                    | CLONE_SYSVSEM;
                let flags = a[0];
                if flags & !known != 0 {
                    return Err(Errno::EINVAL);
                }
                // Namespaces take privilege (CAP_SYS_ADMIN); the kinds
                // that cannot be kept apart yet are EINVAL (see
                // `namespace::Kind::separates`).
                let mut set = self.shared.namespaces();
                if flags & namespaces != 0 {
                    if self.shared.ids().euid != 0 && flags & !CLONE_NEWUSER & namespaces != 0 {
                        return Err(Errno::EPERM);
                    }
                    set.unshare(flags & namespaces, self.shared.ids().euid)?;
                }
                // What a process alone shares with nobody: memory, signal
                // actions, threads, files and the file-system context.
                // Another thread would have to be split off, which is not
                // done (EINVAL).
                // A new mount namespace takes the file-system context
                // with it (CLONE_FS), as on Linux.
                if flags
                    & (CLONE_VM
                        | CLONE_SIGHAND
                        | CLONE_THREAD
                        | CLONE_FILES
                        | CLONE_FS
                        | CLONE_NEWNS
                        | CLONE_NEWUSER)
                    != 0
                    && self.shared.thread_count() > 1
                {
                    return Err(Errno::EINVAL);
                }
                self.shared.set_namespaces(set);
                self.follow_mount_namespace();
                Ok(0)
            }
            Call::Setns => self.setns(a[0], a[1]),
            Call::PivotRoot => self.pivot_root(a[0], a[1]),
            Call::Chroot => {
                // Found and searchable (ENOENT, ENOTDIR, EACCES), then root's
                // (CAP_SYS_CHROOT: EPERM), in Linux's order.
                let path = self.path(a[0])?;
                let location = self
                    .vfs
                    .resolve_as(&self.creds(), &self.cwd(), &path, true)?;
                if location.inode().kind() != FileType::Directory {
                    return Err(Errno::ENOTDIR);
                }
                self.creds().check(
                    &location.inode().metadata(),
                    kestrel_vfs::permission::EXECUTE,
                )?;
                if self.shared.ids().euid != 0 {
                    return Err(Errno::EPERM);
                }
                *self.group.root.lock() = Some(kestrel_vfs::Root(location));
                Ok(0)
            }
            Call::Sendmmsg | Call::Recvmmsg => self.messages(call == Call::Recvmmsg, a),
            Call::ClockAdjtime => match a[0] {
                0 => self.adjtimex(a[1]),
                // The other clocks are not adjusted (Linux: EOPNOTSUPP),
                // or are none.
                1..=11 => Err(Errno::EOPNOTSUPP),
                _ => Err(Errno::EINVAL),
            },
            Call::TimerSettime => {
                if a[2] == 0 {
                    return Err(Errno::EINVAL);
                }
                // struct itimerspec: the interval, then the value.
                let interval = self.timespec(a[2])?;
                let value = self.timespec(user_address(a[2], 16)?)?;
                const TIMER_ABSTIME: u64 = 1;
                let old = crate::posixtimer::set(
                    self.shared.pid,
                    a[0] as i32,
                    value,
                    interval,
                    a[1] & TIMER_ABSTIME != 0,
                )?;
                if a[3] != 0 {
                    self.write_itimerspec(a[3], old)?;
                }
                Ok(0)
            }
            Call::TimerGettime => {
                let now = crate::posixtimer::get(self.shared.pid, a[0] as i32)?;
                self.write_itimerspec(a[1], now)?;
                Ok(0)
            }
            Call::TimerGetoverrun => {
                crate::posixtimer::overrun(self.shared.pid, a[0] as i32).map(|count| count as u64)
            }
            Call::TimerDelete => {
                crate::posixtimer::delete(self.shared.pid, a[0] as i32).map(|()| 0)
            }
            Call::Statx => {
                const AT_NO_AUTOMOUNT: u64 = 0x800;
                const AT_STATX_SYNC_TYPE: u64 = 0x6000;
                const STATX_RESERVED: u64 = 0x8000_0000;
                let (flags, mask) = (a[2], a[3]);
                if flags
                    & !(AT_SYMLINK_NOFOLLOW | AT_NO_AUTOMOUNT | AT_EMPTY_PATH | AT_STATX_SYNC_TYPE)
                    != 0
                    || flags & AT_STATX_SYNC_TYPE == AT_STATX_SYNC_TYPE
                    || mask & STATX_RESERVED != 0
                {
                    return Err(Errno::EINVAL);
                }
                let metadata = self.metadata_at(a[0], a[1], flags)?;
                let metadata = self.shown_metadata(metadata);
                let mut out = abi::statx(&metadata);
                // stx_attributes and stx_attributes_mask: the immutable and
                // append-only bits (the same values as the flags), where
                // the file system keeps them.
                if let Some(flags) = self
                    .change_target(a[0], a[1], flags)
                    .ok()
                    .and_then(|inode| inode.attribute_flags())
                {
                    let mask = u64::from(kestrel_vfs::inode::ATTRIBUTE_FLAGS);
                    let attributes = u64::from_le_bytes(out[8..16].try_into().expect("8 bytes"));
                    out[8..16].copy_from_slice(&(attributes | u64::from(flags)).to_le_bytes());
                    let known = u64::from_le_bytes(out[56..64].try_into().expect("8 bytes"));
                    out[56..64].copy_from_slice(&(known | mask).to_le_bytes());
                }
                self.memory().write(a[4], &out)?;
                Ok(0)
            }
            Call::Getdents64 => self.getdents(a[0], a[1], a[2]),
            Call::Getcwd => {
                let root = self.group.root.lock().clone();
                let mut path = self
                    .vfs
                    .path_within(&self.cwd(), root.as_ref())?
                    .into_bytes();
                path.push(0);
                if path.len() as u64 > a[1] {
                    return Err(Errno::ERANGE);
                }
                self.memory().write(a[0], &path)?;
                Ok(path.len() as u64)
            }
            Call::Chdir => {
                let path = self.path(a[0])?;
                let location = self
                    .vfs
                    .resolve_as(&self.creds(), &self.cwd(), &path, true)?;
                if location.inode().kind() != FileType::Directory {
                    return Err(Errno::ENOTDIR);
                }
                // Going in is searching it.
                self.creds().check(
                    &location.inode().metadata(),
                    kestrel_vfs::permission::EXECUTE,
                )?;
                *self.group.cwd.lock() = location;
                Ok(0)
            }
            Call::Fchdir => {
                let file = self.files().get(a[0])?;
                let location = file.vfs().ok_or(Errno::ENOTDIR)?.location().clone();
                if location.inode().kind() != FileType::Directory {
                    return Err(Errno::ENOTDIR);
                }
                self.creds().check(
                    &location.inode().metadata(),
                    kestrel_vfs::permission::EXECUTE,
                )?;
                *self.group.cwd.lock() = location;
                Ok(0)
            }
            Call::Mount => self.mount(a[0], a[1], a[2], a[3], a[4]),
            Call::Fsopen => self.fsopen(a[0], a[1]),
            Call::Fsconfig => self.fsconfig(a),
            Call::Fsmount => self.fsmount(a[0], a[1], a[2]),
            Call::Fspick => self.fspick(a[0], a[1], a[2]),
            Call::OpenTree => self.open_tree(a[0], a[1], a[2]),
            Call::MoveMount => self.move_mount(a),
            Call::MountSetattr => self.mount_setattr(a),
            Call::Shmget => self
                .ipc()
                .shmget(
                    a[0] as i32,
                    a[1],
                    a[2],
                    &self.shared.ids(),
                    self.shared.pid,
                    wall_clock().as_secs(),
                )
                .map(|id| id as u64),
            Call::Shmat => self.shmat(a[0] as i32, a[1], a[2]),
            Call::Shmdt => {
                let attachment = {
                    let mut shm = self.group.shm.lock();
                    let index = shm
                        .iter()
                        .position(|&(at, _, _, _)| at == a[0])
                        .ok_or(Errno::EINVAL)?;
                    shm.remove(index)
                };
                let (at, len, id, space) = attachment;
                self.memory().unmap(at, len)?;
                space.detach(id, self.shared.pid, wall_clock().as_secs());
                Ok(0)
            }
            Call::Shmctl => self.shmctl(a[0] as i32, a[1], a[2]),
            Call::Semget => self
                .ipc()
                .semget(
                    a[0] as i32,
                    a[1],
                    a[2],
                    &self.shared.ids(),
                    wall_clock().as_secs(),
                )
                .map(|id| id as u64),
            Call::Semop | Call::Semtimedop => {
                let timeout = if call == Call::Semtimedop && a[3] != 0 {
                    Some(time::now().saturating_add(self.timespec(a[3])?))
                } else {
                    None
                };
                self.semop(a[0] as i32, a[1], a[2], timeout)
            }
            Call::Semctl => self.semctl(a[0] as i32, a[1], a[2], a[3]),
            Call::Msgget => self
                .ipc()
                .msgget(
                    a[0] as i32,
                    a[1],
                    &self.shared.ids(),
                    wall_clock().as_secs(),
                )
                .map(|id| id as u64),
            Call::Msgsnd => {
                if (a[2] as i64) < 0 {
                    return Err(Errno::EINVAL);
                }
                let len = (a[2] as usize).min(crate::ipc::MSGMAX + 1);
                let mut kind = [0u8; 8];
                self.memory().read(a[1], &mut kind)?;
                let mut text = alloc::vec![0u8; len];
                self.memory().read(user_address(a[1], 8)?, &mut text)?;
                self.ipc()
                    .msgsnd(
                        a[0] as i32,
                        i64::from_le_bytes(kind),
                        text,
                        a[3] & crate::ipc::IPC_NOWAIT as u64 != 0,
                        &self.shared.ids(),
                        self.shared.pid,
                        wall_clock().as_secs(),
                    )
                    .map(|()| 0)
            }
            Call::Msgrcv => {
                if (a[2] as i64) < 0 {
                    return Err(Errno::EINVAL);
                }
                // MSG_COPY is for checkpointing (Linux's
                // CONFIG_CHECKPOINT_RESTORE), which Kestrel has not.
                if a[4] & crate::ipc::MSG_COPY != 0 {
                    return Err(Errno::ENOSYS);
                }
                let (kind, text) = self.ipc().msgrcv(
                    a[0] as i32,
                    a[2] as usize,
                    a[3] as i64,
                    a[4],
                    &self.shared.ids(),
                    self.shared.pid,
                    wall_clock().as_secs(),
                )?;
                self.memory().write(a[1], &kind.to_le_bytes())?;
                self.memory().write(user_address(a[1], 8)?, &text)?;
                Ok(text.len() as u64)
            }
            Call::Msgctl => self.msgctl(a[0] as i32, a[1], a[2]),
            Call::Umount2 => {
                // MNT_FORCE, MNT_DETACH, MNT_EXPIRE, UMOUNT_NOFOLLOW.
                if a[1] & !0xF != 0 {
                    return Err(Errno::EINVAL);
                }
                const MNT_FORCE: u64 = 1;
                const MNT_DETACH: u64 = 2;
                const MNT_EXPIRE: u64 = 4;
                const UMOUNT_NOFOLLOW: u64 = 8;
                // Expiring is not forcing or detaching.
                if a[1] & MNT_EXPIRE != 0 && a[1] & (MNT_FORCE | MNT_DETACH) != 0 {
                    return Err(Errno::EINVAL);
                }
                if self.shared.ids().euid != 0 {
                    return Err(Errno::EPERM);
                }
                let path = self.path(a[0])?;
                let cwd = self.cwd();
                let how = kestrel_vfs::vfs::Unmount {
                    detach: a[1] & MNT_DETACH != 0,
                    expire: a[1] & MNT_EXPIRE != 0,
                    no_follow: a[1] & UMOUNT_NOFOLLOW != 0,
                };
                self.vfs
                    .unmount_with(&self.creds(), &cwd, &path, how)
                    .map(|()| 0)
            }
            Call::Mknod => self.mknod(AT_FDCWD, a[0], a[1], a[2]),
            Call::Mknodat => self.mknod(a[0], a[1], a[2], a[3]),
            Call::RtSigpending => {
                // The set is 8 bytes; a larger size is refused as on Linux.
                if a[1] > 8 {
                    return Err(Errno::EINVAL);
                }
                let pending = self.thread.pending().to_le_bytes();
                self.memory().write(a[0], &pending[..a[1] as usize])?;
                Ok(0)
            }
            Call::Personality => {
                let old = self.group.personality.load(Ordering::Relaxed);
                // 0xffffffff asks without changing anything.
                if a[0] as u32 != u32::MAX {
                    self.group.personality.store(a[0] as u32, Ordering::Relaxed);
                }
                Ok(u64::from(old))
            }
            Call::Mkdir => self.mkdir(AT_FDCWD, a[0], a[1]),
            Call::Mkdirat => self.mkdir(a[0], a[1], a[2]),
            Call::Rmdir => self.unlink(AT_FDCWD, a[0], AT_REMOVEDIR),
            Call::Unlink => self.unlink(AT_FDCWD, a[0], 0),
            Call::Unlinkat => self.unlink(a[0], a[1], a[2]),
            Call::Readlink => self.readlink(AT_FDCWD, a[0], a[1], a[2]),
            Call::Readlinkat => self.readlink(a[0], a[1], a[2], a[3]),
            Call::Access => self.access(AT_FDCWD, a[0], a[1], 0),
            Call::Faccessat => self.access(a[0], a[1], a[2], 0),
            Call::Faccessat2 => self.access(a[0], a[1], a[2], a[3]),
            Call::Dup => Ok(self.files().copy_from(a[0], 0, false)? as u64),
            Call::Dup2 | Call::Dup3 => {
                // Flags first: Linux refuses bad ones before it looks at
                // the descriptors.
                if call == Call::Dup3 && a[2] & !abi::O_CLOEXEC != 0 {
                    return Err(Errno::EINVAL);
                }
                self.files().get(a[0])?;
                if a[0] == a[1] {
                    return if call == Call::Dup2 {
                        Ok(a[1])
                    } else {
                        Err(Errno::EINVAL)
                    };
                }
                let close_on_exec = call == Call::Dup3 && a[2] & abi::O_CLOEXEC != 0;
                self.files().copy(a[0], a[1] as usize, close_on_exec)?;
                Ok(a[1])
            }
            Call::Fcntl => self.fcntl(a[0], a[1], a[2]),
            Call::Ioctl => self.ioctl(a[0], a[1], a[2]),
            Call::Brk => Ok(self.memory().brk(a[0])),
            Call::Mmap => self.mmap(a[0], a[1], a[2], a[3], a[4], a[5]),
            Call::Munmap => self.memory().unmap(a[0], a[1]).map(|()| 0),
            Call::Mprotect => self
                .memory()
                .protect(a[0], a[1], Protection::from_bits(a[2]))
                .map(|()| 0),
            Call::Madvise => self.madvise(a[0], a[1], a[2]),
            Call::Mremap => {
                const MREMAP_MAYMOVE: u64 = 1;
                const MREMAP_FIXED: u64 = 2;
                const MREMAP_DONTUNMAP: u64 = 4;
                let (old, old_len, new_len, flags, new_address) = (a[0], a[1], a[2], a[3], a[4]);
                let may_move = flags & MREMAP_MAYMOVE != 0;
                let keep_old = flags & MREMAP_DONTUNMAP != 0;
                if flags & !(MREMAP_MAYMOVE | MREMAP_FIXED | MREMAP_DONTUNMAP) != 0
                    || flags & (MREMAP_FIXED | MREMAP_DONTUNMAP) != 0 && !may_move
                    || keep_old && old_len != new_len
                    || !old.is_multiple_of(4096)
                {
                    return Err(Errno::EINVAL);
                }
                let old_len = page_up(old_len).ok_or(Errno::EINVAL)?;
                let new_len = page_up(new_len)
                    .filter(|&len| len > 0)
                    .ok_or(Errno::EINVAL)?;
                // Duplicating a shared mapping (old_len 0) is not done.
                if old_len == 0 {
                    return Err(Errno::EINVAL);
                }
                let fixed = if flags & MREMAP_FIXED != 0 {
                    // Page aligned, and not overlapping the old range.
                    let overlaps = new_address < old + old_len && old < new_address + new_len;
                    if !new_address.is_multiple_of(4096) || overlaps {
                        return Err(Errno::EINVAL);
                    }
                    Some(new_address)
                } else {
                    None
                };
                self.memory()
                    .remap(old, old_len, new_len, may_move, fixed, keep_old)
            }
            Call::Mlock => self.mlock(a[0], a[1], 0, true),
            Call::Mlock2 => self.mlock(a[0], a[1], a[2], true),
            Call::Munlock => self.mlock(a[0], a[1], 0, false),
            Call::Mlockall => self.mlockall(a[0]),
            Call::Munlockall => {
                self.memory().unlock_all();
                Ok(0)
            }
            Call::Mincore => self.mincore(a[0], a[1], a[2]),
            Call::Fadvise64 => {
                let file = self.files().get(a[0])?;
                if file.metadata().kind == FileType::Fifo {
                    return Err(Errno::ESPIPE);
                }
                // The advice is taken and changes nothing: there is no
                // page cache to read ahead into or to drop from.
                if file.vfs().is_none() || (a[2] as i64) < 0 || a[3] > 5 {
                    return Err(Errno::EINVAL);
                }
                Ok(0)
            }
            Call::Uname => {
                let mut name = [0u8; 6 * 65];
                // UNAME26: programs that cannot parse a version above 2.6
                // see 6.6 as 2.6.66, as Linux shows them.
                let release = if self.group.personality.load(Ordering::Relaxed) & UNAME26 != 0 {
                    "2.6.66-kestrel"
                } else {
                    abi::RELEASE
                };
                // The names are the UTS namespace's.
                let names = self.shared.namespaces().uts.names();
                let host = names.host.unwrap_or_else(|| String::from("kestrel"));
                let domain = names.domain.unwrap_or_else(|| String::from("(none)"));
                let fields = [
                    "Linux",
                    host.as_str(),
                    release,
                    "#1 SMP",
                    abi::MACHINE_NAME,
                    domain.as_str(),
                ];
                for (index, field) in fields.iter().enumerate() {
                    name[65 * index..65 * index + field.len()].copy_from_slice(field.as_bytes());
                }
                self.memory().write(a[0], &name)?;
                Ok(0)
            }
            // As the process's PID namespace numbers them; a parent outside
            // it is 0.
            Call::Getpid => Ok(u64::from(self.local_id(self.shared.pid))),
            Call::Gettid => Ok(u64::from(self.local_id(self.thread.tid))),
            Call::Getppid => Ok(u64::from(self.local_id(self.shared.parent_pid()))),
            // User and group IDs as the process's user namespace shows
            // them, and taken in its terms (one it maps nothing for is
            // EINVAL).
            Call::Getuid => Ok(u64::from(self.shown_id(self.shared.ids().ruid, false))),
            Call::Geteuid => Ok(u64::from(self.shown_id(self.shared.ids().euid, false))),
            Call::Getgid => Ok(u64::from(self.shown_id(self.shared.ids().rgid, true))),
            Call::Getegid => Ok(u64::from(self.shown_id(self.shared.ids().egid, true))),
            Call::Setuid => {
                let uid = self.real_id(a[0], false)?;
                self.shared.with_ids(|ids| ids.setuid(uid)).map(|()| 0)
            }
            Call::Setgid => {
                let gid = self.real_id(a[0], true)?;
                self.shared.with_ids(|ids| ids.setgid(gid)).map(|()| 0)
            }
            Call::Setreuid => {
                let (r, e) = (self.real_id(a[0], false)?, self.real_id(a[1], false)?);
                self.shared.with_ids(|ids| ids.setreuid(r, e)).map(|()| 0)
            }
            Call::Setregid => {
                let (r, e) = (self.real_id(a[0], true)?, self.real_id(a[1], true)?);
                self.shared.with_ids(|ids| ids.setregid(r, e)).map(|()| 0)
            }
            Call::Setresuid => {
                let (r, e, s) = (
                    self.real_id(a[0], false)?,
                    self.real_id(a[1], false)?,
                    self.real_id(a[2], false)?,
                );
                self.shared
                    .with_ids(|ids| ids.setresuid(r, e, s))
                    .map(|()| 0)
            }
            Call::Setresgid => {
                let (r, e, s) = (
                    self.real_id(a[0], true)?,
                    self.real_id(a[1], true)?,
                    self.real_id(a[2], true)?,
                );
                self.shared
                    .with_ids(|ids| ids.setresgid(r, e, s))
                    .map(|()| 0)
            }
            Call::Getresuid | Call::Getresgid => {
                let ids = self.shared.ids();
                let gid = call == Call::Getresgid;
                let values = if !gid {
                    [ids.ruid, ids.euid, ids.suid]
                } else {
                    [ids.rgid, ids.egid, ids.sgid]
                }
                .map(|id| self.shown_id(id, gid));
                for (address, value) in a[..3].iter().zip(values) {
                    self.memory().write(*address, &value.to_le_bytes())?;
                }
                Ok(0)
            }
            // setfsuid cannot fail; an ID with no mapping changes nothing.
            Call::Setfsuid => {
                let uid = self.real_id(a[0], false).unwrap_or(u32::MAX);
                let old = self.shared.with_ids(|ids| ids.setfsuid(uid));
                Ok(u64::from(self.shown_id(old, false)))
            }
            Call::Setfsgid => {
                let gid = self.real_id(a[0], true).unwrap_or(u32::MAX);
                let old = self.shared.with_ids(|ids| ids.setfsgid(gid));
                Ok(u64::from(self.shown_id(old, true)))
            }
            Call::Getgroups => {
                let groups: Vec<u32> = self
                    .shared
                    .ids()
                    .groups
                    .iter()
                    .map(|&group| self.shown_id(group, true))
                    .collect();
                if a[0] == 0 {
                    return Ok(groups.len() as u64);
                }
                if (a[0] as i32) < groups.len() as i32 {
                    return Err(Errno::EINVAL);
                }
                let bytes: Vec<u8> = groups
                    .iter()
                    .flat_map(|group| group.to_le_bytes())
                    .collect();
                self.memory().write(a[1], &bytes)?;
                Ok(groups.len() as u64)
            }
            Call::Setgroups => {
                let count = a[0] as i32;
                if count < 0 || count as usize > crate::credentials::GROUPS_MAX {
                    return Err(Errno::EINVAL);
                }
                let mut bytes = alloc::vec![0u8; count as usize * 4];
                self.memory().read(a[1], &mut bytes)?;
                // Not in a user namespace that denies it (EPERM).
                if !self.shared.namespaces().user.setgroups_allowed() {
                    return Err(Errno::EPERM);
                }
                let groups = bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|chunk| {
                        let group = u32::from_le_bytes(*chunk);
                        self.real_id(u64::from(group), true)
                    })
                    .collect::<Result<Vec<u32>>>()?;
                self.shared
                    .with_ids(|ids| ids.setgroups(groups))
                    .map(|()| 0)
            }
            Call::SetTidAddress => {
                self.clear_tid = a[0];
                Ok(u64::from(self.local_id(self.thread.tid)))
            }
            Call::Futex => self.futex(a),
            Call::Msync => {
                const MS_ASYNC: u64 = 1;
                const MS_INVALIDATE: u64 = 2;
                const MS_SYNC: u64 = 4;
                let flags = a[2];
                if flags & !(MS_ASYNC | MS_INVALIDATE | MS_SYNC) != 0
                    || !a[0].is_multiple_of(4096)
                    || flags & (MS_ASYNC | MS_SYNC) == MS_ASYNC | MS_SYNC
                {
                    return Err(Errno::EINVAL);
                }
                let end = a[0]
                    .checked_add(a[1])
                    .and_then(page_up)
                    .ok_or(Errno::ENOMEM)?;
                let memory = self.memory();
                if !memory.covers(a[0], end) {
                    return Err(Errno::ENOMEM);
                }
                // Locked pages cannot be thrown away to be read again.
                if flags & MS_INVALIDATE != 0
                    && memory.kinds(a[0], end).iter().any(|kind| kind.locked)
                {
                    return Err(Errno::EBUSY);
                }
                memory.write_back(a[0], end).map(|()| 0)
            }
            Call::Eventfd | Call::Eventfd2 => {
                const EFD_SEMAPHORE: u64 = 1;
                let flags = if call == Call::Eventfd2 { a[1] } else { 0 };
                let file = Arc::new(EventFd::new(a[0] & 0xffff_ffff, flags & EFD_SEMAPHORE != 0));
                self.add_file(file, flags)
            }
            Call::Signalfd | Call::Signalfd4 => {
                const SFD_NONBLOCK: u64 = abi::O_NONBLOCK;
                const SFD_CLOEXEC: u64 = abi::O_CLOEXEC;
                let flags = if call == Call::Signalfd4 { a[3] } else { 0 };
                if a[2] != 8 || flags & !(SFD_NONBLOCK | SFD_CLOEXEC) != 0 {
                    return Err(Errno::EINVAL);
                }
                let mut mask = [0u8; 8];
                self.memory().read(a[1], &mut mask)?;
                let mask = u64::from_le_bytes(mask);
                if a[0] as i32 == -1 {
                    return self.add_file(Arc::new(events::SignalFd::new(mask)), flags);
                }
                // An existing one: a new mask.
                let file = self.files().get(a[0])?;
                file.signalfd().ok_or(Errno::EINVAL)?.set_mask(mask);
                Ok(a[0])
            }
            Call::TimerfdCreate => {
                // CLOCK_REALTIME and CLOCK_REALTIME_ALARM count from the
                // epoch; the others from boot.
                // A time namespace's clocks run ahead of the kernel's.
                let shift = if matches!(a[0], 0 | 8) {
                    realtime_base().as_nanos() as i64
                } else {
                    self.clock_offset(a[0])
                };
                if !matches!(a[0], 0 | 1 | 7 | 8 | 9)
                    || a[1] & !(abi::O_CLOEXEC | abi::O_NONBLOCK) != 0
                {
                    return Err(Errno::EINVAL);
                }
                self.add_file(Arc::new(TimerFd::new(shift)), a[1])
            }
            Call::TimerfdSettime => {
                const TFD_TIMER_ABSTIME: u64 = 1;
                const TFD_TIMER_CANCEL_ON_SET: u64 = 2;
                if a[1] & !(TFD_TIMER_ABSTIME | TFD_TIMER_CANCEL_ON_SET) != 0 {
                    return Err(Errno::EINVAL);
                }
                let (interval, value) = (
                    self.timespec(a[2])?,
                    self.timespec(user_address(a[2], 16)?)?,
                );
                let file = self.files().get(a[0])?;
                let timer = file.as_timer().ok_or(Errno::EINVAL)?;
                let old = timer.set(value, interval, a[1] & TFD_TIMER_ABSTIME != 0);
                if a[3] != 0 {
                    self.write_itimerspec(a[3], old)?;
                }
                Ok(0)
            }
            Call::TimerfdGettime => {
                let file = self.files().get(a[0])?;
                let now = file.as_timer().ok_or(Errno::EINVAL)?.get();
                self.write_itimerspec(a[1], now).map(|()| 0)
            }
            Call::EpollCreate | Call::EpollCreate1 => {
                if call == Call::EpollCreate && a[0] as i32 <= 0 {
                    return Err(Errno::EINVAL);
                }
                let flags = if call == Call::EpollCreate1 { a[0] } else { 0 };
                if flags & !abi::O_CLOEXEC != 0 {
                    return Err(Errno::EINVAL);
                }
                self.add_file(Arc::new(Epoll::new()), flags)
            }
            Call::EpollCtl => {
                let set = self.files().get(a[0])?;
                let target = self.files().get(a[2])?;
                // Files of a file system are always ready: Linux refuses to
                // watch them (EPERM).
                if target.vfs().is_some()
                    && matches!(
                        target.metadata().kind,
                        FileType::Regular | FileType::Directory
                    )
                {
                    return Err(Errno::EPERM);
                }
                let (events, data) = if a[1] == 2 {
                    (0, 0)
                } else {
                    self.read_epoll_event(a[3])?
                };
                set.epoll()
                    .ok_or(Errno::EINVAL)?
                    .control(a[1], a[2] as usize, target, events, data)
                    .map(|()| 0)
            }
            Call::EpollWait | Call::EpollPwait => {
                let timeout = (a[3] as i32 >= 0).then(|| Duration::from_millis(a[3] as i32 as u64));
                if call == Call::EpollPwait && a[4] != 0 {
                    let mut mask = [0u8; 8];
                    self.memory().read(a[4], &mut mask)?;
                    self.restore_mask = Some(self.thread.blocked());
                    self.thread.set_blocked(u64::from_le_bytes(mask));
                }
                let max = a[2] as i32;
                if max <= 0 || max > 65536 {
                    return Err(Errno::EINVAL);
                }
                let set = self.files().get(a[0])?;
                let found = set
                    .epoll()
                    .ok_or(Errno::EINVAL)?
                    .wait(max as usize, timeout)?;
                for (index, (events, data)) in found.iter().enumerate() {
                    self.write_epoll_event(a[1], index, *events, *data)?;
                }
                Ok(found.len() as u64)
            }
            // A thread's CPUs, as the scheduler keeps them.
            Call::SchedGetaffinity => {
                let cpus = kestrel_core::cpu::online_count().min(64);
                // Room for every CPU, in whole longs, as Linux wants.
                if (a[1] as usize) * 8 < cpus || !a[1].is_multiple_of(8) {
                    return Err(Errno::EINVAL);
                }
                let (_, task) = self.affinity_thread(a[0])?;
                let every = u64::MAX >> (64 - cpus.max(1));
                let set = task.map_or(0, |task| kestrel_sched::affinity(&task));
                let set = if set == 0 { every } else { set & every };
                self.memory().write(a[2], &set.to_le_bytes())?;
                Ok(8)
            }
            Call::SchedSetaffinity => {
                let cpus = kestrel_core::cpu::online_count().min(64);
                let mut mask = alloc::vec![0u8; (a[1] as usize).min(128)];
                self.memory().read(a[2], &mut mask)?;
                let (target, task) = self.affinity_thread(a[0])?;
                let mut set = 0u64;
                for cpu in 0..cpus {
                    if mask
                        .get(cpu / 8)
                        .is_some_and(|byte| byte >> (cpu % 8) & 1 != 0)
                    {
                        set |= 1 << cpu;
                    }
                }
                // None of the CPUs that are online.
                if set == 0 {
                    return Err(Errno::EINVAL);
                }
                // Another user's process takes privilege (CAP_SYS_NICE).
                let (mine, theirs) = (self.shared.ids(), target.ids());
                if mine.euid != 0 && mine.euid != theirs.euid && mine.euid != theirs.ruid {
                    return Err(Errno::EPERM);
                }
                let every = u64::MAX >> (64 - cpus.max(1));
                if let Some(task) = task {
                    kestrel_sched::set_affinity(&task, if set == every { 0 } else { set });
                }
                Ok(0)
            }
            Call::SchedSetscheduler | Call::SchedSetparam => {
                if (a[0] as i32) < 0 || a[if call == Call::SchedSetparam { 1 } else { 2 }] == 0 {
                    return Err(Errno::EINVAL);
                }
                let target = self.affinity_target(a[0])?;
                let (policy_word, param) = if call == Call::SchedSetscheduler {
                    (a[1], a[2])
                } else {
                    (u64::from(target.controls().scheduling.policy), a[1])
                };
                let mut raw = [0u8; 4];
                self.memory().read(param, &mut raw)?;
                const RESET_ON_FORK: u64 = 0x4000_0000;
                let scheduling = family::Scheduling {
                    policy: (policy_word & !RESET_ON_FORK) as u32,
                    priority: u32::from_le_bytes(raw),
                    flags: if policy_word & RESET_ON_FORK != 0 {
                        family::SCHED_RESET_ON_FORK
                    } else {
                        0
                    },
                    ..Default::default()
                };
                // SCHED_DEADLINE only through sched_setattr.
                if scheduling.policy == SCHED_DEADLINE {
                    return Err(Errno::EINVAL);
                }
                self.set_scheduling(&target, scheduling).map(|()| 0)
            }
            Call::SchedGetscheduler => {
                if (a[0] as i32) < 0 {
                    return Err(Errno::EINVAL);
                }
                let scheduling = self.affinity_target(a[0])?.controls().scheduling;
                let reset = if scheduling.flags & family::SCHED_RESET_ON_FORK != 0 {
                    0x4000_0000
                } else {
                    0
                };
                Ok(u64::from(scheduling.policy) | reset)
            }
            Call::SchedGetparam => {
                if (a[0] as i32) < 0 || a[1] == 0 {
                    return Err(Errno::EINVAL);
                }
                let scheduling = self.affinity_target(a[0])?.controls().scheduling;
                self.memory()
                    .write(a[1], &scheduling.priority.to_le_bytes())?;
                Ok(0)
            }
            Call::SchedGetPriorityMax | Call::SchedGetPriorityMin => match a[0] as u32 {
                SCHED_FIFO | SCHED_RR => Ok(if call == Call::SchedGetPriorityMax {
                    99
                } else {
                    1
                }),
                SCHED_OTHER | SCHED_BATCH | SCHED_IDLE | SCHED_DEADLINE => Ok(0),
                _ => Err(Errno::EINVAL),
            },
            Call::SchedRrGetInterval => {
                if (a[0] as i32) < 0 {
                    return Err(Errno::EINVAL);
                }
                let scheduling = self.affinity_target(a[0])?.controls().scheduling;
                // A round-robin task's slice is 100 ms, as Linux's
                // default; a FIFO task has none; others get a tick's worth.
                let slice = match scheduling.policy {
                    SCHED_RR => Duration::from_millis(100),
                    SCHED_FIFO => Duration::ZERO,
                    _ => Duration::from_millis(4),
                };
                let mut out = [0u8; 16];
                out[..8].copy_from_slice(&slice.as_secs().to_le_bytes());
                out[8..].copy_from_slice(&u64::from(slice.subsec_nanos()).to_le_bytes());
                self.memory().write(a[1], &out)?;
                Ok(0)
            }
            Call::SchedSetattr => self.sched_setattr(a[0], a[1], a[2]),
            Call::SchedGetattr => self.sched_getattr(a[0], a[1], a[2], a[3]),
            Call::Getcpu => {
                // The node is 0: one memory node.
                if a[0] != 0 {
                    let cpu = kestrel_core::cpu::current_id() as u32;
                    self.memory().write(a[0], &cpu.to_le_bytes())?;
                }
                if a[1] != 0 {
                    self.memory().write(a[1], &0u32.to_le_bytes())?;
                }
                Ok(0)
            }
            // The list's head is `struct robust_list_head`: 24 bytes.
            Call::SetRobustList => {
                if a[1] != 24 {
                    return Err(Errno::EINVAL);
                }
                self.thread.robust_list.store(a[0], Ordering::Relaxed);
                Ok(0)
            }
            Call::GetRobustList => {
                let thread = if a[0] as u32 == 0 {
                    self.thread.clone()
                } else {
                    self.find_thread_local(a[0] as u32).ok_or(Errno::ESRCH)?
                };
                // Another user's thread's list is not to be read
                // (PTRACE_MODE_READ).
                let theirs = thread.process().ok_or(Errno::ESRCH)?.ids();
                let mine = self.shared.ids();
                if mine.euid != 0 && mine.euid != theirs.euid && mine.euid != theirs.ruid {
                    return Err(Errno::EPERM);
                }
                let head = thread.robust_list.load(Ordering::Relaxed);
                self.memory().write(a[1], &head.to_le_bytes())?;
                self.memory().write(a[2], &24u64.to_le_bytes())?;
                Ok(0)
            }
            Call::RtSigaction => {
                if a[3] != 8 {
                    return Err(Errno::EINVAL);
                }
                let number = u8::try_from(a[0])
                    .ok()
                    .filter(|&number| (1..=signal::NSIG).contains(&number))
                    .ok_or(Errno::EINVAL)?;
                let slot = usize::from(number - 1);
                // The new action is read before the old one is written:
                // they may be the same memory.
                let new = if a[1] != 0 {
                    if signal::bit(number) & signal::UNBLOCKABLE != 0 {
                        return Err(Errno::EINVAL);
                    }
                    let mut bytes = [0u8; Action::SIZE];
                    self.memory().read(a[1], &mut bytes)?;
                    Some(Action::from_bytes(&bytes))
                } else {
                    None
                };
                if a[2] != 0 {
                    let action = self.group.actions.lock()[slot];
                    self.memory().write(a[2], &action.to_bytes())?;
                }
                if let Some(action) = new {
                    self.group.actions.lock()[slot] = action;
                    self.actions_changed();
                }
                Ok(0)
            }
            Call::RtSigprocmask => {
                if a[3] != 8 {
                    return Err(Errno::EINVAL);
                }
                let old = self.thread.blocked();
                // Read first: the new set and the old may be one buffer.
                let new = if a[1] != 0 {
                    let mut bytes = [0u8; 8];
                    self.memory().read(a[1], &mut bytes)?;
                    let set = u64::from_le_bytes(bytes);
                    Some(match a[0] {
                        0 => old | set,
                        1 => old & !set,
                        2 => set,
                        _ => return Err(Errno::EINVAL),
                    })
                } else {
                    None
                };
                if a[2] != 0 {
                    self.memory().write(a[2], &old.to_le_bytes())?;
                }
                if let Some(new) = new {
                    self.thread.set_blocked(new);
                }
                Ok(0)
            }
            Call::RtSigsuspend => {
                if a[1] != 8 {
                    return Err(Errno::EINVAL);
                }
                let mut bytes = [0u8; 8];
                self.memory().read(a[0], &mut bytes)?;
                self.restore_mask = Some(self.thread.blocked());
                self.thread.set_blocked(u64::from_le_bytes(bytes));
                self.wait_for_signal();
                Err(Errno::EINTR)
            }
            Call::Pause => {
                self.wait_for_signal();
                Err(Errno::EINTR)
            }
            Call::Sigaltstack => self.sigaltstack(a[0], a[1]),
            Call::Fork => self.fork(u64::from(signal::SIGCHLD), 0, 0, 0, 0),
            // As Linux: CLONE_VM | CLONE_VFORK | SIGCHLD. The memory is
            // a copy, not shared, but the parent waits as it does there.
            Call::Vfork => self.fork(0x4000 | 0x100 | u64::from(signal::SIGCHLD), 0, 0, 0, 0),
            Call::Clone3 => self.clone3(a[0], a[1]),
            Call::PidfdOpen => self.pidfd_open(a[0], a[1]),
            Call::PidfdSendSignal => self.pidfd_send_signal(a[0], a[1], a[2], a[3]),
            Call::PidfdGetfd => self.pidfd_getfd(a[0], a[1], a[2]),
            #[cfg(not(target_arch = "aarch64"))]
            Call::Clone => self.fork(a[0], a[1], a[2], a[3], a[4]),
            #[cfg(target_arch = "aarch64")]
            Call::Clone => self.fork(a[0], a[1], a[2], a[4], a[3]),
            Call::Execve => self.exec(a[0], a[1], a[2]),
            Call::Execveat => self.exec_at(a[0], a[1], a[2], a[3], a[4]),
            Call::Wait4 => {
                use family::{WCONTINUED, WEXITED, WNOHANG, WSTOPPED};
                // WNOHANG, WUNTRACED, WCONTINUED, __WNOTHREAD, __WALL,
                // __WCLONE.
                let options = a[2] as u32;
                if options & !(WNOHANG | WSTOPPED | WCONTINUED | THREAD_OPTIONS) != 0 {
                    return Err(Errno::EINVAL);
                }
                // The lowest pid has no negation, as on Linux.
                if a[0] as i32 == i32::MIN {
                    return Err(Errno::ESRCH);
                }
                let which = self.global_which(i64::from(a[0] as i32))?;
                match self.shared.wait(which, options | WEXITED)? {
                    None => Ok(0),
                    Some((pid, _, event)) => {
                        let pid = self.local_id(pid);
                        if a[1] != 0 {
                            self.memory().write(a[1], &event.status().to_le_bytes())?;
                        }
                        if a[3] != 0 {
                            self.memory().write(a[3], &[0; 144])?;
                        }
                        Ok(u64::from(pid))
                    }
                }
            }
            Call::Waitid => self.waitid(a[0], a[1], a[2], a[3] as u32, a[4]),
            Call::Prctl => self.prctl(a),
            Call::Splice => self.splice(a),
            Call::MqOpen => self.mq_open(a[0], a[1], a[2], a[3]),
            Call::MqUnlink => {
                let name = self.path(a[0])?;
                crate::mqueue::unlink(&self.ipc(), &name, &self.shared.ids()).map(|()| 0)
            }
            Call::MqTimedsend => {
                // In Linux's order: the timeout, the priority, the
                // descriptor, then the rest.
                let deadline = self.mq_deadline(a[4])?;
                if a[3] >= u64::from(crate::mqueue::PRIO_MAX) {
                    return Err(Errno::EINVAL);
                }
                let file = self.files().get(a[0])?;
                let queue = file.message_queue().ok_or(Errno::EBADF)?;
                let mut message = alloc::vec![0u8; (a[2] as usize).min(io::MAX_TRANSFER)];
                self.memory().read(a[1], &mut message)?;
                if (a[2] as usize) > message.len() {
                    return Err(Errno::EMSGSIZE);
                }
                let sender = (self.shared.pid, self.shared.ids().ruid);
                queue
                    .send(&message, a[3] as u32, || Ok(deadline), sender)
                    .map(|()| 0)
            }
            Call::MqTimedreceive => {
                let deadline = self.mq_deadline(a[4])?;
                let file = self.files().get(a[0])?;
                let queue = file.message_queue().ok_or(Errno::EBADF)?;
                let mut buffer = alloc::vec![0u8; (a[2] as usize).min(io::MAX_TRANSFER)];
                let (len, priority) = queue.receive(&mut buffer, || Ok(deadline))?;
                self.memory().write(a[1], &buffer[..len])?;
                if a[3] != 0 {
                    self.memory().write(a[3], &priority.to_le_bytes())?;
                }
                Ok(len as u64)
            }
            Call::MqNotify => {
                const SIGEV_SIGNAL: i32 = 0;
                const SIGEV_NONE: i32 = 1;
                // The request is checked before the descriptor, as on
                // Linux.
                let notification = if a[1] == 0 {
                    None
                } else {
                    // struct sigevent: the value, the signal, how.
                    let mut event = [0u8; 16];
                    self.memory().read(a[1], &mut event)?;
                    let value = u64::from_le_bytes(event[..8].try_into().expect("8 bytes"));
                    let number = i32::from_le_bytes(event[8..12].try_into().expect("4 bytes"));
                    let how = i32::from_le_bytes(event[12..].try_into().expect("4 bytes"));
                    let signal = match how {
                        SIGEV_NONE => None,
                        SIGEV_SIGNAL if (1..=i32::from(signal::NSIG)).contains(&number) => {
                            Some((number as u8, value))
                        }
                        // SIGEV_THREAD needs a netlink socket, which
                        // Kestrel has not.
                        _ => return Err(Errno::EINVAL),
                    };
                    Some(crate::mqueue::Notification {
                        pid: self.shared.pid,
                        signal,
                    })
                };
                let file = self.files().get(a[0])?;
                let queue = file.message_queue().ok_or(Errno::EBADF)?;
                queue.notify(self.shared.pid, notification).map(|()| 0)
            }
            Call::MqGetsetattr => {
                let file = self.files().get(a[0])?;
                let queue = file.message_queue().ok_or(Errno::EBADF)?;
                let new = if a[1] != 0 {
                    let mut raw = [0u8; 8];
                    self.memory().read(a[1], &mut raw)?;
                    let flags = u64::from_le_bytes(raw);
                    if flags & !abi::O_NONBLOCK != 0 {
                        return Err(Errno::EINVAL);
                    }
                    Some(flags & abi::O_NONBLOCK != 0)
                } else {
                    None
                };
                if a[2] != 0 {
                    let mut out = [0u8; 64];
                    for (index, value) in queue.attributes().iter().enumerate() {
                        out[index * 8..index * 8 + 8].copy_from_slice(&value.to_le_bytes());
                    }
                    self.memory().write(a[2], &out)?;
                }
                if let Some(nonblocking) = new {
                    queue.nonblocking.store(nonblocking, Ordering::Relaxed);
                }
                Ok(0)
            }
            Call::Tee => self.tee(a[0], a[1], a[2], a[3]),
            Call::Vmsplice => self.vmsplice(a[0], a[1], a[2], a[3]),
            Call::CopyFileRange => self.copy_file_range(a),
            Call::Reboot => {
                const MAGIC1: u32 = 0xfee1_dead;
                const MAGIC2: [u32; 4] = [672_274_793, 85_072_278, 369_367_448, 537_993_216];
                const CMD_RESTART: u32 = 0x0123_4567;
                const CMD_HALT: u32 = 0xcdef_0123;
                const CMD_CAD_ON: u32 = 0x89ab_cdef;
                const CMD_CAD_OFF: u32 = 0;
                const CMD_POWER_OFF: u32 = 0x4321_fedc;
                const CMD_RESTART2: u32 = 0xa1b2_c3d4;
                // CAP_SYS_BOOT.
                if self.shared.ids().euid != 0 {
                    return Err(Errno::EPERM);
                }
                let (magic1, magic2, cmd) = (a[0] as u32, a[1] as u32, a[2] as u32);
                if magic1 != MAGIC1 || !MAGIC2.contains(&magic2) {
                    return Err(Errno::EINVAL);
                }
                // reboot_pid_ns: in a namespace of its own, the request
                // ends the namespace's first process instead.
                if self.pid_namespace().level() > 0 {
                    let number = match cmd {
                        CMD_RESTART | CMD_RESTART2 => signal::SIGHUP,
                        CMD_POWER_OFF | CMD_HALT => signal::SIGINT,
                        _ => return Err(Errno::EINVAL),
                    };
                    family::kill(&self.shared, 1, number)?;
                    return Ok(0);
                }
                match cmd {
                    CMD_RESTART => kernel::reboot::kernel_restart(None),
                    CMD_RESTART2 => {
                        // The command, up to 255 bytes or its end.
                        let mut command = Vec::new();
                        let mut byte = [0u8];
                        while command.len() < 255 {
                            self.memory()
                                .read(a[3] + command.len() as u64, &mut byte)
                                .map_err(|_| Errno::EFAULT)?;
                            if byte[0] == 0 {
                                break;
                            }
                            command.push(byte[0]);
                        }
                        let command = String::from_utf8_lossy(&command).into_owned();
                        kernel::reboot::kernel_restart(Some(&command))
                    }
                    CMD_HALT => kernel::reboot::kernel_halt(),
                    CMD_POWER_OFF => kernel::reboot::kernel_power_off(),
                    // Ctrl-Alt-Del is the console's business, which has
                    // none: either setting is taken.
                    CMD_CAD_ON | CMD_CAD_OFF => Ok(0),
                    _ => Err(Errno::EINVAL),
                }
            }
            Call::Sethostname | Call::Setdomainname => {
                const NAME_MAX: u64 = 64;
                if self.shared.ids().euid != 0 {
                    return Err(Errno::EPERM);
                }
                if a[1] as i64 > NAME_MAX as i64 || (a[1] as i64) < 0 {
                    return Err(Errno::EINVAL);
                }
                let mut name = alloc::vec![0u8; a[1] as usize];
                self.memory().read(a[0], &mut name)?;
                let name = String::from_utf8_lossy(&name).into_owned();
                self.shared.namespaces().uts.set_names(|names| {
                    if call == Call::Sethostname {
                        names.host = Some(name);
                    } else {
                        names.domain = Some(name);
                    }
                });
                Ok(0)
            }
            Call::Flock => {
                const LOCK_SH: u64 = 1;
                const LOCK_EX: u64 = 2;
                const LOCK_NB: u64 = 4;
                const LOCK_UN: u64 = 8;
                let file = self.files().get(a[0])?;
                let write = match a[1] & !LOCK_NB {
                    LOCK_SH => Some(false),
                    LOCK_EX => Some(true),
                    LOCK_UN => None,
                    _ => return Err(Errno::EINVAL),
                };
                // Whole-file locks of the open file description, apart
                // from fcntl's (Linux keeps the two kinds apart): a key of
                // their own. They go when the description does.
                if file.vfs().is_none() {
                    // Only files of the VFS let their locks go when they
                    // close; others are taken as locked, alone.
                    return Ok(0);
                }
                let metadata = file.metadata();
                let key = (metadata.device | 1 << 63, metadata.inode);
                let owner = locks::Owner::Description(Arc::as_ptr(&file) as *const u8 as usize);
                locks::set(key, owner, 0, u64::MAX, write, a[1] & LOCK_NB == 0).map(|()| 0)
            }
            Call::Kill => {
                family::kill(&self.shared, i64::from(a[0] as i32), a[1] as u8).map(|()| 0)
            }
            // To one thread.
            Call::Tkill | Call::Tgkill => {
                let (group, tid, number) = if call == Call::Tkill {
                    (None, a[0], a[1])
                } else {
                    (Some(a[0]), a[1], a[2])
                };
                if tid as i32 <= 0 || group.is_some_and(|group| group as i32 <= 0) {
                    return Err(Errno::EINVAL);
                }
                let thread = self.find_thread_local(tid as u32).ok_or(Errno::ESRCH)?;
                let process = thread.process().ok_or(Errno::ESRCH)?;
                if group.is_some_and(|group| group as u32 != self.local_id(process.pid)) {
                    return Err(Errno::ESRCH);
                }
                if number > u64::from(signal::NSIG) {
                    return Err(Errno::EINVAL);
                }
                let me = self.shared.ids();
                if !me.may_signal(&process.ids()) {
                    return Err(Errno::EPERM);
                }
                // Signal 0 only checks.
                if number == 0 {
                    return Ok(0);
                }
                let queued = thread.send_info(signal::SigInfo::from_process(
                    number as u8,
                    signal::SI_TKILL,
                    self.shared.pid,
                    me.ruid,
                ));
                if queued { Ok(0) } else { Err(Errno::EAGAIN) }
            }
            Call::RtSigqueueinfo | Call::RtTgsigqueueinfo => {
                let (group, tid, number, address) = if call == Call::RtSigqueueinfo {
                    (a[0], None, a[1], a[2])
                } else {
                    (a[0], Some(a[1]), a[2], a[3])
                };
                if number == 0 || number > u64::from(signal::NSIG) {
                    return Err(Errno::EINVAL);
                }
                let mut bytes = [0u8; 128];
                self.memory().read(address, &mut bytes)?;
                let info = signal::SigInfo::from_bytes(number as u8, &bytes);
                // A thread's ID names its process too.
                let target = self
                    .find_local(group as u32)
                    .or_else(|| self.find_thread_local(group as u32)?.process())
                    .ok_or(Errno::ESRCH)?;
                // Only the kernel and a process itself may claim a code of
                // kill or tkill, as on Linux.
                if (info.code >= 0 || info.code == signal::SI_TKILL)
                    && target.pid != self.shared.pid
                {
                    return Err(Errno::EPERM);
                }
                if !self.shared.ids().may_signal(&target.ids()) {
                    return Err(Errno::EPERM);
                }
                let queued = match tid {
                    None => target.send_info(info),
                    Some(tid) => {
                        let thread = self.find_thread_local(tid as u32).ok_or(Errno::ESRCH)?;
                        if thread
                            .process()
                            .is_none_or(|process| process.pid != target.pid)
                        {
                            return Err(Errno::ESRCH);
                        }
                        thread.send_info(info)
                    }
                };
                if queued { Ok(0) } else { Err(Errno::EAGAIN) }
            }
            Call::RtSigtimedwait => {
                if a[3] != 8 {
                    return Err(Errno::EINVAL);
                }
                let mut set = [0u8; 8];
                self.memory().read(a[0], &mut set)?;
                let wanted = u64::from_le_bytes(set) & !signal::UNBLOCKABLE;
                let deadline = if a[2] == 0 {
                    None
                } else {
                    Some(time::now().saturating_add(self.timespec(a[2])?))
                };
                loop {
                    if let Some(info) = self.thread.take_signal_in(wanted) {
                        if a[1] != 0 {
                            let info =
                                crate::namespace::info_seen_in(info, &self.shared.namespaces());
                            self.memory().write(a[1], &info.to_bytes())?;
                        }
                        return Ok(u64::from(info.number));
                    }
                    // Another signal the thread takes ends the wait.
                    if self.thread.interrupted() {
                        return Err(Errno::EINTR);
                    }
                    match deadline {
                        None => kestrel_core::task::park(),
                        Some(deadline) => {
                            let left = deadline.saturating_sub(time::now());
                            if left.is_zero() {
                                return Err(Errno::EAGAIN);
                            }
                            kestrel_sched::park_timeout(left);
                        }
                    }
                }
            }
            Call::Pipe | Call::Pipe2 => {
                let flags = if call == Call::Pipe2 { a[1] } else { 0 };
                let close_on_exec = flags & abi::O_CLOEXEC != 0;
                let (reader, writer) = crate::pipe::pipe();
                let read_fd = self.files().add(reader, close_on_exec)?;
                // Bound first: a guard in a `match` scrutinee would live
                // through the arms, which lock the table again.
                let added = self.files().add(writer, close_on_exec);
                let write_fd = match added {
                    Ok(fd) => fd,
                    Err(error) => {
                        let _ = self.files().close(read_fd as u64);
                        return Err(error);
                    }
                };
                let nonblocking = flags & abi::O_NONBLOCK != 0;
                self.files().set_nonblocking(read_fd as u64, nonblocking)?;
                self.files().set_nonblocking(write_fd as u64, nonblocking)?;
                let mut bytes = [0u8; 8];
                bytes[..4].copy_from_slice(&(read_fd as i32).to_le_bytes());
                bytes[4..].copy_from_slice(&(write_fd as i32).to_le_bytes());
                self.memory().write(a[0], &bytes)?;
                Ok(0)
            }
            Call::Setpgid => {
                if (a[1] as i32) < 0 {
                    return Err(Errno::EINVAL);
                }
                let target = match a[0] as u32 {
                    0 => self.shared.clone(),
                    pid => self
                        .find_local(pid)
                        .filter(|target| {
                            target.pid == self.shared.pid || self.shared.is_parent_of(target)
                        })
                        .ok_or(Errno::ESRCH)?,
                };
                // A child: in the caller's session, and not since execve.
                if target.pid != self.shared.pid {
                    if target.session() != self.shared.session() {
                        return Err(Errno::EPERM);
                    }
                    if target.executed.load(Ordering::Relaxed) {
                        return Err(Errno::EACCES);
                    }
                }
                // Into an existing group of the same session, or a new one
                // of its own.
                let group = if a[1] == 0 {
                    target.pid
                } else {
                    self.global_id(a[1] as u32).ok_or(Errno::EPERM)?
                };
                let session = self.shared.session();
                if group != target.pid
                    && !family::all()
                        .iter()
                        .any(|process| process.group() == group && process.session() == session)
                {
                    return Err(Errno::EPERM);
                }
                target.set_group(group).map(|()| 0)
            }
            Call::Getpgid => match a[0] as u32 {
                0 => Ok(u64::from(self.local_id(self.shared.group()))),
                pid => self
                    .find_local(pid)
                    .map(|target| u64::from(self.local_id(target.group())))
                    .ok_or(Errno::ESRCH),
            },
            Call::Getpgrp => Ok(u64::from(self.local_id(self.shared.group()))),
            Call::Setsid => self.shared.new_session().map(u64::from),
            Call::Getsid => match a[0] as u32 {
                0 => Ok(u64::from(self.local_id(self.shared.session()))),
                pid => self
                    .find_local(pid)
                    .map(|target| u64::from(self.local_id(target.session())))
                    .ok_or(Errno::ESRCH),
            },
            Call::Umask => {
                let old = self
                    .group
                    .umask
                    .swap((a[0] & 0o777) as u32, Ordering::Relaxed);
                Ok(u64::from(old))
            }
            Call::Settimeofday => {
                let to = if a[0] != 0 {
                    let mut raw = [0u8; 16];
                    self.memory().read(a[0], &mut raw)?;
                    let seconds = i64::from_le_bytes(raw[..8].try_into().expect("8 bytes"));
                    let micros = i64::from_le_bytes(raw[8..].try_into().expect("8 bytes"));
                    if seconds < 0 || !(0..1_000_000).contains(&micros) {
                        return Err(Errno::EINVAL);
                    }
                    Some(Duration::new(seconds as u64, micros as u32 * 1000))
                } else {
                    None
                };
                if a[1] != 0 {
                    // The time zone is read and checked, then forgotten,
                    // as Linux keeps it only for the FAT file system.
                    let mut zone = [0u8; 8];
                    self.memory().read(a[1], &mut zone)?;
                    let west = i32::from_le_bytes(zone[..4].try_into().expect("4 bytes"));
                    if !(-15 * 60..=15 * 60).contains(&west) {
                        return Err(Errno::EINVAL);
                    }
                }
                if self.shared.ids().euid != 0 {
                    return Err(Errno::EPERM);
                }
                if let Some(to) = to {
                    set_wall_clock(to);
                }
                Ok(0)
            }
            Call::ClockSettime => {
                let mut raw = [0u8; 16];
                self.memory().read(a[1], &mut raw)?;
                // Only the wall clock can be set; the others count from
                // boot.
                if a[0] != 0 {
                    return Err(Errno::EINVAL);
                }
                let seconds = i64::from_le_bytes(raw[..8].try_into().expect("8 bytes"));
                let nanos = i64::from_le_bytes(raw[8..].try_into().expect("8 bytes"));
                if seconds < 0 || !(0..1_000_000_000).contains(&nanos) {
                    return Err(Errno::EINVAL);
                }
                if self.shared.ids().euid != 0 {
                    return Err(Errno::EPERM);
                }
                set_wall_clock(Duration::new(seconds as u64, nanos as u32));
                Ok(0)
            }
            // A process's priority is its thread's: nice is per thread.
            Call::Getpriority if a[0] == 0 => {
                let thread = self.priority_thread(a[1] as u32)?;
                Ok((20 - thread.nice()) as u64)
            }
            Call::Setpriority if a[0] == 0 => {
                let thread = self.priority_thread(a[1] as u32)?;
                let target = thread.process().ok_or(Errno::ESRCH)?;
                let nice = (a[2] as i32).clamp(-20, 19);
                let (ids, theirs) = (self.shared.ids(), target.ids());
                if ids.euid != 0 && ids.euid != theirs.euid && ids.euid != theirs.ruid {
                    return Err(Errno::EPERM);
                }
                // Raising priority is a privilege (`CAP_SYS_NICE`).
                if ids.euid != 0 && nice < thread.nice() {
                    return Err(Errno::EACCES);
                }
                thread.set_nice(nice);
                Ok(0)
            }
            Call::Getpriority => {
                let targets = self.priority_targets(a[0], a[1] as u32)?;
                // The highest priority, as 20 minus the nice value: the
                // C library turns it back.
                let nice = targets
                    .iter()
                    .map(|target| target.nice.load(Ordering::Relaxed))
                    .min()
                    .unwrap_or(0);
                Ok((20 - nice) as u64)
            }
            Call::Setpriority => {
                let targets = self.priority_targets(a[0], a[1] as u32)?;
                let nice = (a[2] as i32).clamp(-20, 19);
                let ids = self.shared.ids();
                for target in targets {
                    let theirs = target.ids();
                    if ids.euid != 0 && ids.euid != theirs.euid && ids.euid != theirs.ruid {
                        return Err(Errno::EPERM);
                    }
                    // Raising priority is a privilege (`CAP_SYS_NICE`).
                    if ids.euid != 0 && nice < target.nice.load(Ordering::Relaxed) {
                        return Err(Errno::EACCES);
                    }
                    target.set_nice(nice);
                }
                Ok(0)
            }
            Call::Select => {
                let timeout = if a[4] == 0 {
                    None
                } else {
                    let mut raw = [0u8; 16];
                    self.memory().read(a[4], &mut raw)?;
                    let seconds = i64::from_le_bytes(raw[..8].try_into().expect("8 bytes"));
                    let micros = i64::from_le_bytes(raw[8..].try_into().expect("8 bytes"));
                    if seconds < 0 || micros < 0 {
                        return Err(Errno::EINVAL);
                    }
                    let micros = micros as u64;
                    Some(
                        Duration::from_secs(seconds as u64)
                            .saturating_add(Duration::from_micros(micros)),
                    )
                };
                self.select(a[0], [a[1], a[2], a[3]], timeout, a[4], false)
            }
            Call::Pselect6 => {
                let timeout = if a[4] == 0 {
                    None
                } else {
                    Some(self.timespec(a[4])?)
                };
                if a[5] != 0 {
                    // { const sigset_t *mask; size_t size; }
                    let mut raw = [0u8; 16];
                    self.memory().read(a[5], &mut raw)?;
                    let mask_at = u64::from_le_bytes(raw[..8].try_into().expect("8 bytes"));
                    let size = u64::from_le_bytes(raw[8..].try_into().expect("8 bytes"));
                    if mask_at != 0 {
                        if size != 8 {
                            return Err(Errno::EINVAL);
                        }
                        let mut mask = [0u8; 8];
                        self.memory().read(mask_at, &mut mask)?;
                        self.restore_mask = Some(self.thread.blocked());
                        self.thread.set_blocked(u64::from_le_bytes(mask));
                    }
                }
                self.select(a[0], [a[1], a[2], a[3]], timeout, a[4], true)
            }
            Call::Getrusage => {
                // RUSAGE_SELF, RUSAGE_CHILDREN, RUSAGE_THREAD.
                let (times, resident) = match a[0] as i32 {
                    // RUSAGE_SELF, RUSAGE_THREAD: the largest size seen,
                    // now included.
                    0 | 1 => {
                        let now = self.memory().present_pages().len() as u64 * 4096;
                        self.shared.note_resident(now);
                        let times = if a[0] == 0 {
                            self.shared.times()
                        } else {
                            self.thread.times()
                        };
                        (times, self.shared.max_resident().0)
                    }
                    -1 => (self.shared.children_times(), self.shared.max_resident().1),
                    _ => return Err(Errno::EINVAL),
                };
                // struct rusage: ru_utime, ru_stime (timevals), ru_maxrss
                // (KiB), then counters Kestrel does not keep.
                let mut out = [0u8; 144];
                for (at, time) in [(0, times.user), (16, times.system())] {
                    out[at..at + 8].copy_from_slice(&time.as_secs().to_le_bytes());
                    out[at + 8..at + 16]
                        .copy_from_slice(&u64::from(time.subsec_micros()).to_le_bytes());
                }
                out[32..40].copy_from_slice(&(resident / 1024).to_le_bytes());
                self.memory().write(a[1], &out)?;
                Ok(0)
            }
            Call::Times => {
                if a[0] != 0 {
                    // In clock ticks (AT_CLKTCK: 100 a second).
                    let ticks = |time: Duration| (time.as_millis() / 10) as u64;
                    let (own, children) = (self.shared.times(), self.shared.children_times());
                    let mut out = [0u8; 32];
                    for (index, time) in [own.user, own.system(), children.user, children.system()]
                        .into_iter()
                        .enumerate()
                    {
                        out[index * 8..index * 8 + 8].copy_from_slice(&ticks(time).to_le_bytes());
                    }
                    self.memory().write(a[0], &out)?;
                }
                Ok(time::now().as_millis() as u64 / 10)
            }
            Call::Gettimeofday => {
                if a[1] != 0 {
                    // The time zone: UTC, no daylight saving time.
                    self.memory().write(a[1], &[0; 8])?;
                }
                if a[0] != 0 {
                    let now = wall_clock();
                    let mut out = [0u8; 16];
                    out[..8].copy_from_slice(&now.as_secs().to_le_bytes());
                    out[8..].copy_from_slice(&u64::from(now.subsec_micros()).to_le_bytes());
                    self.memory().write(a[0], &out)?;
                }
                Ok(0)
            }
            Call::Sysinfo => {
                let mut info = [0u8; 112];
                let frames = kestrel_core::mm::frame::stats();
                // Rounded up, as Linux does.
                let uptime = self.to_namespace_time(7, time::now());
                let seconds = uptime.as_secs() + u64::from(uptime.subsec_nanos() > 0);
                info[..8].copy_from_slice(&seconds.to_le_bytes());
                info[32..40].copy_from_slice(&(frames.total as u64 * 4096).to_le_bytes());
                info[40..48].copy_from_slice(&(frames.free as u64 * 4096).to_le_bytes());
                let processes = family::processes().len() as u16;
                info[80..82].copy_from_slice(&processes.to_le_bytes());
                info[104..108].copy_from_slice(&1u32.to_le_bytes());
                self.memory().write(a[0], &info)?;
                Ok(0)
            }
            Call::Truncate => {
                let path = self.path(a[0])?;
                let location = self
                    .vfs
                    .resolve_as(&self.creds(), &self.cwd(), &path, true)?;
                let metadata = location.inode().metadata();
                if metadata.kind == FileType::Directory {
                    return Err(Errno::EISDIR);
                }
                if self.vfs.is_read_only(metadata.device) {
                    return Err(Errno::EROFS);
                }
                self.creds()
                    .check(&metadata, kestrel_vfs::permission::WRITE)?;
                if (a[1] as i64) < 0 {
                    return Err(Errno::EINVAL);
                }
                // A running program's file stays as it is.
                if crate::file::text::is_running(location.inode()) {
                    return Err(Errno::ETXTBSY);
                }
                self.size_within_limit(a[1])?;
                crate::lease::break_for(location.inode(), 0, true, false)?;
                location.inode().truncate(a[1])?;
                crate::pagecache::truncated(location.inode(), a[1]);
                Ok(0)
            }
            Call::Ftruncate => {
                let file = self.files().get(a[0])?;
                // Never to a negative size, and only a file open for
                // writing.
                if (a[1] as i64) < 0 || file.access_mode() == 0 {
                    return Err(Errno::EINVAL);
                }
                self.size_within_limit(a[1])?;
                let inode = file.vfs().ok_or(Errno::EINVAL)?.inode();
                inode.truncate(a[1])?;
                crate::pagecache::truncated(inode, a[1]);
                Ok(0)
            }
            Call::Fallocate => {
                // Reserving (0, or with FALLOC_FL_KEEP_SIZE without growing
                // the file), punching a hole (with KEEP_SIZE) or zeroing a
                // range: files take memory only as written, so reserving
                // changes only the size.
                const KEEP_SIZE: u64 = 1;
                const PUNCH_HOLE: u64 = 2;
                const ZERO_RANGE: u64 = 0x10;
                let (mode, offset, len) = (a[1], a[2] as i64, a[3] as i64);
                // The descriptor first, as Linux looks it up before
                // `vfs_fallocate`.
                let file = self.files().get(a[0])?;
                if offset < 0 || len <= 0 {
                    return Err(Errno::EINVAL);
                }
                // A hole only within the size (with KEEP_SIZE, as Linux
                // insists); the other modes are not had.
                if !matches!(mode, 0 | KEEP_SIZE | 0x3 | ZERO_RANGE | 0x11) {
                    return Err(Errno::EOPNOTSUPP);
                }
                if file.access_mode() == 0 {
                    return Err(Errno::EBADF);
                }
                if let Some(block) = file.block_device() {
                    return block.fallocate(mode, offset as u64, len as u64).map(|()| 0);
                }
                self.size_within_limit((offset as u64).saturating_add(len as u64))?;
                let inode = file.vfs().ok_or(Errno::ENODEV)?.inode().clone();
                if !inode.can_allocate() {
                    return Err(Errno::EOPNOTSUPP);
                }
                let end = offset.checked_add(len).ok_or(Errno::EFBIG)? as u64;
                let size = inode.metadata().size;
                if mode & (PUNCH_HOLE | ZERO_RANGE) != 0 {
                    // Zeros over what the file has of the range.
                    let zeros = [0u8; 4096];
                    let mut at = offset as u64;
                    while at < end.min(size) {
                        let len = (end.min(size) - at).min(4096) as usize;
                        inode.write_at(at, &zeros[..len])?;
                        // Shared mappings see the zeros too.
                        crate::pagecache::wrote(&inode, at, &zeros[..len]);
                        at += len as u64;
                    }
                }
                if mode & KEEP_SIZE == 0 && size < end {
                    inode.truncate(end)?;
                }
                Ok(0)
            }
            Call::Symlink => {
                let (target, path) = (self.path(a[0])?, self.path(a[1])?);
                let cwd = self.cwd();
                self.vfs
                    .symlink_as(&self.creds(), &cwd, &cwd, &target, &path)
                    .map(|()| 0)
            }
            Call::Symlinkat => {
                let (target, path) = (self.path(a[0])?, self.path(a[2])?);
                let base = self.base(a[1], &path)?;
                self.vfs
                    .symlink_as(&self.creds(), &self.cwd(), &base, &target, &path)
                    .map(|()| 0)
            }
            Call::Link => {
                let (existing, path) = (self.path(a[0])?, self.path(a[1])?);
                let cwd = self.cwd();
                self.vfs
                    .link_as(&self.creds(), &cwd, &existing, &cwd, &path, false)
                    .map(|()| 0)
            }
            Call::Linkat => {
                let existing = self.path(a[1])?;
                let path = self.path(a[3])?;
                // AT_SYMLINK_FOLLOW, AT_EMPTY_PATH.
                if a[4] & !0x1400 != 0 {
                    return Err(Errno::EINVAL);
                }
                let (from, to) = (self.base(a[0], &existing)?, self.base(a[2], &path)?);
                const AT_SYMLINK_FOLLOW: u64 = 0x400;
                self.vfs
                    .link_as(
                        &self.creds(),
                        &from,
                        &existing,
                        &to,
                        &path,
                        a[4] & AT_SYMLINK_FOLLOW != 0,
                    )
                    .map(|()| 0)
            }
            Call::Ignored => Ok(0),
            Call::Poll => {
                // A negative timeout waits for ever.
                let timeout = (a[2] as i32 >= 0).then(|| Duration::from_millis(a[2] as i32 as u64));
                self.poll(a[0], a[1], timeout)
            }
            Call::Ppoll => {
                let timeout = if a[2] == 0 {
                    None
                } else {
                    Some(self.timespec(a[2])?)
                };
                if a[3] != 0 {
                    // The mask holds while waiting; signals it lets through
                    // are taken under it, then the old one comes back.
                    let mut mask = [0u8; 8];
                    self.memory().read(a[3], &mut mask)?;
                    self.restore_mask = Some(self.thread.blocked());
                    self.thread.set_blocked(u64::from_le_bytes(mask));
                }
                self.poll(a[0], a[1], timeout)
            }
            Call::Sendfile => self.sendfile(a[0], a[1], a[2], a[3]),
            Call::IoSetup => self.io_setup(a[0], a[1]),
            Call::IoDestroy => {
                let context = self.group.aio.remove(a[0])?;
                let _ = self.memory().unmap(context.base, context.len);
                Ok(0)
            }
            Call::IoSubmit => self.io_submit(a[0], a[1], a[2]),
            Call::IoCancel => {
                // The request's key is read first; nothing is ever in
                // flight to cancel.
                let mut key = [0u8; 4];
                self.memory().read(user_address(a[1], 8)?, &mut key)?;
                self.group.aio.get(a[0])?;
                Err(Errno::EINVAL)
            }
            Call::IoGetevents => self.io_getevents(a[0], a[1], a[2], a[3], a[4], 0),
            Call::IoPgetevents => self.io_getevents(a[0], a[1], a[2], a[3], a[4], a[5]),
            Call::Unsupported => Err(Errno::ENOSYS),
            Call::ArchPrctl => self.arch_prctl(a[0], a[1]),
            Call::ClockGettime => {
                let now = match a[0] {
                    0 | 5 | 8 | 11 => wall_clock(),
                    1 | 4 | 6 | 7 | 9 => self.to_namespace_time(a[0], time::now()),
                    id => self.cpu_clock(id).unwrap_or(Err(Errno::EINVAL))?,
                };
                let mut out = [0u8; 16];
                out[..8].copy_from_slice(&now.as_secs().to_le_bytes());
                out[8..].copy_from_slice(&u64::from(now.subsec_nanos()).to_le_bytes());
                self.memory().write(a[1], &out)?;
                Ok(0)
            }
            Call::ClockGetres => {
                if !matches!(a[0], 0..=9 | 11) {
                    // A CPU-time clock of another process or thread.
                    self.cpu_clock(a[0]).unwrap_or(Err(Errno::EINVAL))?;
                }
                // Every clock reads the core's clock to the nanosecond.
                if a[1] != 0 {
                    let mut out = [0u8; 16];
                    out[8..].copy_from_slice(&1u64.to_le_bytes());
                    self.memory().write(a[1], &out)?;
                }
                Ok(0)
            }
            Call::Nanosleep => {
                let duration = self.timespec(a[0])?;
                self.sleep_for(duration, a[1])
            }
            Call::ClockNanosleep => {
                // A thread's CPU time cannot be slept on (Linux:
                // EOPNOTSUPP); nor the raw and coarse clocks.
                if a[0] == 3 {
                    return Err(Errno::EOPNOTSUPP);
                }
                if !matches!(a[0], 0..=2 | 7..=9 | 11) {
                    return Err(Errno::EINVAL);
                }
                let duration = self.timespec(a[2])?;
                if a[1] & 1 == 0 {
                    // Relative: what is left goes to `rem` if a signal
                    // ends the sleep early.
                    self.sleep_for(duration, a[3])
                } else {
                    let target = if matches!(a[0], 0 | 5 | 8 | 11) {
                        duration.saturating_sub(realtime_base())
                    } else {
                        self.to_kernel_time(a[0], duration)
                    };
                    self.sleep_until(target)
                }
            }
            Call::SchedYield => {
                kestrel_core::task::yield_now();
                Ok(0)
            }
            Call::Getrandom => {
                // GRND_NONBLOCK, GRND_RANDOM, GRND_INSECURE.
                if a[2] & !7 != 0 {
                    return Err(Errno::EINVAL);
                }
                let mut bytes = alloc::vec![0; (a[1] as usize).min(1 << 16)];
                random_bytes(&mut bytes);
                self.memory().write(a[0], &bytes)?;
                Ok(bytes.len() as u64)
            }
            Call::Prlimit64 => {
                let target: Arc<dyn family::Inspect> =
                    if a[0] == 0 || a[0] == u64::from(self.local_id(self.shared.pid)) {
                        self.group.clone()
                    } else {
                        self.find_local(a[0] as u32)
                            .and_then(|shared| shared.inspect())
                            .ok_or(Errno::ESRCH)?
                    };
                self.rlimit(&*target, a[1], a[2], a[3])
            }
            Call::Getrlimit => {
                let group = self.group.clone();
                self.rlimit(&*group, a[0], 0, a[1])
            }
            Call::Setrlimit => {
                let group = self.group.clone();
                self.rlimit(&*group, a[0], a[1], 0)
            }
            Call::Exit | Call::ExitGroup | Call::RtSigreturn => unreachable!("handled before"),
        }
    }

    /// `renameat2`: `RENAME_NOREPLACE` keeps what is at the new name,
    /// `RENAME_EXCHANGE` swaps the two (where the file system can);
    /// `RENAME_WHITEOUT` is refused, as by file systems that lack it.
    fn rename(
        &mut self,
        old_directory: u64,
        old: u64,
        new_directory: u64,
        new: u64,
        flags: u64,
    ) -> Result<u64> {
        const RENAME_NOREPLACE: u64 = 1;
        const RENAME_EXCHANGE: u64 = 2;
        if flags & !(RENAME_NOREPLACE | RENAME_EXCHANGE) != 0
            || flags == RENAME_NOREPLACE | RENAME_EXCHANGE
        {
            return Err(Errno::EINVAL);
        }
        let (old, new) = (self.path(old)?, self.path(new)?);
        let (from, to) = (
            self.base(old_directory, &old)?,
            self.base(new_directory, &new)?,
        );
        if flags & RENAME_EXCHANGE != 0 {
            return self
                .vfs
                .exchange_as(&self.creds(), &from, &old, &to, &new)
                .map(|()| 0);
        }
        if flags & RENAME_NOREPLACE != 0
            && self.vfs.stat_as(&self.creds(), &to, &new, false).is_ok()
        {
            return Err(Errno::EEXIST);
        }
        self.vfs
            .rename_as(&self.creds(), &from, &old, &to, &new)
            .map(|()| 0)
    }

    /// Change the attributes of what `path` names from `directory`, or of
    /// `directory` itself with `AT_EMPTY_PATH` and an empty path.
    fn change(&mut self, directory: u64, path: u64, flags: u64, change: Change) -> Result<u64> {
        let inode = self.change_target(directory, path, flags)?;
        self.apply_change(&inode, change, false)
    }

    /// Change `inode`'s attributes as Linux lets this process: the mode
    /// only as owner (privilege counts as owning), losing set-group-ID
    /// when not in the file's group; the owner only with privilege, the
    /// group as owner to one of its own groups, and then a non-directory
    /// loses set-user-ID, and set-group-ID if it is group-executable;
    /// times as owner, or, for "now" only (`explicit` false), with
    /// permission to write.
    fn apply_change(&self, inode: &Arc<dyn Inode>, change: Change, explicit: bool) -> Result<u64> {
        use kestrel_vfs::permission::{SET_GID, SET_UID, WRITE};
        let creds = self.creds();
        let metadata = inode.metadata();
        if self.vfs.is_read_only(metadata.device) {
            return Err(Errno::EROFS);
        }
        let mut change = change;
        if let Some(bits) = change.permissions {
            if !creds.owns(&metadata) {
                return Err(Errno::EPERM);
            }
            if !creds.privileged && !creds.in_group(metadata.gid) {
                change.permissions = Some(bits & !SET_GID);
            }
        }
        let new_uid = change.uid.filter(|&uid| uid != metadata.uid);
        let new_gid = change.gid.filter(|&gid| gid != metadata.gid);
        if new_uid.is_some() && !creds.privileged {
            return Err(Errno::EPERM);
        }
        if let Some(gid) = new_gid
            && !creds.privileged
            && !(creds.uid == metadata.uid && creds.in_group(gid))
        {
            return Err(Errno::EPERM);
        }
        if (change.uid.is_some() || change.gid.is_some()) && metadata.kind != FileType::Directory {
            let mut bits = change.permissions.unwrap_or(metadata.permissions) & !SET_UID;
            if bits & 0o010 != 0 {
                bits &= !SET_GID;
            }
            if bits != metadata.permissions || change.permissions.is_some() {
                change.permissions = Some(bits);
            }
        }
        let times = change.accessed.is_some() || change.modified.is_some();
        // Nothing to change (both times omitted): done, whatever the file.
        if !times && change.permissions.is_none() && change.uid.is_none() && change.gid.is_none() {
            return Ok(0);
        }
        // An append-only file's times may only both be set to now.
        let flags = inode.attribute_flags().unwrap_or(0);
        let touch = change.accessed.is_some() && change.modified.is_some() && !explicit;
        if times && !touch && flags & kestrel_vfs::inode::FS_APPEND_FL != 0 {
            return Err(Errno::EPERM);
        }
        if times && !creds.owns(&metadata) {
            if explicit {
                return Err(Errno::EPERM);
            }
            creds.check(&metadata, WRITE)?;
        }
        inode.set_attributes(&change).map(|()| 0)
    }

    /// The inode a `chmod`, `chown` or `utimensat` call names.
    fn change_target(&mut self, directory: u64, path: u64, flags: u64) -> Result<Arc<dyn Inode>> {
        let path = if path == 0 {
            String::new()
        } else {
            self.path(path)?
        };
        let inode = if path.is_empty() && flags & AT_EMPTY_PATH != 0 {
            if directory == AT_FDCWD {
                self.cwd().inode().clone()
            } else {
                self.files()
                    .get(directory)?
                    .vfs()
                    .ok_or(Errno::EPERM)?
                    .inode()
                    .clone()
            }
        } else {
            let base = self.base(directory, &path)?;
            let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
            self.vfs
                .resolve_as(&self.creds(), &base, &path, follow)?
                .inode()
                .clone()
        };
        Ok(inode)
    }

    /// The times `utimensat` asks for: none means now for both, and each
    /// `struct timespec` may say `UTIME_NOW` or `UTIME_OMIT`.
    /// The times `utimensat`'s `struct timespec[2]` at `address` asks
    /// for, and whether any is a time given (not "now" or "leave").
    fn times_change(&mut self, address: u64) -> Result<(Change, bool)> {
        const UTIME_NOW: i64 = (1 << 30) - 1;
        const UTIME_OMIT: i64 = (1 << 30) - 2;
        let now = wall_clock();
        if address == 0 {
            return Ok((
                Change {
                    accessed: Some(now),
                    modified: Some(now),
                    ..Change::default()
                },
                false,
            ));
        }
        let mut bytes = [0u8; 32];
        self.memory().read(address, &mut bytes)?;
        let explicit = [8usize, 24].iter().any(|&at| {
            let nanoseconds = i64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"));
            nanoseconds != UTIME_NOW && nanoseconds != UTIME_OMIT
        });
        let time = |at: usize| -> Result<Option<Duration>> {
            let seconds = i64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"));
            let nanoseconds =
                i64::from_le_bytes(bytes[at + 8..at + 16].try_into().expect("8 bytes"));
            match nanoseconds {
                UTIME_NOW => Ok(Some(now)),
                UTIME_OMIT => Ok(None),
                // A time before 1970 is valid on Linux; file times here
                // start there, so it becomes 1970.
                0..1_000_000_000 => Ok(Some(Duration::new(
                    seconds.max(0) as u64,
                    if seconds < 0 { 0 } else { nanoseconds as u32 },
                ))),
                _ => Err(Errno::EINVAL),
            }
        };
        Ok((
            Change {
                accessed: time(0)?,
                modified: time(16)?,
                ..Change::default()
            },
            explicit,
        ))
    }

    /// A `struct statfs`, the same on both architectures.
    /// `struct statfs` for `stats`, with the mount's `flags` (`f_flags`:
    /// the `ST_*` bits, which are the mount flags' own values).
    fn write_statfs(
        &mut self,
        address: u64,
        stats: &kestrel_vfs::FsStats,
        flags: u32,
    ) -> Result<u64> {
        const MS_NOSYMFOLLOW: u32 = 0x100;
        const MS_NOATIME: u32 = 0x400;
        const MS_STRICTATIME: u32 = 1 << 24;
        const ST_NOSYMFOLLOW: u32 = 0x2000;
        const ST_RELATIME: u32 = 0x1000;
        // ST_RDONLY, NOSUID, NODEV, NOEXEC, NOATIME and NODIRATIME are the
        // MS_ bits; nosymfollow has a number of its own, and relatime is
        // what a mount has unless it says noatime or strictatime.
        let mut st = flags & (1 | 2 | 4 | 8 | 0x400 | 0x800);
        if flags & MS_NOSYMFOLLOW != 0 {
            st |= ST_NOSYMFOLLOW;
        }
        if flags & (MS_NOATIME | MS_STRICTATIME) == 0 {
            st |= ST_RELATIME;
        }
        let mut out = [0u8; 120];
        out[80..88].copy_from_slice(&u64::from(st).to_le_bytes());
        let fields = [
            stats.kind,
            stats.block_size,
            stats.blocks,
            stats.free_blocks,
            stats.free_blocks,
            stats.files,
            stats.free_files,
            0,
            stats.name_max,
            stats.block_size,
        ];
        for (index, value) in fields.iter().enumerate() {
            out[8 * index..8 * index + 8].copy_from_slice(&value.to_le_bytes());
        }
        self.memory().write(address, &out)?;
        Ok(0)
    }

    /// `futex`: the operations C libraries use for threads.
    fn futex(&mut self, a: [u64; 6]) -> Result<u64> {
        const WAIT: u64 = 0;
        const WAKE: u64 = 1;
        const REQUEUE: u64 = 3;
        const CMP_REQUEUE: u64 = 4;
        const WAIT_BITSET: u64 = 9;
        const WAKE_BITSET: u64 = 10;
        const PRIVATE: u64 = 128;
        const CLOCK_REALTIME: u64 = 256;
        let (address, operation, value) = (a[0], a[1] & !(PRIVATE | CLOCK_REALTIME), a[2] as u32);
        match operation {
            WAIT | WAIT_BITSET => {
                // WAIT's timeout is relative; WAIT_BITSET's is a point in
                // time, on the realtime clock if asked.
                let deadline = if a[3] == 0 {
                    None
                } else {
                    let timeout = self.timespec(a[3])?;
                    Some(if operation == WAIT {
                        time::now().saturating_add(timeout)
                    } else if a[1] & CLOCK_REALTIME != 0 {
                        timeout.saturating_sub(realtime_base())
                    } else {
                        timeout
                    })
                };
                let bitset = if operation == WAIT {
                    u32::MAX
                } else {
                    a[5] as u32
                };
                futex::wait(&self.group, address, value, deadline, bitset).map(|()| 0)
            }
            WAKE | WAKE_BITSET => {
                let bitset = if operation == WAKE {
                    u32::MAX
                } else {
                    a[5] as u32
                };
                if bitset == 0 {
                    return Err(Errno::EINVAL);
                }
                Ok(u64::from(futex::wake(&self.group, address, value, bitset)))
            }
            REQUEUE | CMP_REQUEUE => {
                // Counts are ints: a negative one is refused.
                if (a[2] as i32) < 0 || (a[3] as i32) < 0 {
                    return Err(Errno::EINVAL);
                }
                let expected = (operation == CMP_REQUEUE).then_some(a[5] as u32);
                futex::requeue(&self.group, address, a[4], value, a[3] as u32, expected)
                    .map(u64::from)
            }
            _ => Err(Errno::ENOSYS),
        }
    }

    /// Put `file` in the descriptor table with `O_CLOEXEC` and `O_NONBLOCK`
    /// from `flags` (the `*_CLOEXEC`/`*_NONBLOCK` flags of the calls that
    /// make files are those bits).
    fn add_file(&mut self, file: Arc<dyn File>, flags: u64) -> Result<u64> {
        let fd = self.files().add(file, flags & abi::O_CLOEXEC != 0)?;
        self.files()
            .set_nonblocking(fd as u64, flags & abi::O_NONBLOCK != 0)?;
        Ok(fd as u64)
    }

    /// A `struct itimerspec`: the interval, then the value.
    fn write_itimerspec(
        &mut self,
        address: u64,
        (value, interval): (Duration, Duration),
    ) -> Result<()> {
        let mut out = [0u8; 32];
        for (at, time) in [(0, interval), (16, value)] {
            out[at..at + 8].copy_from_slice(&time.as_secs().to_le_bytes());
            out[at + 8..at + 16].copy_from_slice(&u64::from(time.subsec_nanos()).to_le_bytes());
        }
        self.memory().write(address, &out)
    }

    /// A `struct epoll_event`: packed on x86-64 (12 bytes), padded on
    /// AArch64 (16).
    fn read_epoll_event(&mut self, address: u64) -> Result<(u32, u64)> {
        let mut event = [0u8; 16];
        self.memory().read(address, &mut event[..EPOLL_EVENT])?;
        let data_at = EPOLL_EVENT - 8;
        Ok((
            u32::from_le_bytes(event[..4].try_into().expect("4 bytes")),
            u64::from_le_bytes(event[data_at..data_at + 8].try_into().expect("8 bytes")),
        ))
    }

    fn write_epoll_event(
        &mut self,
        address: u64,
        index: usize,
        events: u32,
        data: u64,
    ) -> Result<()> {
        let mut event = [0u8; 16];
        event[..4].copy_from_slice(&events.to_le_bytes());
        let data_at = EPOLL_EVENT - 8;
        event[data_at..data_at + 8].copy_from_slice(&data.to_le_bytes());
        self.memory().write(
            user_address(address, (index * EPOLL_EVENT) as u64)?,
            &event[..EPOLL_EVENT],
        )
    }

    /// A `struct itimerval`: the interval, then what is left.
    fn write_itimer(&mut self, address: u64, timer: Option<(Duration, Duration)>) -> Result<u64> {
        let (left, interval) = timer.unwrap_or_default();
        let mut out = [0u8; 32];
        for (at, time) in [(0, interval), (16, left)] {
            out[at..at + 8].copy_from_slice(&time.as_secs().to_le_bytes());
            out[at + 8..at + 16].copy_from_slice(&u64::from(time.subsec_micros()).to_le_bytes());
        }
        self.memory().write(address, &out)?;
        Ok(0)
    }

    fn is_unix(&self, fd: u64) -> bool {
        let file = self.files().get(fd);
        file.is_ok_and(|file| file.unix().is_some())
    }

    /// Whether the file at `fd` is a socket with calls of its own.
    fn answers_itself(&self, fd: u64) -> bool {
        let file = self.files().get(fd);
        file.is_ok_and(|file| file.unix().is_some() || file.packet().is_some())
    }

    /// A `struct sockaddr_un`: a path, or a NUL and an abstract name.
    fn read_sockaddr_un(&mut self, address: u64, len: u64) -> Result<unix::Name> {
        const AF_UNIX: u16 = 1;
        let len = (len as usize).min(110);
        if len <= 2 {
            return Err(Errno::EINVAL);
        }
        let mut bytes = alloc::vec![0u8; len];
        self.memory().read(address, &mut bytes)?;
        if u16::from_le_bytes([bytes[0], bytes[1]]) != AF_UNIX {
            return Err(Errno::EAFNOSUPPORT);
        }
        let mut name = bytes.split_off(2);
        // A path ends at its NUL; an abstract name is all its bytes.
        if name.first() != Some(&0)
            && let Some(end) = name.iter().position(|&byte| byte == 0)
        {
            name.truncate(end);
        }
        if name.is_empty() {
            return Err(Errno::EINVAL);
        }
        Ok(name)
    }

    fn write_sockaddr_un(&mut self, address: u64, len_at: u64, name: &[u8]) -> Result<()> {
        if address == 0 || len_at == 0 {
            return Ok(());
        }
        let mut bytes = alloc::vec![1u8, 0];
        bytes.extend_from_slice(name);
        if !name.is_empty() && name[0] != 0 {
            bytes.push(0);
        }
        let mut len = [0u8; 4];
        self.memory().read(len_at, &mut len)?;
        let room = (u32::from_le_bytes(len) as usize).min(bytes.len());
        self.memory().write(address, &bytes[..room])?;
        self.memory()
            .write(len_at, &(bytes.len() as u32).to_le_bytes())
    }

    /// The files a `sendmsg` passes: its `SCM_RIGHTS` control messages
    /// (`struct cmsghdr`: length, level, type, then the descriptors; each
    /// message 8-byte aligned). Other control messages are skipped.
    fn rights_to_send(&mut self, message: u64) -> Result<Option<unix::Rights>> {
        const SOL_SOCKET: u32 = 1;
        const SCM_RIGHTS: u32 = 1;
        /// Linux's `SCM_MAX_FD`.
        const MOST: usize = 253;
        let mut header = [0u8; 16];
        self.memory()
            .read(user_address(message, 32)?, &mut header)?;
        let control = u64::from_le_bytes(header[..8].try_into().expect("8 bytes"));
        let control_len = u64::from_le_bytes(header[8..].try_into().expect("8 bytes")) as usize;
        if control == 0 || control_len < 16 {
            return Ok(None);
        }
        if control_len > 64 * 1024 {
            return Err(Errno::ENOBUFS);
        }
        let mut bytes = alloc::vec![0u8; control_len];
        self.memory().read(control, &mut bytes)?;
        let mut rights = Vec::new();
        let mut at = 0;
        while at + 16 <= bytes.len() {
            let len = u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes")) as usize;
            let level = u32::from_le_bytes(bytes[at + 8..at + 12].try_into().expect("4 bytes"));
            let kind = u32::from_le_bytes(bytes[at + 12..at + 16].try_into().expect("4 bytes"));
            if len < 16 || at + len > bytes.len() {
                return Err(Errno::EINVAL);
            }
            if (level, kind) == (SOL_SOCKET, SCM_RIGHTS) {
                for fd in bytes[at + 16..at + len].as_chunks::<4>().0 {
                    let fd = i32::from_le_bytes(*fd);
                    if fd < 0 {
                        return Err(Errno::EBADF);
                    }
                    rights.push(self.files().get(fd as u64)?);
                }
                if rights.len() > MOST {
                    return Err(Errno::EINVAL);
                }
            }
            at += (len + 7) & !7;
        }
        Ok((!rights.is_empty()).then_some(rights))
    }

    /// Give the receiver the files a message passed: new descriptors (with
    /// close-on-exec for `MSG_CMSG_CLOEXEC`) in one `SCM_RIGHTS` control
    /// message, as many as `msg_controllen` has room for; the rest are
    /// closed. Writes `msg_controllen` and says whether anything was cut.
    fn receive_rights(
        &mut self,
        message: u64,
        rights: Option<unix::Rights>,
        flags: u64,
    ) -> Result<bool> {
        const MSG_CMSG_CLOEXEC: u64 = 0x4000_0000;
        let mut header = [0u8; 16];
        self.memory()
            .read(user_address(message, 32)?, &mut header)?;
        let control = u64::from_le_bytes(header[..8].try_into().expect("8 bytes"));
        let room = u64::from_le_bytes(header[8..].try_into().expect("8 bytes")) as usize;
        let rights = rights.unwrap_or_default();
        let passed = rights.len();
        let fits = if control == 0 {
            0
        } else {
            room.saturating_sub(16) / 4
        }
        .min(rights.len());
        let mut descriptors = Vec::new();
        for file in rights.into_iter().take(fits) {
            let fd = self
                .files()
                .add(file, flags & MSG_CMSG_CLOEXEC != 0)
                .map_err(|_| Errno::EMFILE)?;
            descriptors.push(fd as i32);
        }
        let cut = descriptors.len() < passed;
        let used = if descriptors.is_empty() {
            0
        } else {
            let len = 16 + 4 * descriptors.len();
            let mut bytes = alloc::vec![0u8; len];
            bytes[..8].copy_from_slice(&(len as u64).to_le_bytes());
            bytes[8..12].copy_from_slice(&1u32.to_le_bytes());
            bytes[12..16].copy_from_slice(&1u32.to_le_bytes());
            for (index, fd) in descriptors.iter().enumerate() {
                bytes[16 + index * 4..20 + index * 4].copy_from_slice(&fd.to_le_bytes());
            }
            self.memory().write(control, &bytes)?;
            len
        };
        self.memory()
            .write(user_address(message, 40)?, &(used as u64).to_le_bytes())?;
        Ok(cut)
    }

    /// The socket calls on a Unix domain socket.
    fn unix_call(&mut self, call: Call, a: [u64; 6]) -> Result<u64> {
        const MSG_CTRUNC: u32 = 0x8;
        const MSG_TRUNC: u64 = 0x20;
        const MSG_DONTWAIT: u64 = 0x40;
        const MSG_NOSIGNAL: u64 = 0x4000;
        let file = self.files().get(a[0])?;
        let socket = file.unix().ok_or(Errno::ENOTSOCK)?;
        let nonblocking = self.files().nonblocking(a[0]);
        match call {
            Call::Bind => {
                let name = self.read_sockaddr_un(a[1], a[2])?;
                let permissions = (0o777 & !self.umask()) as u16;
                socket
                    .bind(&self.vfs, &self.creds(), &self.cwd(), name, permissions)
                    .map(|()| 0)
            }
            Call::Listen => socket.listen(a[1] as usize).map(|()| 0),
            Call::Accept | Call::Accept4 => {
                let flags = if call == Call::Accept4 { a[3] } else { 0 };
                let accepted = socket.accept(nonblocking)?;
                let fd = self.add_file(Arc::new(accepted), flags)?;
                self.write_sockaddr_un(a[1], a[2], &[])?;
                Ok(fd)
            }
            Call::Connect => {
                let name = self.read_sockaddr_un(a[1], a[2])?;
                socket
                    .connect(&self.vfs, &self.creds(), &self.cwd(), name)
                    .map(|()| 0)
            }
            Call::Getsockname => {
                let (own, _) = socket.names();
                self.name_room(a[1], a[2])?;
                self.write_sockaddr_un(a[1], a[2], &own).map(|()| 0)
            }
            Call::Getpeername => {
                let peer = socket.names().1.ok_or(Errno::ENOTCONN)?;
                self.name_room(a[1], a[2])?;
                self.write_sockaddr_un(a[1], a[2], &peer).map(|()| 0)
            }
            Call::Sendto | Call::Sendmsg => {
                // Where to: `sendto`'s address, or the message header's.
                let (to, to_len) = if call == Call::Sendto {
                    (a[4], a[5])
                } else {
                    let mut header = [0u8; 12];
                    self.memory().read(a[1], &mut header)?;
                    let name = u64::from_le_bytes(header[..8].try_into().expect("8 bytes"));
                    let len = u32::from_le_bytes(header[8..].try_into().expect("4 bytes"));
                    (name, u64::from(len))
                };
                let to = if to != 0 && to_len != 0 {
                    Some(self.read_sockaddr_un(to, to_len)?)
                } else {
                    None
                };
                let (data, flags) = if call == Call::Sendto {
                    let mut data = alloc::vec![0; (a[2] as usize).min(io::MAX_TRANSFER)];
                    self.memory().read(a[1], &mut data)?;
                    (data, a[3])
                } else {
                    let mut data = Vec::new();
                    for (base, len) in self.iovecs(a[1])? {
                        let start = data.len();
                        data.resize((start + len).min(io::MAX_TRANSFER), 0);
                        let end = data.len();
                        self.memory().read(base, &mut data[start..end])?;
                    }
                    (data, a[2])
                };
                let rights = if call == Call::Sendmsg {
                    self.rights_to_send(a[1])?
                } else {
                    None
                };
                let nonblocking = nonblocking || flags & MSG_DONTWAIT != 0;
                let quiet = flags & MSG_NOSIGNAL != 0;
                let (creds, cwd) = (self.creds(), self.cwd());
                let to = to.map(|name| ((&*self.vfs, &creds, &cwd), name));
                socket
                    .send_message(to, &data, rights, nonblocking, quiet)
                    .map(|len| len as u64)
            }
            Call::Recvfrom => {
                let mut data = alloc::vec![0; (a[2] as usize).min(io::MAX_TRANSFER)];
                let nonblocking = nonblocking || a[3] & MSG_DONTWAIT != 0;
                let (len, whole, sender, _) = socket.recv_message(&mut data, nonblocking)?;
                self.memory().write(a[1], &data[..len])?;
                if a[4] != 0 {
                    self.write_sockaddr_un(a[4], a[5], &sender)?;
                }
                Ok(if a[3] & MSG_TRUNC != 0 { whole } else { len } as u64)
            }
            Call::Recvmsg => {
                let iovecs = self.iovecs(a[1])?;
                let total = iovecs
                    .iter()
                    .map(|&(_, len)| len)
                    .sum::<usize>()
                    .min(io::MAX_TRANSFER);
                let mut data = alloc::vec![0; total];
                let nonblocking = nonblocking || a[2] & MSG_DONTWAIT != 0;
                let (len, whole, sender, rights) = socket.recv_message(&mut data, nonblocking)?;
                let mut done = 0;
                for (base, room) in iovecs {
                    let chunk = room.min(len - done);
                    self.memory().write(base, &data[done..done + chunk])?;
                    done += chunk;
                    if done == len {
                        break;
                    }
                }
                // The sender of a datagram; the files passed; whether the
                // message or the control data was cut.
                let mut name = [0u8; 8];
                self.memory().read(a[1], &mut name)?;
                let name = u64::from_le_bytes(name);
                if socket.is_datagram() && name != 0 {
                    self.write_sockaddr_un(name, user_address(a[1], 8)?, &sender)?;
                } else {
                    self.memory()
                        .write(user_address(a[1], 8)?, &0u32.to_le_bytes())?;
                }
                let control_cut = self.receive_rights(a[1], rights, a[2])?;
                let mut cut = if whole > len { MSG_TRUNC as u32 } else { 0 };
                if control_cut {
                    cut |= MSG_CTRUNC;
                }
                self.memory()
                    .write(user_address(a[1], 48)?, &cut.to_le_bytes())?;
                Ok(if a[2] & MSG_TRUNC != 0 { whole } else { len } as u64)
            }
            Call::Shutdown => {
                if a[1] > 2 {
                    return Err(Errno::EINVAL);
                }
                socket.shutdown(a[1]).map(|()| 0)
            }
            Call::Setsockopt => self.setsockopt(None, a[1], a[2], a[3], a[4]).map(|_| 0),
            Call::Getsockopt => {
                let peer = socket.peer_credentials();
                self.getsockopt_answer(None, None, peer, a[1], a[2], a[3], a[4])
            }
            _ => Err(Errno::EOPNOTSUPP),
        }
    }

    /// An address of up to 128 bytes that a program passes to a packet
    /// socket.
    fn read_link_address(&mut self, address: u64, len: u64) -> Result<Vec<u8>> {
        let len = len as u32 as usize;
        if len > 128 {
            return Err(Errno::EINVAL);
        }
        let mut bytes = alloc::vec![0; len];
        self.memory().read(address, &mut bytes)?;
        Ok(bytes)
    }

    /// Write `name`, a socket's address, cut to the length at `len_at`,
    /// which then says how long it is.
    fn write_name(&mut self, address: u64, len_at: u64, name: &[u8]) -> Result<()> {
        if address == 0 || len_at == 0 {
            return Ok(());
        }
        let mut len = [0u8; 4];
        self.memory().read(len_at, &mut len)?;
        let room = (u32::from_le_bytes(len) as usize).min(name.len());
        self.memory().write(address, &name[..room])?;
        self.memory()
            .write(len_at, &(name.len() as u32).to_le_bytes())
    }

    /// The bytes that a `struct msghdr` gathers.
    fn gather(&mut self, message: u64) -> Result<Vec<u8>> {
        let mut data = Vec::new();
        for (base, len) in self.iovecs(message)? {
            let start = data.len();
            data.resize((start + len).min(io::MAX_TRANSFER), 0);
            let end = data.len();
            self.memory().read(base, &mut data[start..end])?;
        }
        Ok(data)
    }

    /// The socket calls on a packet socket (Linux's `packet_ops`).
    fn packet_call(&mut self, call: Call, a: [u64; 6]) -> Result<u64> {
        const MSG_PEEK: u64 = 0x2;
        const MSG_CTRUNC: u32 = 0x8;
        const MSG_TRUNC: u64 = 0x20;
        const MSG_DONTWAIT: u64 = 0x40;
        const MSG_ERRQUEUE: u64 = 0x2000;
        const MSG_CMSG_CLOEXEC: u64 = 0x4000_0000;
        const TAKEN: u64 = MSG_PEEK | MSG_TRUNC | MSG_DONTWAIT | MSG_ERRQUEUE | MSG_CMSG_CLOEXEC;
        let file = self.files().get(a[0])?;
        let socket = file.packet().ok_or(Errno::ENOTSOCK)?;
        let nonblocking = self.files().nonblocking(a[0]);
        let check = |flags: u64| {
            if flags & !TAKEN != 0 {
                Err(Errno::EINVAL)
            } else if flags & MSG_ERRQUEUE != 0 {
                Err(Errno::EAGAIN)
            } else {
                Ok((
                    nonblocking || flags & MSG_DONTWAIT != 0,
                    flags & MSG_PEEK != 0,
                ))
            }
        };
        match call {
            Call::Bind => {
                let address = self.read_link_address(a[1], a[2])?;
                socket.bind(&address).map(|()| 0)
            }
            Call::Getsockname => {
                self.name_room(a[1], a[2])?;
                self.write_name(a[1], a[2], &socket.name()).map(|()| 0)
            }
            Call::Sendto => {
                let to = match a[4] {
                    0 => None,
                    at => Some(self.read_link_address(at, a[5])?),
                };
                let mut data = alloc::vec![0; (a[2] as usize).min(io::MAX_TRANSFER)];
                self.memory().read(a[1], &mut data)?;
                socket.send(&data, to.as_deref()).map(|len| len as u64)
            }
            Call::Sendmsg => {
                let mut header = [0u8; 12];
                self.memory().read(a[1], &mut header)?;
                let name = u64::from_le_bytes(header[..8].try_into().expect("8 bytes"));
                let len = u32::from_le_bytes(header[8..].try_into().expect("4 bytes"));
                let to = match name {
                    0 => None,
                    at => Some(self.read_link_address(at, len.into())?),
                };
                let data = self.gather(a[1])?;
                socket.send(&data, to.as_deref()).map(|len| len as u64)
            }
            Call::Recvfrom => {
                let (nonblocking, peek) = check(a[3])?;
                if a[4] != 0 {
                    self.name_room(a[4], a[5])?;
                }
                let mut data = alloc::vec![0; (a[2] as usize).min(io::MAX_TRANSFER)];
                let received = socket.recv(&mut data, nonblocking, peek)?;
                self.memory().write(a[1], &data[..received.len])?;
                self.write_name(a[4], a[5], &socket.sender(&received))?;
                let whole = a[3] & MSG_TRUNC != 0;
                Ok(if whole { received.whole } else { received.len } as u64)
            }
            Call::Recvmsg => {
                let (nonblocking, peek) = check(a[2])?;
                let iovecs = self.iovecs(a[1])?;
                let total = iovecs.iter().map(|&(_, len)| len).sum::<usize>();
                let mut data = alloc::vec![0; total.min(io::MAX_TRANSFER)];
                let received = socket.recv(&mut data, nonblocking, peek)?;
                let mut left = &data[..received.len];
                for (base, room) in iovecs {
                    let (now, later) = left.split_at(room.min(left.len()));
                    self.memory().write(base, now)?;
                    left = later;
                }
                let mut header = [0u8; 48];
                self.memory().read(a[1], &mut header)?;
                let word =
                    |at: usize| u64::from_le_bytes(header[at..at + 8].try_into().expect("8 bytes"));
                let (name, control, room) = (word(0), word(32), word(40) as usize);
                if name != 0 {
                    let sender = socket.sender(&received);
                    self.write_name(name, user_address(a[1], 8)?, &sender)?;
                }
                let mut flags = 0;
                if received.whole > received.len {
                    flags |= MSG_TRUNC as u32;
                }
                let mut used = 0;
                if socket.wants_auxdata() {
                    // A control message: its length, SOL_PACKET and
                    // PACKET_AUXDATA, and the data.
                    let mut message = [0u8; 40];
                    message[8..12].copy_from_slice(&(packet::SOL_PACKET as u32).to_le_bytes());
                    message[12..16].copy_from_slice(&(packet::PACKET_AUXDATA as u32).to_le_bytes());
                    message[16..36].copy_from_slice(&packet::auxdata(&received));
                    let len = room.min(36);
                    if len < 36 {
                        flags |= MSG_CTRUNC;
                    }
                    if control != 0 && len >= 16 {
                        message[..8].copy_from_slice(&(len as u64).to_le_bytes());
                        self.memory().write(control, &message[..len])?;
                        used = room.min(message.len());
                    }
                }
                self.memory()
                    .write(user_address(a[1], 40)?, &(used as u64).to_le_bytes())?;
                self.memory()
                    .write(user_address(a[1], 48)?, &flags.to_le_bytes())?;
                let whole = a[2] & MSG_TRUNC != 0;
                Ok(if whole { received.whole } else { received.len } as u64)
            }
            Call::Setsockopt => self.set_packet_option(socket, a),
            Call::Getsockopt => self.packet_option(socket, a),
            _ => Err(Errno::EOPNOTSUPP),
        }
    }

    /// `setsockopt` on a packet socket.
    fn set_packet_option(&mut self, file: &PacketFile, a: [u64; 6]) -> Result<u64> {
        const SOL_SOCKET: u64 = 1;
        let socket = file.socket();
        match (a[1], a[2]) {
            // SO_RCVBUF, SO_RCVBUFFORCE (CAP_NET_ADMIN's, as the socket).
            (SOL_SOCKET, 8 | 33) => {
                let size = self.read_int(a[3], a[4])?;
                let least = kestrel_net::tcp::MIN_RCVBUF;
                socket.set_receive_buffer(kestrel_net::tcp::buffer_size(size, least));
                Ok(0)
            }
            // SO_ATTACH_FILTER, SO_ATTACH_BPF: libpcap filters by itself
            // then.
            (SOL_SOCKET, 26 | 50) => Err(Errno::ENOPROTOOPT),
            // SO_DETACH_FILTER: there is none.
            (SOL_SOCKET, 27) => Err(Errno::ENOENT),
            (SOL_SOCKET, _) => self.setsockopt(None, a[1], a[2], a[3], a[4]).map(|_| 0),
            (packet::SOL_PACKET, option) => {
                match option {
                    packet::PACKET_ADD_MEMBERSHIP | packet::PACKET_DROP_MEMBERSHIP => {
                        let len = a[4] as i32;
                        if len < 0 {
                            return Err(Errno::EINVAL);
                        }
                        let mut bytes = alloc::vec![0; (len as usize).min(16)];
                        self.memory().read(a[3], &mut bytes)?;
                        let (interface, membership) = packet::decode_membership(&bytes)?;
                        if option == packet::PACKET_ADD_MEMBERSHIP {
                            socket.join(interface, membership)?;
                        } else {
                            socket.leave(interface, membership);
                        }
                    }
                    packet::PACKET_AUXDATA => file.set_auxdata(self.read_int(a[3], a[4])? != 0),
                    packet::PACKET_IGNORE_OUTGOING => match self.read_int(a[3], a[4])? {
                        on @ (0 | 1) => socket.set_ignore_outgoing(on == 1),
                        _ => return Err(Errno::EINVAL),
                    },
                    // Which mapped ring. There is none, so only what a
                    // socket begins with is right; this is how programs
                    // find out what the kernel has.
                    packet::PACKET_VERSION => {
                        if self.read_int(a[3], a[4])? != 0 {
                            return Err(Errno::EINVAL);
                        }
                    }
                    // Interfaces are not stacked, and there are no queues
                    // to go around.
                    packet::PACKET_ORIGDEV | packet::PACKET_QDISC_BYPASS => {
                        self.read_int(a[3], a[4])?;
                    }
                    _ => return Err(Errno::ENOPROTOOPT),
                }
                Ok(0)
            }
            _ => Err(Errno::ENOPROTOOPT),
        }
    }

    /// The `int` that a program sets an option to.
    fn read_int(&mut self, value: u64, len: u64) -> Result<i32> {
        if (len as i32) < 4 {
            return Err(Errno::EINVAL);
        }
        let mut bytes = [0u8; 4];
        self.memory().read(value, &mut bytes)?;
        Ok(i32::from_le_bytes(bytes))
    }

    /// `getsockopt` on a packet socket.
    fn packet_option(&mut self, file: &PacketFile, a: [u64; 6]) -> Result<u64> {
        const SOL_SOCKET: u64 = 1;
        let socket = file.socket();
        let int = |value: i32| Vec::from(value.to_le_bytes());
        let answer = match (a[1], a[2]) {
            // SO_TYPE, SO_ERROR, SO_RCVBUF, SO_PROTOCOL, SO_DOMAIN
            (SOL_SOCKET, 3) => int(packet::number_of(socket.style())),
            (SOL_SOCKET, 4) => int(socket.take_error().map_or(0, |error| error.0.into())),
            (SOL_SOCKET, 8) => int(socket.receive_buffer() as i32),
            (SOL_SOCKET, 38) => int(socket.local().protocol.to_be().into()),
            (SOL_SOCKET, 39) => int(packet::AF_PACKET as i32),
            (SOL_SOCKET, _) => {
                return self.getsockopt_answer(None, None, None, a[1], a[2], a[3], a[4]);
            }
            (packet::SOL_PACKET, packet::PACKET_STATISTICS) => {
                let (packets, drops) = socket.take_statistics();
                [packets.to_le_bytes(), drops.to_le_bytes()].concat()
            }
            (packet::SOL_PACKET, packet::PACKET_AUXDATA) => int(file.wants_auxdata().into()),
            (packet::SOL_PACKET, packet::PACKET_IGNORE_OUTGOING) => {
                int(socket.ignores_outgoing().into())
            }
            (
                packet::SOL_PACKET,
                packet::PACKET_VERSION | packet::PACKET_ORIGDEV | packet::PACKET_QDISC_BYPASS,
            ) => int(0),
            _ => return Err(Errno::ENOPROTOOPT),
        };
        self.write_option(a[3], a[4], &answer).map(|()| 0)
    }

    /// Write the value of an option, cut to the length at `len_at`, which
    /// then says how much that was.
    fn write_option(&mut self, value: u64, len_at: u64, answer: &[u8]) -> Result<()> {
        let mut len = [0u8; 4];
        self.memory().read(len_at, &mut len)?;
        let len = usize::try_from(i32::from_le_bytes(len)).map_err(|_| Errno::EINVAL)?;
        let len = len.min(answer.len());
        self.memory().write(value, &answer[..len])?;
        self.memory().write(len_at, &(len as u32).to_le_bytes())
    }

    /// `SO_BINDTODEVICE` and `SO_BINDTOIFINDEX`: bind the Internet socket
    /// at `fd` to an interface. Only CAP_NET_RAW takes a binding back.
    fn bind_to_device(&mut self, fd: u64, inet: Inet, index: u32) -> Result<u64> {
        if inet.device != 0 && self.shared.ids().euid != 0 {
            return Err(Errno::EPERM);
        }
        self.with_socket(fd, |socket| socket.socket().set_device(index))
            .map(|()| 0)
    }

    /// The interface that `SO_BINDTODEVICE` names, by its index; an empty
    /// name is none, 0.
    fn device_named(&mut self, value: u64, len: u64) -> Result<u32> {
        let len = usize::try_from(len as i32).map_err(|_| Errno::EINVAL)?;
        let mut name = [0u8; 16];
        self.memory().read(value, &mut name[..len.min(15)])?;
        let len = name.iter().position(|&byte| byte == 0).unwrap_or(15);
        if len == 0 {
            return Ok(0);
        }
        let name = core::str::from_utf8(&name[..len]).map_err(|_| Errno::ENODEV)?;
        let stack = self.shared.namespaces().net.stack();
        stack.index_of(name).ok_or(Errno::ENODEV)
    }

    /// Run `action` on the socket at `fd`; `ENOTSOCK` if it is not one.
    /// An `O_PATH` descriptor is no file to a socket call: `EBADF`, as
    /// Linux's lookup skips those.
    fn with_socket<R>(&self, fd: u64, action: impl FnOnce(&SocketFile) -> Result<R>) -> Result<R> {
        let file = self.not_path_only(fd)?;
        action(file.socket().ok_or(Errno::ENOTSOCK)?)
    }

    /// `socket`: IPv4 and IPv6 streams (TCP), datagrams (UDP), ping and
    /// raw sockets; Unix domain and packet sockets.
    fn socket(&mut self, domain: u64, kind: u64, protocol: u64) -> Result<u64> {
        const AF_UNIX: u64 = 1;
        const AF_INET: u64 = 2;
        const AF_INET6: u64 = 10;
        const SOCK_STREAM: u64 = 1;
        const SOCK_DGRAM: u64 = 2;
        const SOCK_RAW: u64 = 3;
        if domain == AF_UNIX {
            if !matches!(kind & 0xf, 1 | 2 | 3 | 5) {
                return Err(Errno::ESOCKTNOSUPPORT);
            }
            if protocol > 1 {
                return Err(Errno::EPROTONOSUPPORT);
            }
            let socket = UnixSocket::new(unix_style(kind & 0xf));
            return self.add_file(Arc::new(socket), kind);
        }
        if domain == packet::AF_PACKET {
            // CAP_NET_RAW's.
            if self.shared.ids().euid != 0 {
                return Err(Errno::EPERM);
            }
            let style = packet::style(kind & 0xf).ok_or(Errno::ESOCKTNOSUPPORT)?;
            // The protocol is in the network's byte order.
            let protocol = u16::from_be(protocol as u16);
            let stack = self.shared.namespaces().net.stack();
            return self.add_file(Arc::new(PacketFile::new(stack, style, protocol)), kind);
        }
        let family = match domain {
            AF_INET => Family::V4,
            AF_INET6 => Family::V6,
            _ => return Err(Errno::EAFNOSUPPORT),
        };
        // SOCK_NONBLOCK and SOCK_CLOEXEC are the O_ flags of the same names.
        let (nonblocking, close_on_exec) =
            (kind & abi::O_NONBLOCK != 0, kind & abi::O_CLOEXEC != 0);
        let kind = match (kind & 0xf, protocol, family) {
            (SOCK_STREAM, 0 | 6, _) => Kind::Stream,
            (SOCK_DGRAM, 0 | 17, _) => Kind::Datagram,
            // Ping sockets: every group may have them (ping_group_range
            // is all of them).
            (SOCK_DGRAM, 1, Family::V4) | (SOCK_DGRAM, 58, Family::V6) => Kind::Ping,
            // Protocol 0 is never a raw one; the rest are root's
            // (CAP_NET_RAW).
            (SOCK_RAW, 1..=255, _) => {
                if self.shared.ids().euid != 0 {
                    return Err(Errno::EPERM);
                }
                Kind::Raw(protocol as u8)
            }
            (SOCK_STREAM | SOCK_DGRAM | SOCK_RAW, _, _) => return Err(Errno::EPROTONOSUPPORT),
            _ => return Err(Errno::EINVAL),
        };
        let fd = self.files().add(
            Arc::new(SocketFile::new(
                self.shared.namespaces().net.stack(),
                family,
                kind,
            )),
            close_on_exec,
        )?;
        self.files().set_nonblocking(fd as u64, nonblocking)?;
        Ok(fd as u64)
    }

    /// The address family of the socket at `fd`.
    fn family_of(&self, fd: u64) -> Result<Family> {
        self.with_socket(fd, |socket| Ok(socket.socket().family()))
    }

    /// A `struct sockaddr_in` (or `sockaddr_in6`, for `family` V6) from
    /// the program, its IPv4 address mapped.
    fn read_sockaddr(&mut self, address: u64, len: u64, family: Family) -> Result<Endpoint> {
        const AF_INET: u16 = 2;
        const AF_INET6: u16 = 10;
        // A length below the structure's (RFC 2133's 24 bytes, without
        // the scope, for IPv6), negative, or past the largest address
        // there is.
        let least = match family {
            Family::V4 => 16,
            Family::V6 => 24,
        };
        if !(least..=128).contains(&(len as i32)) {
            return Err(Errno::EINVAL);
        }
        let mut bytes = [0u8; 24];
        self.memory().read(address, &mut bytes[..least as usize])?;
        let port = u16::from_be_bytes([bytes[2], bytes[3]]);
        match (family, u16::from_le_bytes([bytes[0], bytes[1]])) {
            (Family::V4, AF_INET) => Ok(Endpoint {
                port,
                address: kestrel_net::mapped([bytes[4], bytes[5], bytes[6], bytes[7]]),
            }),
            (Family::V6, AF_INET6) => Ok(Endpoint {
                port,
                address: bytes[8..24].try_into().expect("16 bytes"),
            }),
            _ => Err(Errno::EAFNOSUPPORT),
        }
    }

    /// Write `endpoint` as a `struct sockaddr_in` (or `sockaddr_in6`), cut
    /// to the length at `len_at`, which then says how long it is.
    fn write_sockaddr(
        &mut self,
        address: u64,
        len_at: u64,
        endpoint: Endpoint,
        family: Family,
    ) -> Result<()> {
        if address == 0 || len_at == 0 {
            return Ok(());
        }
        let mut len = [0u8; 4];
        self.memory().read(len_at, &mut len)?;
        let mut bytes = [0u8; 28];
        bytes[2..4].copy_from_slice(&endpoint.port.to_be_bytes());
        let size = match family {
            Family::V4 => {
                bytes[..2].copy_from_slice(&2u16.to_le_bytes());
                let v4 = kestrel_net::v4(&endpoint.address).unwrap_or([0; 4]);
                bytes[4..8].copy_from_slice(&v4);
                16
            }
            Family::V6 => {
                bytes[..2].copy_from_slice(&10u16.to_le_bytes());
                bytes[8..24].copy_from_slice(&endpoint.address);
                28
            }
        };
        let room = (u32::from_le_bytes(len) as usize).min(size);
        self.memory().write(address, &bytes[..room])?;
        self.memory().write(len_at, &(size as u32).to_le_bytes())
    }

    fn accept(&mut self, fd: u64, address: u64, len_at: u64, flags: u64) -> Result<u64> {
        let nonblocking = self.files().nonblocking(fd);
        let (socket, peer) = self.with_socket(fd, |listener| listener.accept(nonblocking))?;
        let family = socket.socket().family();
        let new = self
            .files()
            .add(Arc::new(socket), flags & abi::O_CLOEXEC != 0)?;
        self.files()
            .set_nonblocking(new as u64, flags & abi::O_NONBLOCK != 0)?;
        self.write_sockaddr(address, len_at, peer, family)?;
        Ok(new as u64)
    }

    fn send_on(&mut self, fd: u64, data: &[u8], peer: Option<Endpoint>, flags: u64) -> Result<u64> {
        const MSG_DONTWAIT: u64 = 0x40;
        const MSG_NOSIGNAL: u64 = 0x4000;
        const MSG_MORE: u64 = 0x8000;
        let nonblocking = self.files().nonblocking(fd) || flags & MSG_DONTWAIT != 0;
        let more = flags & MSG_MORE != 0;
        self.with_socket(fd, |socket| {
            socket.send(data, peer, more, nonblocking, flags & MSG_NOSIGNAL != 0)
        })
        .map(|len| len as u64)
    }

    fn recv_on(
        &mut self,
        fd: u64,
        buffer: &mut [u8],
        flags: u64,
    ) -> Result<(usize, Option<Endpoint>)> {
        const MSG_DONTWAIT: u64 = 0x40;
        const MSG_OOB: u64 = 1;
        const MSG_PEEK: u64 = 2;
        const MSG_ERRQUEUE: u64 = 0x2000;
        let nonblocking = self.files().nonblocking(fd) || flags & MSG_DONTWAIT != 0;
        self.with_socket(fd, |socket| {
            // No urgent data is ever kept, and the error queue is empty.
            if flags & MSG_OOB != 0 {
                return Err(Errno::EINVAL);
            }
            if flags & MSG_ERRQUEUE != 0 {
                return Err(Errno::EAGAIN);
            }
            socket.recv(buffer, nonblocking, flags & MSG_PEEK != 0)
        })
    }

    /// The `iovec`s of a `struct msghdr`: (address, length) pairs.
    fn iovecs(&mut self, message: u64) -> Result<Vec<(u64, usize)>> {
        let mut header = [0u8; 56];
        self.memory().read(message, &mut header)?;
        let word = |at: usize| u64::from_le_bytes(header[at..at + 8].try_into().expect("8 bytes"));
        let (iov, count) = (word(16), word(24));
        if count > 1024 {
            return Err(Errno::EMSGSIZE);
        }
        let mut list = Vec::new();
        for index in 0..count {
            let mut entry = [0u8; 16];
            self.memory()
                .read(user_address(iov, 16 * index)?, &mut entry)?;
            let base = u64::from_le_bytes(entry[..8].try_into().expect("8 bytes"));
            let len = u64::from_le_bytes(entry[8..].try_into().expect("8 bytes")) as usize;
            list.push((base, len.min(io::MAX_TRANSFER)));
        }
        Ok(list)
    }

    /// `sendmmsg` and `recvmmsg`: `sendmsg` or `recvmsg` on each `struct
    /// mmsghdr` of the vector (a `msghdr`, then the length done), until
    /// one fails; the count done, or the first one's error.
    /// `MSG_WAITFORONE` waits for the first message only.
    fn messages(&mut self, receive: bool, a: [u64; 6]) -> Result<u64> {
        const MMSGHDR: u64 = 64;
        const MSG_DONTWAIT: u64 = 0x40;
        const MSG_WAITFORONE: u64 = 0x1_0000;
        let (fd, vector, count, mut flags) = (a[0], a[1], a[2].min(1024), a[3]);
        // The descriptor first, as Linux checks it.
        let file = self.files().get(fd)?;
        if file.socket().is_none() && file.unix().is_none() && file.packet().is_none() {
            return Err(Errno::ENOTSOCK);
        }
        if receive && a[4] != 0 {
            // The timeout has to be valid; it is not waited on.
            self.timespec(a[4])?;
        }
        let mut done = 0;
        while done < count {
            let header = user_address(vector, done * MMSGHDR)?;
            let result = if self.answers_itself(fd) {
                let call = if receive {
                    Call::Recvmsg
                } else {
                    Call::Sendmsg
                };
                let arguments = [fd, header, flags & !MSG_WAITFORONE, 0, 0, 0];
                if self.is_unix(fd) {
                    self.unix_call(call, arguments)
                } else {
                    self.packet_call(call, arguments)
                }
            } else if receive {
                self.recvmsg(fd, header, flags & !MSG_WAITFORONE)
            } else {
                self.sendmsg(fd, header, flags)
            };
            match result {
                Ok(len) => {
                    self.memory()
                        .write(user_address(header, 56)?, &(len as u32).to_le_bytes())?;
                    done += 1;
                    if receive && flags & MSG_WAITFORONE != 0 {
                        flags |= MSG_DONTWAIT;
                    }
                }
                Err(error) if done == 0 => return Err(error),
                Err(_) => break,
            }
        }
        Ok(done)
    }

    fn sendmsg(&mut self, fd: u64, message: u64, flags: u64) -> Result<u64> {
        let mut header = [0u8; 16];
        self.memory().read(message, &mut header)?;
        let name = u64::from_le_bytes(header[..8].try_into().expect("8 bytes"));
        let name_len = u64::from(u32::from_le_bytes(
            header[8..12].try_into().expect("4 bytes"),
        ));
        let (kind, family) = self.with_socket(fd, |socket| {
            Ok((socket.socket().kind(), socket.socket().family()))
        })?;
        const MSG_OOB: u64 = 1;
        // No out-of-band data on a datagram socket.
        if !kind.is_stream() && flags & MSG_OOB != 0 {
            return Err(Errno::EOPNOTSUPP);
        }
        // A stream ignores the address, as TCP does.
        let peer = if name != 0 && !kind.is_stream() {
            Some(self.read_sockaddr(name, name_len, family)?)
        } else {
            None
        };
        let mut data = Vec::new();
        for (base, len) in self.iovecs(message)? {
            let start = data.len();
            data.resize((start + len).min(io::MAX_TRANSFER), 0);
            let end = data.len();
            self.memory().read(base, &mut data[start..end])?;
        }
        self.send_on(fd, &data, peer, flags)
    }

    fn recvmsg(&mut self, fd: u64, message: u64, flags: u64) -> Result<u64> {
        let iovecs = self.iovecs(message)?;
        let total = iovecs
            .iter()
            .map(|&(_, len)| len)
            .sum::<usize>()
            .min(io::MAX_TRANSFER);
        let mut data = alloc::vec![0; total];
        let (len, from) = self.recv_on(fd, &mut data, flags)?;
        let mut done = 0;
        for (base, room) in iovecs {
            if done == len {
                break;
            }
            let chunk = room.min(len - done);
            self.memory().write(base, &data[done..done + chunk])?;
            done += chunk;
        }
        let mut header = [0u8; 56];
        self.memory().read(message, &mut header)?;
        let name = u64::from_le_bytes(header[..8].try_into().expect("8 bytes"));
        if let (Some(from), true) = (from, name != 0) {
            let family = self.family_of(fd)?;
            self.write_sockaddr(name, user_address(message, 8)?, from, family)?;
        } else {
            self.memory()
                .write(user_address(message, 8)?, &0u32.to_le_bytes())?;
        }
        // No control messages, no flags.
        self.memory()
            .write(user_address(message, 40)?, &0u64.to_le_bytes())?;
        self.memory()
            .write(user_address(message, 48)?, &0u32.to_le_bytes())?;
        Ok(len as u64)
    }

    fn getsockopt(
        &mut self,
        fd: u64,
        level: u64,
        name: u64,
        value: u64,
        len_at: u64,
    ) -> Result<u64> {
        let (status, inet) = self.with_socket(fd, |socket| {
            Ok((socket.socket().connect_status(), Inet::of(socket)))
        })?;
        let error = match status {
            Some(Err(Errno::ENOTCONN)) | Some(Ok(())) | None => 0,
            Some(Err(error)) => i32::from(error.0),
        };
        self.getsockopt_answer(Some(inet), Some(error), None, level, name, value, len_at)
    }

    /// The answer to `getsockopt` on a socket of `kind` (`None`: a Unix
    /// stream), with its pending error and peer if it has them: what
    /// Kestrel knows of the option, zeros for the rest.
    #[allow(clippy::too_many_arguments)]
    fn getsockopt_answer(
        &mut self,
        inet: Option<Inet>,
        error: Option<i32>,
        peer: Option<crate::unix::Ucred>,
        level: u64,
        name: u64,
        value: u64,
        len_at: u64,
    ) -> Result<u64> {
        const SOL_SOCKET: u64 = 1;
        let mut len = [0u8; 4];
        self.memory().read(len_at, &mut len)?;
        let len = i32::from_le_bytes(len);
        if len < 0 {
            return Err(Errno::EINVAL);
        }
        let size = socket_option(level, name, inet, false)?;
        let kind = inet.map(|inet| inet.kind);
        let mut answer = alloc::vec![0u8; size];
        let int =
            |answer: &mut Vec<u8>, value: i32| answer[..4].copy_from_slice(&value.to_le_bytes());
        match (level, name) {
            // SO_TYPE
            (SOL_SOCKET, 3) => int(
                &mut answer,
                match kind {
                    Some(Kind::Datagram | Kind::Ping) => 2,
                    Some(Kind::Raw(_)) => 3,
                    _ => 1,
                },
            ),
            // SO_ERROR
            (SOL_SOCKET, 4) => int(&mut answer, error.unwrap_or(0)),
            // SO_REUSEADDR
            (SOL_SOCKET, 2) => int(&mut answer, i32::from(inet.is_some_and(|inet| inet.reuse))),
            // SO_BROADCAST
            (SOL_SOCKET, 6) => int(
                &mut answer,
                i32::from(inet.is_some_and(|inet| inet.broadcast)),
            ),
            (SOL_SOCKET, SO_BINDTOIFINDEX) => {
                int(&mut answer, inet.map_or(0, |inet| inet.device) as i32);
            }
            // The name with the zero that ends it, for which there has to
            // be room for the longest one; nothing if there is none.
            (SOL_SOCKET, SO_BINDTODEVICE) => {
                let device = inet.map_or(0, |inet| inet.device);
                let stack = self.shared.namespaces().net.stack();
                let mut name = match stack.name_of(device) {
                    Some(_) if len < 16 => return Err(Errno::EINVAL),
                    Some(name) => name.into_bytes(),
                    None => Vec::new(),
                };
                if !name.is_empty() {
                    name.push(0);
                }
                return self.write_option(value, len_at, &name).map(|()| 0);
            }
            // SO_LINGER
            (SOL_SOCKET, 13) => {
                let linger = inet.and_then(|inet| inet.options.linger);
                answer[..4].copy_from_slice(&i32::from(linger.is_some()).to_le_bytes());
                let seconds = linger.map_or(0, |time| time.as_secs() as u32);
                answer[4..8].copy_from_slice(&seconds.to_le_bytes());
            }
            // SO_SNDBUF, SO_RCVBUF: a Unix socket's are Linux's defaults.
            (SOL_SOCKET, 7) => int(
                &mut answer,
                inet.map_or(212_992, |inet| inet.options.snd_buf) as i32,
            ),
            (SOL_SOCKET, 8) => int(
                &mut answer,
                inet.map_or(212_992, |inet| inet.options.rcv_buf) as i32,
            ),
            // SO_KEEPALIVE
            (SOL_SOCKET, 9) => int(
                &mut answer,
                i32::from(inet.is_some_and(|inet| inet.options.keepalive)),
            ),
            // TCP_NODELAY, TCP_MAXSEG, TCP_CORK, TCP_KEEPIDLE, TCP_KEEPINTVL,
            // TCP_KEEPCNT, TCP_USER_TIMEOUT
            (6, 1..=6 | 18) if kind == Some(Kind::Stream) => {
                let inet = inet.expect("an Internet stream");
                let options = inet.options;
                int(
                    &mut answer,
                    match name {
                        1 => i32::from(options.nodelay),
                        2 => inet.max_segment as i32,
                        3 => i32::from(options.cork),
                        4 => options.keep_idle.as_secs() as i32,
                        5 => options.keep_interval.as_secs() as i32,
                        6 => options.keep_count as i32,
                        _ => options.user_timeout.as_millis().min(i32::MAX as u128) as i32,
                    },
                )
            }
            // TCP_INFO
            (6, 11) => {
                if let Some(info) = inet.and_then(|inet| inet.tcp_info) {
                    answer.copy_from_slice(&crate::tcpinfo::encode(&info));
                }
            }
            // SO_PEERCRED: who is at the other end of a Unix connection.
            (SOL_SOCKET, 17) => {
                let (pid, uid, gid) = peer.unwrap_or((0, u32::MAX, u32::MAX));
                let pid = self.local_id(pid);
                let (uid, gid) = (self.shown_id(uid, false), self.shown_id(gid, true));
                answer[..4].copy_from_slice(&pid.to_le_bytes());
                answer[4..8].copy_from_slice(&uid.to_le_bytes());
                answer[8..].copy_from_slice(&gid.to_le_bytes());
            }
            // SO_PROTOCOL, SO_DOMAIN
            (SOL_SOCKET, 38) => int(
                &mut answer,
                match inet.map(|inet| (inet.kind, inet.family)) {
                    Some((Kind::Stream, _)) => 6,
                    Some((Kind::Datagram, _)) => 17,
                    Some((Kind::Ping, Family::V4)) => 1,
                    Some((Kind::Ping, Family::V6)) => 58,
                    Some((Kind::Raw(protocol), _)) => i32::from(protocol),
                    None => 0,
                },
            ),
            (SOL_SOCKET, 39) => int(
                &mut answer,
                match inet.map(|inet| inet.family) {
                    Some(Family::V4) => 2,
                    Some(Family::V6) => 10,
                    None => 1,
                },
            ),
            // IPV6_V6ONLY
            (41, 26) => int(
                &mut answer,
                i32::from(inet.is_some_and(|inet| inet.v6_only)),
            ),
            // ICMP_FILTER, ICMP6_FILTER
            (255, 1) | (58, 1) => {
                let blocked = inet.and_then(|inet| inet.icmp_filter).unwrap_or([0; 8]);
                for (bytes, word) in answer.as_chunks_mut::<4>().0.iter_mut().zip(blocked) {
                    bytes.copy_from_slice(&word.to_le_bytes());
                }
            }
            // IP_HDRINCL
            (0, 3) => int(
                &mut answer,
                i32::from(inet.and_then(|inet| inet.header_included) == Some(true)),
            ),
            // Options a program may set read back as off.
            _ => {}
        }
        let len = (len as usize).min(size);
        self.memory().write(value, &answer[..len])?;
        self.memory().write(len_at, &(len as u32).to_le_bytes())?;
        Ok(0)
    }

    /// `setsockopt` on a socket of `inet` (`None`: a Unix stream): checked
    /// as Linux checks it, and the value read for the caller to act on.
    fn setsockopt(
        &mut self,
        inet: Option<Inet>,
        level: u64,
        name: u64,
        value: u64,
        len: u64,
    ) -> Result<Vec<u8>> {
        let size = socket_option(level, name, inet, true)?;
        let len = len as i32;
        if len < 4.min(size as i32) || len < 0 {
            return Err(Errno::EINVAL);
        }
        let mut bytes = alloc::vec![0u8; (len as usize).min(size)];
        self.memory().read(value, &mut bytes)?;
        Ok(bytes)
    }

    /// For `getsockname`, `getpeername` and `recvfrom`: the length at
    /// `len_at` is readable and not negative, and there is a buffer.
    fn name_room(&mut self, address: u64, len_at: u64) -> Result<()> {
        let mut len = [0u8; 4];
        self.memory().read(len_at, &mut len)?;
        let len = i32::from_le_bytes(len);
        if len < 0 {
            return Err(Errno::EINVAL);
        }
        if address == 0 && len > 0 {
            return Err(Errno::EFAULT);
        }
        Ok(())
    }

    /// `kq_setup`: a queue with `entries` submission slots, mapped into the
    /// program; its sizes and address go to `params`. The descriptor is
    /// closed on `execve`, since the next program does not have the region.
    fn kq_setup(&mut self, entries: u64, params: u64) -> Result<u64> {
        let entries = u32::try_from(entries).map_err(|_| Errno::EINVAL)?;
        let queue = Arc::new(Kq::new(self.shared.pid, entries)?);
        let address = self.memory().map_frames(queue.frames())?;
        let layout = queue.layout();
        let out = kq::Params {
            entries: layout.entries,
            cq_entries: layout.cq_entries,
            address,
            size: layout.size() as u64,
        };
        self.memory().write(params, &out.to_bytes())?;
        let fd = self.files().add(queue, true)?;
        Ok(fd as u64)
    }

    /// `poll` on the `count` entries at `address`.
    fn poll(&mut self, address: u64, count: u64, timeout: Option<Duration>) -> Result<u64> {
        const MAX: u64 = 4096;
        if count > MAX {
            return Err(Errno::EINVAL);
        }
        let mut bytes = alloc::vec![0u8; count as usize * PollFd::SIZE];
        self.memory().read(address, &mut bytes)?;
        let mut fds: Vec<PollFd> = bytes.chunks(PollFd::SIZE).map(PollFd::from_bytes).collect();
        let ready = poll::poll(&self.group.files, &mut fds, timeout)?;
        for (chunk, entry) in bytes.chunks_mut(PollFd::SIZE).zip(&fds) {
            chunk.copy_from_slice(&entry.to_bytes());
        }
        self.memory().write(address, &bytes)?;
        Ok(ready as u64)
    }

    /// How a process ends that signal `number` kills: with a core file,
    /// if the signal leaves one (`SIGSEGV`, `SIGABRT`...), the process
    /// is dumpable, `RLIMIT_CORE` allows and the file could be written.
    fn killed_by(&mut self, number: u8) -> Exit {
        let dumps = signal::default_action(number) == signal::Default::Core
            && self.shared.controls().dumpable
            && self.shared.group_exit().is_none();
        let limit = self
            .group
            .limits
            .lock()
            .get(limits::RLIMIT_CORE)
            .map_or(0, |limit| limit.soft);
        if dumps && limit > 0 && self.dump_core(limit).is_ok() {
            Exit::Core(number)
        } else {
            Exit::Signal(number)
        }
    }

    /// Write `core` in the working directory (`core_pattern`): an ELF core
    /// file with a segment for each mapping, its pages that are in memory
    /// written, the rest left as holes, up to `limit` bytes.
    fn dump_core(&mut self, limit: u64) -> Result<()> {
        const HEADER: u64 = 64;
        const SEGMENT: u64 = 56;
        let regions = self.memory().regions();
        let file = self.vfs.open_as(
            &self.creds(),
            &self.cwd(),
            "core",
            abi::open_options(0o1 | abi::O_CREAT | abi::O_TRUNC, 0o600),
        )?;
        let file = VfsFile::new(file)?;
        // The header, then a program header a mapping, then the pages,
        // each segment at a page boundary.
        let count = regions.len() as u64;
        let mut data_at = (HEADER + SEGMENT * count).next_multiple_of(4096);
        let mut header = alloc::vec![0u8; HEADER as usize];
        header[..4].copy_from_slice(b"\x7fELF");
        header[4] = 2; // 64-bit
        header[5] = 1; // little-endian
        header[6] = 1; // version
        header[16..18].copy_from_slice(&4u16.to_le_bytes()); // ET_CORE
        header[18..20].copy_from_slice(&elf::MACHINE.to_le_bytes());
        header[20..24].copy_from_slice(&1u32.to_le_bytes());
        header[32..40].copy_from_slice(&HEADER.to_le_bytes()); // e_phoff
        header[52..54].copy_from_slice(&(HEADER as u16).to_le_bytes());
        header[54..56].copy_from_slice(&(SEGMENT as u16).to_le_bytes());
        header[56..58].copy_from_slice(&(count as u16).to_le_bytes());
        let mut segments = Vec::new();
        for &(start, end, protection, _) in &regions {
            let mut segment = [0u8; SEGMENT as usize];
            let flags = match protection.0 {
                None => 0u32,
                Some(perms) => {
                    u32::from(protection.1) << 2
                        | u32::from(perms.write) << 1
                        | u32::from(perms.execute)
                }
            };
            let size = if protection.0.is_some() {
                end - start
            } else {
                0
            };
            segment[..4].copy_from_slice(&1u32.to_le_bytes()); // PT_LOAD
            segment[4..8].copy_from_slice(&flags.to_le_bytes());
            segment[8..16].copy_from_slice(&data_at.to_le_bytes());
            segment[16..24].copy_from_slice(&start.to_le_bytes());
            segment[32..40].copy_from_slice(&size.to_le_bytes());
            segment[40..48].copy_from_slice(&(end - start).to_le_bytes());
            segment[48..56].copy_from_slice(&4096u64.to_le_bytes());
            segments.push((start, end, data_at, size));
            header.extend_from_slice(&segment);
            data_at += size;
        }
        file.write_at(0, &header[..(HEADER + SEGMENT * count).min(limit) as usize])?;
        let present = self.memory().present_pages();
        for (start, end, at, size) in segments {
            if size == 0 {
                continue;
            }
            let from = present.partition_point(|&page| page < start);
            for &page in present[from..].iter().take_while(|&&page| page < end) {
                let offset = at + (page - start);
                if offset + 4096 > limit {
                    return Ok(());
                }
                let bytes = self.memory().page_if_present(page);
                if let Some(bytes) = bytes {
                    file.write_at(offset, &bytes)?;
                }
            }
        }
        // The file is as long as its last segment, holes and all.
        file.0.inode().truncate(data_at.min(limit))?;
        Ok(())
    }

    /// An offset a program passes by address for `splice` and
    /// `copy_file_range`: `None` for a null address, `EINVAL` if negative.
    fn offset_at(&mut self, address: u64) -> Result<Option<u64>> {
        if address == 0 {
            return Ok(None);
        }
        let mut bytes = [0u8; 8];
        self.memory().read(address, &mut bytes)?;
        let offset = i64::from_le_bytes(bytes);
        if offset < 0 {
            return Err(Errno::EINVAL);
        }
        Ok(Some(offset as u64))
    }

    /// `splice`: move up to `len` bytes from one descriptor to another,
    /// one of them a pipe, through the kernel. A file's offset may be
    /// given (and moves instead of the file's position); a pipe's may not.
    fn splice(&mut self, a: [u64; 6]) -> Result<u64> {
        const SPLICE_F_NONBLOCK: u64 = 2;
        const SPLICE_F_ALL: u64 = 0xF;
        let (in_fd, in_at, out_fd, out_at, len, flags) = (a[0], a[1], a[2], a[3], a[4], a[5]);
        if flags & !SPLICE_F_ALL != 0 {
            return Err(Errno::EINVAL);
        }
        let from = self.files().get(in_fd)?;
        let to = self.files().get(out_fd)?;
        if !readable(&from) || !writable(&to) {
            return Err(Errno::EBADF);
        }
        let (in_pipe, out_pipe) = (from.pipe().cloned(), to.pipe().cloned());
        if in_pipe.is_none() && out_pipe.is_none() {
            return Err(Errno::EINVAL);
        }
        // What Linux splices: pipes, regular files, sockets and character
        // devices; not event files, directories or the like (EINVAL,
        // before any wait).
        let spliceable = |file: &Arc<dyn File>| {
            file.pipe().is_some()
                || file.socket().is_some()
                || file.unix().is_some()
                || file.packet().is_some()
                || matches!(
                    file.metadata().kind,
                    FileType::Regular | FileType::CharDevice
                ) && (file.vfs().is_some() || file.metadata().kind == FileType::CharDevice)
        };
        if !spliceable(&from) || !spliceable(&to) {
            return Err(Errno::EINVAL);
        }
        if let (Some(a), Some(b)) = (&in_pipe, &out_pipe)
            && Arc::ptr_eq(a, b)
        {
            return Err(Errno::EINVAL);
        }
        if (in_pipe.is_some() && in_at != 0) || (out_pipe.is_some() && out_at != 0) {
            return Err(Errno::ESPIPE);
        }
        if to.vfs().is_some_and(|open| open.options().append) {
            return Err(Errno::EINVAL);
        }
        let mut in_offset = self.offset_at(in_at)?;
        let mut out_offset = self.offset_at(out_at)?;
        if len == 0 {
            return Ok(0);
        }
        let nonblocking = flags & SPLICE_F_NONBLOCK != 0;
        let mut chunk = (len as usize).min(crate::pipe::CAPACITY);
        if let Some(pipe) = &out_pipe {
            match pipe.room() {
                0 if nonblocking => return Err(Errno::EAGAIN),
                0 => {}
                room => chunk = chunk.min(room),
            }
        }
        let mut buffer = alloc::vec![0u8; chunk];
        let read = match in_offset {
            Some(at) => from.read_at(at, &mut buffer)?,
            None if nonblocking && in_pipe.is_some() => from.try_read(&mut buffer)?,
            None => from.read(&mut buffer)?,
        };
        if read == 0 {
            return Ok(0);
        }
        let wrote = match out_offset {
            Some(at) => to.write_at(at, &buffer[..read])?,
            None if nonblocking => to.try_write(&buffer[..read])?,
            None => to.write(&buffer[..read])?,
        };
        if let Some(at) = &mut in_offset {
            *at += read as u64;
            self.memory().write(in_at, &at.to_le_bytes())?;
        }
        if let Some(at) = &mut out_offset {
            *at += wrote as u64;
            self.memory().write(out_at, &at.to_le_bytes())?;
        }
        Ok(wrote as u64)
    }

    /// `tee`: copy up to `len` bytes from one pipe to another, leaving
    /// them in the first.
    fn tee(&mut self, in_fd: u64, out_fd: u64, len: u64, flags: u64) -> Result<u64> {
        const SPLICE_F_NONBLOCK: u64 = 2;
        if flags & !0xF != 0 {
            return Err(Errno::EINVAL);
        }
        let from = self.files().get(in_fd)?;
        let to = self.files().get(out_fd)?;
        if !readable(&from) || !writable(&to) {
            return Err(Errno::EBADF);
        }
        let (Some(source), Some(sink)) = (from.pipe().cloned(), to.pipe().cloned()) else {
            return Err(Errno::EINVAL);
        };
        if Arc::ptr_eq(&source, &sink) {
            return Err(Errno::EINVAL);
        }
        if len == 0 {
            return Ok(0);
        }
        let nonblocking = flags & SPLICE_F_NONBLOCK != 0;
        // Something to copy, or the end.
        if source.is_empty() {
            if source.ended() {
                return Ok(0);
            }
            if nonblocking {
                return Err(Errno::EAGAIN);
            }
            poll::wait_on(&[source.key()], None, || {
                !source.is_empty() || source.ended() || family::interrupted()
            });
            if source.is_empty() {
                return if source.ended() {
                    Ok(0)
                } else {
                    Err(Errno::EINTR)
                };
            }
        }
        let room = sink.room();
        if room == 0 && nonblocking {
            return Err(Errno::EAGAIN);
        }
        let mut buffer = alloc::vec![0u8; (len as usize).min(source.len()).min(room.max(1))];
        let copied = source.peek(&mut buffer);
        to.write(&buffer[..copied]).map(|wrote| wrote as u64)
    }

    /// `vmsplice`: the program's memory into a pipe (its writing end), or
    /// out of it (its reading end), by the `iovec`s at `vectors`.
    fn vmsplice(&mut self, fd: u64, vectors: u64, count: u64, flags: u64) -> Result<u64> {
        const SPLICE_F_NONBLOCK: u64 = 2;
        if flags & !0xF != 0 || count > 1024 {
            return Err(Errno::EINVAL);
        }
        let file = self.files().get(fd)?;
        if file.pipe().is_none() {
            return Err(Errno::EBADF);
        }
        let nonblocking = flags & SPLICE_F_NONBLOCK != 0;
        let mut raw = alloc::vec![0u8; count as usize * 16];
        self.memory().read(vectors, &mut raw)?;
        let vectors: Vec<(u64, usize)> = raw
            .chunks(16)
            .map(|vector| {
                let base = u64::from_le_bytes(vector[..8].try_into().expect("8 bytes"));
                let len = u64::from_le_bytes(vector[8..].try_into().expect("8 bytes"));
                (base, len as usize)
            })
            .collect();
        let mut done = 0usize;
        if file.access_mode() != 0 {
            // Into the pipe: what fits, or (waiting) everything.
            let pipe = file.pipe().cloned().expect("a pipe");
            for (base, len) in vectors {
                let mut data = alloc::vec![0u8; len.min(io::MAX_TRANSFER)];
                self.memory().read(base, &mut data)?;
                // Waiting only while the pipe is full, as Linux does: what
                // fits goes, and the caller comes back for the rest.
                if !nonblocking && done == 0 && pipe.room() == 0 {
                    poll::wait_on(&[pipe.key()], None, || {
                        pipe.room() > 0 || family::interrupted()
                    });
                }
                if pipe.room() == 0 && done > 0 {
                    break;
                }
                let wrote = file.try_write(&data);
                match wrote {
                    Ok(wrote) => done += wrote,
                    Err(error) if done == 0 => return Err(error),
                    Err(_) => break,
                }
                if done < data.len() {
                    break;
                }
            }
        } else {
            for (base, len) in vectors {
                let mut data = alloc::vec![0u8; len.min(io::MAX_TRANSFER)];
                let read = if nonblocking || done > 0 {
                    file.try_read(&mut data)
                } else {
                    file.read(&mut data)
                };
                match read {
                    Ok(0) => break,
                    Ok(read) => {
                        self.memory().write(base, &data[..read])?;
                        done += read;
                        if read < data.len() {
                            break;
                        }
                    }
                    Err(error) if done == 0 => return Err(error),
                    Err(_) => break,
                }
            }
        }
        Ok(done as u64)
    }

    /// `copy_file_range`: copy between two regular files in the kernel,
    /// from and to the given offsets or the files' positions.
    fn copy_file_range(&mut self, a: [u64; 6]) -> Result<u64> {
        let (in_fd, in_at, out_fd, out_at, len, flags) = (a[0], a[1], a[2], a[3], a[4], a[5]);
        if flags != 0 {
            return Err(Errno::EINVAL);
        }
        let from = self.files().get(in_fd)?;
        let to = self.files().get(out_fd)?;
        // In Linux's order: what the files are, then how they are open.
        let (from_meta, to_meta) = (from.metadata(), to.metadata());
        if from_meta.kind == FileType::Directory || to_meta.kind == FileType::Directory {
            return Err(Errno::EISDIR);
        }
        if from_meta.kind != FileType::Regular
            || to_meta.kind != FileType::Regular
            || from.vfs().is_none()
            || to.vfs().is_none()
        {
            return Err(Errno::EINVAL);
        }
        let appending = to.vfs().is_some_and(|open| open.options().append);
        if !readable(&from) || !writable(&to) || appending {
            return Err(Errno::EBADF);
        }
        let in_offset = self.offset_at(in_at)?;
        let out_offset = self.offset_at(out_at)?;
        let start_in = in_offset.unwrap_or_else(|| from.vfs().map_or(0, |open| open.position()));
        let start_out = out_offset.unwrap_or_else(|| to.vfs().map_or(0, |open| open.position()));
        let (Some(end_in), Some(end_out)) = (start_in.checked_add(len), start_out.checked_add(len))
        else {
            return Err(Errno::EOVERFLOW);
        };
        // Past the largest file there is.
        if end_in > i64::MAX as u64 || end_out > i64::MAX as u64 {
            return Err(Errno::EFBIG);
        }
        // Within one file, the ranges may not overlap.
        let same = (from_meta.device, from_meta.inode) == (to_meta.device, to_meta.inode);
        if same && start_in < start_out + len && start_out < start_in + len {
            return Err(Errno::EINVAL);
        }
        // RLIMIT_FSIZE holds for the end written to.
        if len > 0 {
            self.size_within_limit(start_out + len)?;
        }
        let mut buffer = alloc::vec![0u8; (len as usize).min(64 * 1024)];
        let mut done = 0u64;
        while done < len {
            let want = buffer.len().min((len - done) as usize);
            let read = from.read_at(start_in + done, &mut buffer[..want])?;
            if read == 0 {
                break;
            }
            let wrote = to.write_at(start_out + done, &buffer[..read])?;
            done += wrote as u64;
            if wrote < read {
                break;
            }
        }
        // Positions move only where no offset was given.
        match in_offset {
            Some(at) => self.memory().write(in_at, &(at + done).to_le_bytes())?,
            None => {
                if let Some(open) = from.vfs() {
                    open.seek((start_in + done) as i64, Whence::Start)?;
                }
            }
        }
        match out_offset {
            Some(at) => self.memory().write(out_at, &(at + done).to_le_bytes())?,
            None => {
                if let Some(open) = to.vfs() {
                    open.seek((start_out + done) as i64, Whence::Start)?;
                }
            }
        }
        Ok(done)
    }

    /// `adjtimex`: the clock's discipline, as NTP sees it, in the
    /// `struct timex` at `address`. What is set is kept and read back;
    /// the clock runs at its own rate. `ADJ_SETOFFSET` moves the wall
    /// clock. Checked as Linux checks it.
    fn adjtimex(&mut self, address: u64) -> Result<u64> {
        const ADJ_OFFSET: u32 = 0x1;
        const ADJ_FREQUENCY: u32 = 0x2;
        const ADJ_MAXERROR: u32 = 0x4;
        const ADJ_ESTERROR: u32 = 0x8;
        const ADJ_STATUS: u32 = 0x10;
        const ADJ_TIMECONST: u32 = 0x20;
        const ADJ_TAI: u32 = 0x80;
        const ADJ_SETOFFSET: u32 = 0x100;
        const ADJ_NANO: u32 = 0x2000;
        const ADJ_TICK: u32 = 0x4000;
        const ADJ_ADJTIME: u32 = 0x8000;
        const ADJ_OFFSET_SINGLESHOT: u32 = 0x8001;
        const ADJ_OFFSET_READONLY: u32 = 0x2000;
        const STA_UNSYNC: i32 = 0x40;
        const TIME_OK: u64 = 0;
        const TIME_ERROR: u64 = 5;
        let mut raw = [0u8; 208];
        self.memory().read(address, &mut raw)?;
        let int = |raw: &[u8; 208], at: usize| {
            i32::from_le_bytes(raw[at..at + 4].try_into().expect("4 bytes"))
        };
        let long = |raw: &[u8; 208], at: usize| {
            i64::from_le_bytes(raw[at..at + 8].try_into().expect("8 bytes"))
        };
        let modes = int(&raw, 0) as u32;
        let privileged = self.shared.ids().euid == 0;
        if modes & ADJ_ADJTIME != 0 {
            // adjtime's form: the offset alone.
            if modes & ADJ_OFFSET_SINGLESHOT != ADJ_OFFSET_SINGLESHOT {
                return Err(Errno::EINVAL);
            }
            if modes & ADJ_OFFSET_READONLY == 0 && !privileged {
                return Err(Errno::EPERM);
            }
        } else {
            if modes != 0 && !privileged {
                return Err(Errno::EPERM);
            }
            // The tick, in microseconds, within 10% of 1/USER_HZ.
            if modes & ADJ_TICK != 0 && !(9_000..=11_000).contains(&long(&raw, 88)) {
                return Err(Errno::EINVAL);
            }
        }
        if modes & ADJ_SETOFFSET != 0 {
            let seconds = long(&raw, 72);
            let fraction = long(&raw, 80);
            let limit = if modes & ADJ_NANO != 0 {
                1_000_000_000
            } else {
                1_000_000
            };
            if !(0..limit).contains(&fraction) {
                return Err(Errno::EINVAL);
            }
            let nanos = if modes & ADJ_NANO != 0 {
                fraction
            } else {
                fraction * 1000
            };
            let shift = i128::from(seconds) * 1_000_000_000 + i128::from(nanos);
            let now = wall_clock().as_nanos() as i128;
            set_wall_clock(Duration::from_nanos((now + shift).max(0) as u64));
        }
        let state = {
            let mut timex = TIMEX.lock();
            if modes & ADJ_ADJTIME == 0 {
                if modes & ADJ_OFFSET != 0 {
                    timex.offset = long(&raw, 8);
                }
                if modes & ADJ_FREQUENCY != 0 {
                    // At most 500 parts per million, in 16.16.
                    timex.frequency = long(&raw, 16).clamp(-(500 << 16), 500 << 16);
                }
                if modes & ADJ_MAXERROR != 0 {
                    timex.max_error = long(&raw, 24);
                }
                if modes & ADJ_ESTERROR != 0 {
                    timex.estimated_error = long(&raw, 32);
                }
                if modes & ADJ_STATUS != 0 {
                    timex.status = int(&raw, 40);
                }
                if modes & ADJ_TIMECONST != 0 {
                    timex.constant = long(&raw, 48);
                }
                if modes & ADJ_TICK != 0 {
                    timex.tick = long(&raw, 88);
                }
                if modes & ADJ_TAI != 0 {
                    timex.tai = long(&raw, 48) as i32;
                }
            }
            *timex
        };
        // What the clock is now.
        let now = wall_clock();
        let mut out = raw;
        let put = |out: &mut [u8; 208], at: usize, bytes: &[u8]| {
            out[at..at + bytes.len()].copy_from_slice(bytes)
        };
        put(&mut out, 8, &state.offset.to_le_bytes());
        put(&mut out, 16, &state.frequency.to_le_bytes());
        put(&mut out, 24, &state.max_error.to_le_bytes());
        put(&mut out, 32, &state.estimated_error.to_le_bytes());
        put(&mut out, 40, &state.status.to_le_bytes());
        put(&mut out, 48, &state.constant.to_le_bytes());
        put(&mut out, 56, &1i64.to_le_bytes());
        put(&mut out, 64, &(500i64 << 16).to_le_bytes());
        put(&mut out, 72, &now.as_secs().to_le_bytes());
        let fraction = if modes & ADJ_NANO != 0 {
            u64::from(now.subsec_nanos())
        } else {
            u64::from(now.subsec_micros())
        };
        put(&mut out, 80, &fraction.to_le_bytes());
        put(&mut out, 88, &state.tick.to_le_bytes());
        put(&mut out, 160, &state.tai.to_le_bytes());
        self.memory().write(address, &out)?;
        Ok(if state.status & STA_UNSYNC != 0 {
            TIME_ERROR
        } else {
            TIME_OK
        })
    }

    /// `name_to_handle_at`: a handle for the file at `path` (its file
    /// system and inode, 16 bytes), into the `struct file_handle` at
    /// `handle`, and its mount's ID. The file is remembered so that
    /// `open_by_handle_at` finds it.
    fn name_to_handle(
        &mut self,
        directory: u64,
        path: u64,
        handle: u64,
        mount_at: u64,
        flags: u64,
    ) -> Result<u64> {
        const AT_HANDLE_FID: u64 = 0x200;
        const AT_SYMLINK_FOLLOW: u64 = 0x400;
        const MAX_HANDLE_SZ: u32 = 128;
        const SIZE: u32 = 16;
        if flags & !(AT_SYMLINK_FOLLOW | AT_EMPTY_PATH | AT_HANDLE_FID) != 0 {
            return Err(Errno::EINVAL);
        }
        let path = self.path(path)?;
        let location = if path.is_empty() && flags & AT_EMPTY_PATH != 0 {
            if directory == AT_FDCWD {
                self.cwd()
            } else {
                let file = self.files().get(directory)?;
                file.vfs().ok_or(Errno::EBADF)?.location().clone()
            }
        } else {
            let base = self.base(directory, &path)?;
            self.vfs
                .resolve_as(&self.creds(), &base, &path, flags & AT_SYMLINK_FOLLOW != 0)?
        };
        let mut size = [0u8; 4];
        self.memory().read(handle, &mut size)?;
        let room = u32::from_le_bytes(size);
        if room > MAX_HANDLE_SZ {
            return Err(Errno::EINVAL);
        }
        let metadata = location.inode().metadata();
        // In Linux's order: the mount ID, then the handle (or only how
        // much room it takes), then EOVERFLOW if there was too little.
        self.memory()
            .write(mount_at, &(metadata.device as i32).to_le_bytes())?;
        if room < SIZE {
            self.memory().write(handle, &SIZE.to_le_bytes())?;
            return Err(Errno::EOVERFLOW);
        }
        let mut out = [0u8; 8 + SIZE as usize];
        out[..4].copy_from_slice(&SIZE.to_le_bytes());
        out[4..8].copy_from_slice(&1i32.to_le_bytes());
        out[8..16].copy_from_slice(&metadata.device.to_le_bytes());
        out[16..24].copy_from_slice(&metadata.inode.to_le_bytes());
        self.memory().write(handle, &out)?;
        HANDLES
            .lock()
            .insert((metadata.device, metadata.inode), location);
        Ok(0)
    }

    /// `open_by_handle_at`: open the file a handle names (root's:
    /// CAP_DAC_READ_SEARCH), with `flags` as `open` takes them.
    fn open_by_handle(&mut self, mount_fd: u64, handle: u64, flags: u64) -> Result<u64> {
        if self.shared.ids().euid != 0 {
            return Err(Errno::EPERM);
        }
        // The file system the handle is on: that of the descriptor, or
        // of the working directory.
        let mount = if mount_fd as i32 == AT_FDCWD as i32 {
            self.cwd().inode().metadata().device
        } else {
            let file = self.files().get(mount_fd)?;
            file.metadata().device
        };
        let mut header = [0u8; 8];
        self.memory().read(handle, &mut header)?;
        let size = u32::from_le_bytes(header[..4].try_into().expect("4 bytes"));
        if size == 0 || size > 128 {
            return Err(Errno::EINVAL);
        }
        let mut bytes = alloc::vec![0u8; size as usize];
        self.memory().read(user_address(handle, 8)?, &mut bytes)?;
        if size != 16 {
            return Err(Errno::ESTALE);
        }
        let device = u64::from_le_bytes(bytes[..8].try_into().expect("8 bytes"));
        let inode = u64::from_le_bytes(bytes[8..].try_into().expect("8 bytes"));
        if device != mount {
            return Err(Errno::ESTALE);
        }
        let location = HANDLES
            .lock()
            .get(&(device, inode))
            .cloned()
            .ok_or(Errno::ESTALE)?;
        // A file removed since is gone.
        if location.inode().metadata().links == 0 {
            return Err(Errno::ESTALE);
        }
        let file = self.vfs.open_location(
            &self.creds(),
            location,
            abi::open_options(flags & !(abi::O_CREAT | 0o200), 0),
        )?;
        let file: Arc<dyn File> = if flags & abi::O_PATH != 0 {
            Arc::new(VfsFile::path_only(file))
        } else {
            Arc::new(VfsFile::new(file)?)
        };
        self.add_file(file, flags)
    }

    /// `ptrace`: being traced by the parent, attaching to a process,
    /// letting a stopped tracee go on (with a signal, or killed, or
    /// detached), its memory and its stop signal. Registers and stepping
    /// are not had yet (EIO).
    fn ptrace(&mut self, request: u64, pid: u64, address: u64, data: u64) -> Result<u64> {
        const TRACEME: u64 = 0;
        const PEEKTEXT: u64 = 1;
        const PEEKDATA: u64 = 2;
        const PEEKUSER: u64 = 3;
        const POKETEXT: u64 = 4;
        const POKEDATA: u64 = 5;
        const POKEUSER: u64 = 6;
        const CONT: u64 = 7;
        const KILL: u64 = 8;
        const SINGLESTEP: u64 = 9;
        const ATTACH: u64 = 16;
        const DETACH: u64 = 17;
        const SYSCALL: u64 = 24;
        const SETOPTIONS: u64 = 0x4200;
        const GETSIGINFO: u64 = 0x4202;
        const SETSIGINFO: u64 = 0x4203;
        const SEIZE: u64 = 0x4206;
        /// The end of `struct user` and where its debug registers are.
        #[cfg(not(target_arch = "aarch64"))]
        const USER_SIZE: u64 = 928;
        #[cfg(target_arch = "aarch64")]
        const USER_SIZE: u64 = 0;
        if request == TRACEME {
            if self.shared.tracer().is_some() {
                return Err(Errno::EPERM);
            }
            let parent = self.shared.parent_pid();
            self.shared.set_tracer((parent != 0).then_some(parent));
            return Ok(0);
        }
        let target = self.find_local(pid as u32).ok_or(Errno::ESRCH)?;
        if matches!(request, ATTACH | SEIZE) {
            if target.pid == self.shared.pid || target.tracer().is_some() {
                return Err(Errno::EPERM);
            }
            // Privilege, or the same user (the target's real, effective
            // and saved IDs all the caller's).
            let (mine, theirs) = (self.shared.ids(), target.ids());
            let same = [theirs.ruid, theirs.euid, theirs.suid]
                .iter()
                .all(|&id| id == mine.ruid);
            if mine.euid != 0 && !same {
                return Err(Errno::EPERM);
            }
            target.set_tracer(Some(self.shared.pid));
            if request == ATTACH {
                target.send(signal::SIGSTOP);
            }
            return Ok(0);
        }
        // Everything else is for the tracer, of a tracee stopped for it
        // (but PTRACE_KILL).
        if target.tracer() != Some(self.shared.pid) {
            return Err(Errno::ESRCH);
        }
        let stopped = target.trace_stopped().is_some();
        if !stopped && request != KILL {
            return Err(Errno::ESRCH);
        }
        let signal_of = |data: u64| -> Result<Option<u8>> {
            match data {
                0 => Ok(None),
                number if number <= u64::from(signal::NSIG) => Ok(Some(number as u8)),
                _ => Err(Errno::EIO),
            }
        };
        let inspect = || target.inspect().ok_or(Errno::ESRCH);
        match request {
            PEEKTEXT | PEEKDATA => {
                let word = inspect()?.peek(address).map_err(|_| Errno::EIO)?;
                // The C library passes where the word goes.
                self.memory().write(data, &word.to_le_bytes())?;
                Ok(0)
            }
            POKETEXT | POKEDATA => inspect()?
                .poke(address, data)
                .map(|()| 0)
                .map_err(|_| Errno::EIO),
            // struct user: aligned offsets within it; nothing is kept in it.
            PEEKUSER | POKEUSER => {
                if !(0..USER_SIZE).contains(&address) || !address.is_multiple_of(8) {
                    return Err(Errno::EIO);
                }
                if request == PEEKUSER {
                    self.memory().write(data, &0u64.to_le_bytes())?;
                }
                Ok(0)
            }
            CONT | SYSCALL => target.ptrace_resume(signal_of(data)?).map(|()| 0),
            SINGLESTEP => Err(Errno::EIO),
            KILL => {
                target.send(signal::SIGKILL);
                let _ = target.ptrace_resume(None);
                Ok(0)
            }
            DETACH => {
                let signal = signal_of(data)?;
                target.set_tracer(None);
                target.ptrace_resume(signal).map(|()| 0)
            }
            GETSIGINFO => {
                let info = target.trace_stopped().ok_or(Errno::ESRCH)?;
                let info = crate::namespace::info_seen_in(info, &self.shared.namespaces());
                self.memory().write(data, &info.to_bytes())?;
                Ok(0)
            }
            SETSIGINFO | SETOPTIONS => Ok(0),
            _ => Err(Errno::EIO),
        }
    }

    /// `timer_create`: a POSIX timer on `clock`, telling as the
    /// `struct sigevent` at `event` says (`SIGALRM` with the timer's id
    /// without one); its id goes to `id_at`.
    fn timer_create(&mut self, clock: u64, event: u64, id_at: u64) -> Result<u64> {
        use crate::posixtimer::{Clock, Notify};
        const SIGEV_SIGNAL: i32 = 0;
        const SIGEV_NONE: i32 = 1;
        const SIGEV_THREAD: i32 = 2;
        const SIGEV_THREAD_ID: i32 = 4;
        let clock = match clock as i32 {
            0 => Clock::Real,
            1 | 7 => Clock::Monotonic,
            2 => Clock::Process,
            3 => Clock::Thread(self.thread.tid),
            // The alarm clocks wake a suspended machine: CAP_WAKE_ALARM.
            8 | 9 if self.shared.ids().euid != 0 => return Err(Errno::EPERM),
            8 => Clock::Real,
            9 => Clock::Monotonic,
            // CPU-time clocks of this process or of its threads.
            id if id < 0 && id & 3 != 3 => {
                let pid = !(id >> 3) as u32;
                if id & 4 != 0 {
                    let thread = if pid == 0 {
                        self.thread.tid
                    } else {
                        self.global_id(pid).ok_or(Errno::EINVAL)?
                    };
                    let ours = family::find_thread(thread)
                        .and_then(|thread| thread.process())
                        .is_some_and(|process| process.pid == self.shared.pid);
                    if !ours {
                        return Err(Errno::EINVAL);
                    }
                    Clock::Thread(thread)
                } else if pid == 0 || self.global_id(pid) == Some(self.shared.pid) {
                    Clock::Process
                } else {
                    return Err(Errno::EINVAL);
                }
            }
            _ => return Err(Errno::EINVAL),
        };
        let notify = if event == 0 {
            None
        } else {
            let mut raw = [0u8; 20];
            self.memory().read(event, &mut raw)?;
            let value = u64::from_le_bytes(raw[..8].try_into().expect("8 bytes"));
            let number = i32::from_le_bytes(raw[8..12].try_into().expect("4 bytes"));
            let how = i32::from_le_bytes(raw[12..16].try_into().expect("4 bytes"));
            let tid = i32::from_le_bytes(raw[16..20].try_into().expect("4 bytes"));
            let valid = (1..=i32::from(signal::NSIG)).contains(&number);
            Some(match how {
                SIGEV_NONE => Notify {
                    signal: None,
                    thread: None,
                },
                SIGEV_SIGNAL | SIGEV_THREAD if valid => Notify {
                    signal: Some((number as u8, value)),
                    thread: None,
                },
                SIGEV_THREAD_ID if valid => {
                    // A thread of this process.
                    let ours = self
                        .find_thread_local(tid as u32)
                        .and_then(|thread| thread.process())
                        .is_some_and(|process| process.pid == self.shared.pid);
                    if !ours {
                        return Err(Errno::EINVAL);
                    }
                    Notify {
                        signal: Some((number as u8, value)),
                        thread: Some(tid as u32),
                    }
                }
                _ => return Err(Errno::EINVAL),
            })
        };
        let id = crate::posixtimer::create(self.shared.pid, clock, notify)?;
        if let Err(error) = self.memory().write(id_at, &id.to_le_bytes()) {
            let _ = crate::posixtimer::delete(self.shared.pid, id);
            return Err(error);
        }
        Ok(0)
    }

    /// `mq_open`: a descriptor of the queue `name`, made if `O_CREAT`
    /// asks, with the `struct mq_attr` at `attributes` or the defaults.
    fn mq_open(&mut self, name: u64, flags: u64, mode: u64, attributes: u64) -> Result<u64> {
        const O_CREAT: u64 = 0o100;
        const O_EXCL: u64 = 0o200;
        let name = self.path(name)?;
        let access = flags & 3;
        if access == 3 {
            return Err(Errno::EINVAL);
        }
        let create = flags & O_CREAT != 0;
        let attributes = if create && attributes != 0 {
            let mut raw = [0u8; 32];
            self.memory().read(attributes, &mut raw)?;
            let long = |at: usize| i64::from_le_bytes(raw[at..at + 8].try_into().expect("8 bytes"));
            let (max_messages, message_size) = (long(8), long(16));
            if max_messages <= 0 || message_size <= 0 {
                return Err(Errno::EINVAL);
            }
            Some(crate::mqueue::Attributes {
                max_messages: max_messages as u64,
                message_size: message_size as u64,
            })
        } else {
            None
        };
        let mode = (mode as u32 & 0o777 & !self.umask()) as u16;
        let (queue, made) = crate::mqueue::open(
            &self.ipc(),
            &name,
            create,
            flags & O_EXCL != 0,
            mode,
            attributes,
            access != 1,
            access != 0,
            &self.shared.ids(),
        )?;
        queue
            .nonblocking
            .store(flags & abi::O_NONBLOCK != 0, Ordering::Relaxed);
        // Linux's message queue descriptors are close-on-exec.
        let added = self.add_file(Arc::new(queue), flags | abi::O_CLOEXEC);
        if added.is_err() && made {
            crate::mqueue::unmake(&self.ipc(), &name);
        }
        added
    }

    /// The absolute `CLOCK_REALTIME` timeout of `mq_timedsend` and
    /// `mq_timedreceive` (none for a null address), checked up front.
    fn mq_deadline(&mut self, address: u64) -> Result<Option<Duration>> {
        if address == 0 {
            return Ok(None);
        }
        self.timespec(address).map(Some)
    }

    /// Set `target`'s scheduling as asked, with Linux's checks: a known
    /// policy, a priority of 1 to 99 for the real-time ones and 0 for the
    /// others, real-time and deadline policies for root only (no
    /// RLIMIT_RTPRIO), another user's process for root only.
    fn set_scheduling(&self, target: &Arc<Shared>, scheduling: family::Scheduling) -> Result<()> {
        let priority = scheduling.priority;
        match scheduling.policy {
            SCHED_FIFO | SCHED_RR if (1..=99).contains(&priority) => {}
            SCHED_OTHER | SCHED_BATCH | SCHED_IDLE | SCHED_DEADLINE if priority == 0 => {}
            _ => return Err(Errno::EINVAL),
        }
        if scheduling.policy == SCHED_DEADLINE {
            // runtime <= deadline <= period (a period of 0 is the deadline).
            let period = if scheduling.period == 0 {
                scheduling.deadline
            } else {
                scheduling.period
            };
            if scheduling.runtime < 1024
                || scheduling.runtime > scheduling.deadline
                || scheduling.deadline > period
            {
                return Err(Errno::EINVAL);
            }
        }
        let (mine, theirs) = (self.shared.ids(), target.ids());
        if mine.euid != 0 {
            if matches!(scheduling.policy, SCHED_FIFO | SCHED_RR | SCHED_DEADLINE) {
                return Err(Errno::EPERM);
            }
            if mine.euid != theirs.euid && mine.euid != theirs.ruid {
                return Err(Errno::EPERM);
            }
        }
        target.with_controls(|controls| controls.scheduling = scheduling);
        Ok(())
    }

    /// `sched_setattr`: a `struct sched_attr` (48 bytes or more, its size
    /// first) for `pid`.
    fn sched_setattr(&mut self, pid: u64, address: u64, flags: u64) -> Result<u64> {
        const VERSION_0: u32 = 48;
        const SCHED_FLAG_ALL: u64 = 0x7F;
        if (pid as i32) < 0 || address == 0 || flags != 0 {
            return Err(Errno::EINVAL);
        }
        let mut size = [0u8; 4];
        self.memory().read(address, &mut size)?;
        let size = match u32::from_le_bytes(size) {
            0 => VERSION_0,
            size if !(VERSION_0..=4096).contains(&size) => {
                // Linux says how large it wants it.
                self.memory().write(address, &VERSION_0.to_le_bytes())?;
                return Err(Errno::E2BIG);
            }
            size => size,
        };
        let mut raw = alloc::vec![0u8; size as usize];
        self.memory().read(address, &mut raw)?;
        // What follows the fields Kestrel knows has to be zeros.
        if raw[VERSION_0 as usize..].iter().any(|&byte| byte != 0) {
            self.memory().write(address, &VERSION_0.to_le_bytes())?;
            return Err(Errno::E2BIG);
        }
        let word = |at: usize| u32::from_le_bytes(raw[at..at + 4].try_into().expect("4 bytes"));
        let long = |at: usize| u64::from_le_bytes(raw[at..at + 8].try_into().expect("8 bytes"));
        let attr_flags = long(8);
        if attr_flags & !SCHED_FLAG_ALL != 0 {
            return Err(Errno::EINVAL);
        }
        let nice = word(16) as i32;
        let scheduling = family::Scheduling {
            policy: word(4),
            priority: word(20),
            flags: attr_flags & family::SCHED_RESET_ON_FORK,
            runtime: long(24),
            deadline: long(32),
            period: long(40),
        };
        let target = self.affinity_target(pid)?;
        self.set_scheduling(&target, scheduling)?;
        if matches!(scheduling.policy, SCHED_OTHER | SCHED_BATCH) {
            target.set_nice(nice);
        }
        Ok(0)
    }

    /// `sched_getattr`: `pid`'s `struct sched_attr`, in `size` bytes.
    fn sched_getattr(&mut self, pid: u64, address: u64, size: u64, flags: u64) -> Result<u64> {
        const VERSION_0: u64 = 48;
        if (pid as i32) < 0 || address == 0 || flags != 0 || !(VERSION_0..=4096).contains(&size) {
            return Err(Errno::EINVAL);
        }
        let target = self.affinity_target(pid)?;
        let scheduling = target.controls().scheduling;
        let mut out = [0u8; VERSION_0 as usize];
        out[..4].copy_from_slice(&(VERSION_0 as u32).to_le_bytes());
        out[4..8].copy_from_slice(&scheduling.policy.to_le_bytes());
        out[8..16].copy_from_slice(&scheduling.flags.to_le_bytes());
        let nice = target.nice.load(Ordering::Relaxed);
        out[16..20].copy_from_slice(&nice.to_le_bytes());
        out[20..24].copy_from_slice(&scheduling.priority.to_le_bytes());
        out[24..32].copy_from_slice(&scheduling.runtime.to_le_bytes());
        out[32..40].copy_from_slice(&scheduling.deadline.to_le_bytes());
        out[40..48].copy_from_slice(&scheduling.period.to_le_bytes());
        self.memory().write(address, &out)?;
        Ok(0)
    }

    /// After the program ran: the CPU-time timers that are due go off
    /// (`SIGVTALRM`, `SIGPROF`), and `RLIMIT_CPU` is held: `SIGXCPU` at
    /// the soft limit and every second after, `SIGKILL` at the hard one.
    fn cpu_time_passed(&mut self) {
        let limit = self
            .group
            .limits
            .lock()
            .get(limits::RLIMIT_CPU)
            .unwrap_or(Limit::new(limits::INFINITY, limits::INFINITY));
        let posix = crate::posixtimer::has_cpu_timers(self.shared.pid);
        if posix {
            crate::posixtimer::check_cpu(self.shared.pid);
        }
        let watched = self.group.cpu_timers.lock().armed();
        if !watched && limit.soft == limits::INFINITY && limit.hard == limits::INFINITY {
            return;
        }
        let times = self.shared.times();
        let mut signals = Vec::new();
        {
            let mut timers = self.group.cpu_timers.lock();
            if fire(&mut timers.user, times.user) {
                signals.push(SIGVTALRM);
            }
            if fire(&mut timers.all, times.total) {
                signals.push(SIGPROF);
            }
            let seconds = |limit: u64| Duration::from_secs(limit);
            if limit.hard != limits::INFINITY && times.total >= seconds(limit.hard) {
                signals.push(signal::SIGKILL);
            } else if limit.soft != limits::INFINITY && times.total >= seconds(limit.soft) {
                let next = timers.next_xcpu.unwrap_or(seconds(limit.soft));
                if times.total >= next {
                    signals.push(signal::SIGXCPU);
                    timers.next_xcpu = Some(next + Duration::from_secs(1));
                }
            }
        }
        for number in signals {
            self.shared.send(number);
        }
    }

    /// `getitimer` and `setitimer`'s CPU-time timers: `ITIMER_VIRTUAL`
    /// (1) counts user time, `ITIMER_PROF` (2) all. Sets `new` (an
    /// interval and a value; a zero value disarms), and gives the old one
    /// as what is left and its interval.
    fn cpu_itimer(
        &mut self,
        which: u64,
        new: Option<(Duration, Duration)>,
    ) -> Option<(Duration, Duration)> {
        let times = self.shared.times();
        let now = if which == 1 { times.user } else { times.total };
        let mut timers = self.group.cpu_timers.lock();
        let slot = if which == 1 {
            &mut timers.user
        } else {
            &mut timers.all
        };
        let old =
            slot.map(|(at, every)| (at.saturating_sub(now).max(Duration::from_micros(1)), every));
        if let Some((interval, value)) = new {
            *slot = (!value.is_zero()).then(|| (now + value, interval));
            let posix = crate::posixtimer::has_cpu_timers(self.shared.pid);
            self.shared
                .cpu_timers_armed
                .store(timers.armed() || posix, Ordering::Relaxed);
            crate::cpuwatch::watch();
        }
        old
    }

    /// The time of a CPU-time clock: `CLOCK_PROCESS_CPUTIME_ID` (2),
    /// `CLOCK_THREAD_CPUTIME_ID` (3), or one of another process or
    /// thread (a negative id: `~pid << 3`, 4 for a thread, then what to
    /// count: 0 all, 1 user, 2 all). `None` for another kind of clock.
    fn cpu_clock(&self, id: u64) -> Option<Result<Duration>> {
        let id = id as i32;
        let times = match id {
            2 => self.shared.times(),
            3 => self.thread.times(),
            id if id < 0 => {
                if id & 3 == 3 {
                    return Some(Err(Errno::EINVAL));
                }
                let pid = !(id >> 3) as u32;
                let times = if id & 4 != 0 {
                    // A thread of the caller's own process.
                    let thread = if pid == 0 {
                        Some(self.thread.clone())
                    } else {
                        self.find_thread_local(pid).filter(|thread| {
                            thread.process().is_some_and(|p| p.pid == self.shared.pid)
                        })
                    };
                    thread.map(|thread| thread.times())
                } else if pid == 0 {
                    Some(self.shared.times())
                } else {
                    self.find_local(pid).map(|process| process.times())
                };
                match times {
                    Some(times) if id & 3 == 1 => {
                        return Some(Ok(times.user));
                    }
                    Some(times) => times,
                    None => return Some(Err(Errno::EINVAL)),
                }
            }
            _ => return None,
        };
        Some(Ok(times.total))
    }

    /// The process `sched_setaffinity` and `sched_getaffinity` mean: a
    /// thread or process by id, 0 for the caller.
    /// The thread `id` names for the affinity calls (0: the caller): its
    /// process, and the task that runs it, if one does.
    fn affinity_thread(
        &self,
        id: u64,
    ) -> Result<(Arc<Shared>, Option<Arc<kestrel_core::task::Task>>)> {
        if id as u32 == 0 {
            return Ok((
                self.shared.clone(),
                Some(kestrel_core::task::Task::current()),
            ));
        }
        let thread = self.find_thread_local(id as u32).ok_or(Errno::ESRCH)?;
        let process = thread.process().ok_or(Errno::ESRCH)?;
        Ok((process, thread.task()))
    }

    fn affinity_target(&self, id: u64) -> Result<Arc<Shared>> {
        match id as u32 {
            0 => Ok(self.shared.clone()),
            id => self
                .find_thread_local(id)
                .and_then(|thread| thread.process())
                .or_else(|| self.find_local(id))
                .ok_or(Errno::ESRCH),
        }
    }

    /// `prctl`: what a process sets about itself.
    fn prctl(&mut self, a: [u64; 6]) -> Result<u64> {
        const LAST_CAPABILITY: u64 = 40;
        let unused = |from: usize| a[from..5].iter().any(|&argument| argument != 0);
        let privileged = self.shared.ids().euid == 0;
        let shared = self.shared.clone();
        let flag = |value: u64| match value {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Errno::EINVAL),
        };
        match a[0] {
            // PR_SET_PDEATHSIG, PR_GET_PDEATHSIG
            1 => {
                if a[1] > u64::from(signal::NSIG) {
                    return Err(Errno::EINVAL);
                }
                shared.with_controls(|controls| controls.death_signal = a[1] as u8);
                Ok(0)
            }
            2 => {
                let number = i32::from(shared.controls().death_signal);
                self.memory().write(a[1], &number.to_le_bytes())?;
                Ok(0)
            }
            // PR_GET_DUMPABLE, PR_SET_DUMPABLE
            3 => Ok(u64::from(shared.controls().dumpable)),
            4 => {
                let dumpable = flag(a[1])?;
                shared.with_controls(|controls| controls.dumpable = dumpable);
                Ok(0)
            }
            // PR_GET_KEEPCAPS, PR_SET_KEEPCAPS
            7 => Ok(u64::from(shared.controls().keep_capabilities)),
            8 => {
                let keep = flag(a[1])?;
                shared.with_controls(|controls| controls.keep_capabilities = keep);
                Ok(0)
            }
            // PR_GET_TIMING, PR_SET_TIMING: statistical only.
            13 => Ok(0),
            14 if a[1] == 0 => Ok(0),
            // PR_SET_NAME, PR_GET_NAME: 16 bytes with the NUL.
            15 => {
                // At most 15 bytes are taken; a longer name is cut.
                let mut name = Vec::new();
                for at in 0..15 {
                    let mut byte = [0u8];
                    self.memory().read(a[1] + at, &mut byte)?;
                    if byte[0] == 0 {
                        break;
                    }
                    name.push(byte[0]);
                }
                let name = String::from_utf8_lossy(&name).into_owned();
                shared.with_controls(|controls| controls.name = Some(name));
                Ok(0)
            }
            16 => {
                let mut out = [0u8; 16];
                let name = crate::procfs::comm(&shared);
                let len = name.len().min(15);
                out[..len].copy_from_slice(&name.as_bytes()[..len]);
                self.memory().write(a[1], &out)?;
                Ok(0)
            }
            // PR_GET_SECCOMP: no filters, ever.
            21 => Ok(0),
            // PR_CAPBSET_READ: root has every capability; PR_CAPBSET_DROP.
            23 if a[1] <= LAST_CAPABILITY => Ok(1),
            24 if !privileged => Err(Errno::EPERM),
            24 if a[1] <= LAST_CAPABILITY => Ok(0),
            // PR_GET_SECUREBITS, PR_SET_SECUREBITS
            27 => Ok(0),
            28 if !privileged => Err(Errno::EPERM),
            28 => Ok(0),
            // PR_GET_TSC, PR_SET_TSC: the counter may always be read.
            #[cfg(not(target_arch = "aarch64"))]
            25 => {
                self.memory().write(a[1], &1i32.to_le_bytes())?;
                Ok(0)
            }
            #[cfg(not(target_arch = "aarch64"))]
            26 if a[1] == 1 => Ok(0),
            // PR_SET_TIMERSLACK (0 restores the default), PR_GET_TIMERSLACK
            29 => {
                shared.with_controls(|controls| {
                    controls.timer_slack = if a[1] == 0 {
                        controls.default_timer_slack
                    } else {
                        a[1]
                    };
                });
                Ok(0)
            }
            30 => Ok(shared.controls().timer_slack),
            // PR_SET_CHILD_SUBREAPER, PR_GET_CHILD_SUBREAPER
            36 => {
                shared.with_controls(|controls| controls.subreaper = a[1] != 0);
                Ok(0)
            }
            37 => {
                let value = i32::from(shared.controls().subreaper);
                self.memory().write(a[1], &value.to_le_bytes())?;
                Ok(0)
            }
            // PR_SET_NO_NEW_PRIVS (only to 1), PR_GET_NO_NEW_PRIVS
            38 if a[1] == 1 && !unused(2) => {
                shared.with_controls(|controls| controls.no_new_privileges = true);
                Ok(0)
            }
            39 if !unused(1) => Ok(u64::from(shared.controls().no_new_privileges)),
            // PR_SET_THP_DISABLE, PR_GET_THP_DISABLE: no huge pages.
            41 if !unused(2) => Ok(0),
            42 if !unused(1) => Ok(0),
            // PR_CAP_AMBIENT: no capability is ever ambient.
            47 => match a[1] {
                // IS_SET, RAISE, LOWER
                1..=3 if unused(3) || a[2] > LAST_CAPABILITY => Err(Errno::EINVAL),
                1 | 3 => Ok(0),
                2 => Err(Errno::EPERM),
                // CLEAR_ALL
                4 if !unused(2) => Ok(0),
                _ => Err(Errno::EINVAL),
            },
            // PR_GET_SPECULATION_CTRL: not affected.
            52 if !unused(2) && a[1] <= 2 => Ok(0),
            52 if !unused(2) => Err(Errno::ENODEV),
            _ => Err(Errno::EINVAL),
        }
    }

    /// `waitid`: like `wait4`, chosen by `kind` (all, a pid, a process
    /// group) and `id`, reporting what happened in a `siginfo_t` at
    /// `info`, and able to look without collecting (`WNOWAIT`).
    fn waitid(&mut self, kind: u64, id: u64, info: u64, options: u32, usage: u64) -> Result<u64> {
        use family::{WCONTINUED, WEXITED, WNOHANG, WNOWAIT, WSTOPPED};
        const P_ALL: u64 = 0;
        const P_PID: u64 = 1;
        const P_PGID: u64 = 2;
        const P_PIDFD: u64 = 3;
        let events = WEXITED | WSTOPPED | WCONTINUED;
        if options & !(events | WNOHANG | WNOWAIT | THREAD_OPTIONS) != 0 || options & events == 0 {
            return Err(Errno::EINVAL);
        }
        let id = id as u32 as i32;
        let which = match kind {
            P_ALL => -1,
            P_PID if id > 0 => self.global_which(i64::from(id))?,
            P_PGID if id == 0 => 0,
            P_PGID if id > 0 => self.global_which(-i64::from(id))?,
            P_PIDFD => {
                let process = self.pidfd_process(id as u32 as u64)?;
                i64::from(process.pid)
            }
            _ => return Err(Errno::EINVAL),
        };
        // A non-blocking pidfd waits as WNOHANG does, but says EAGAIN when
        // nothing is there yet.
        let nonblocking = kind == P_PIDFD && self.files().nonblocking(id as u32 as u64);
        let options = if nonblocking {
            options | WNOHANG
        } else {
            options
        };
        let found = self.shared.wait(which, options)?;
        if nonblocking && found.is_none() {
            return Err(Errno::EAGAIN);
        }
        if info != 0 {
            // Nothing yet (WNOHANG): a zeroed siginfo, si_pid 0.
            let mut out = [0u8; 128];
            if let Some((pid, uid, event)) = found {
                let (code, status) = event.code_and_status();
                out = signal::SigInfo::child(code, self.local_id(pid), uid, status).to_bytes();
            }
            self.memory().write(info, &out)?;
        }
        if usage != 0 {
            self.memory().write(usage, &[0; 144])?;
        }
        Ok(0)
    }

    /// `select` and `pselect6` on the descriptor sets at `sets` (read,
    /// write, exceptional; 0 for none), for `count` descriptors. What is
    /// left of `timeout` goes back to `timeout_at`, a `timespec` if
    /// `nanoseconds`, else a `timeval`, as Linux does.
    fn select(
        &mut self,
        count: u64,
        sets: [u64; 3],
        timeout: Option<Duration>,
        timeout_at: u64,
        nanoseconds: bool,
    ) -> Result<u64> {
        const FD_SETSIZE: u64 = 1024;
        if count as i32 as i64 != count as i64 || (count as i32) < 0 {
            return Err(Errno::EINVAL);
        }
        let count = count.min(FD_SETSIZE) as usize;
        let words = count.div_ceil(64);
        let mut bits = [[0u64; FD_SETSIZE as usize / 64]; 3];
        for (set, address) in bits.iter_mut().zip(sets) {
            if address != 0 && words > 0 {
                let mut raw = alloc::vec![0u8; words * 8];
                self.memory().read(address, &mut raw)?;
                for (word, chunk) in set.iter_mut().zip(raw.chunks(8)) {
                    *word = u64::from_le_bytes(chunk.try_into().expect("8 bytes"));
                }
            }
        }
        let wanted = |set: &[u64; 16], fd: usize| set[fd / 64] >> (fd % 64) & 1 != 0;
        let mut fds = Vec::new();
        for fd in 0..count {
            let mut events = 0;
            if wanted(&bits[0], fd) {
                events |= poll::POLLIN;
            }
            if wanted(&bits[1], fd) {
                events |= poll::POLLOUT;
            }
            if wanted(&bits[2], fd) {
                events |= poll::POLLPRI;
            }
            if events != 0 {
                fds.push(PollFd {
                    fd: fd as i32,
                    events,
                    revents: 0,
                });
            }
        }
        let started = time::now();
        let ready = poll::poll(&self.group.files, &mut fds, timeout);
        if let Some(timeout) = timeout {
            let left = timeout.saturating_sub(time::now().saturating_sub(started));
            let small = if nanoseconds {
                u64::from(left.subsec_nanos())
            } else {
                u64::from(left.subsec_micros())
            };
            let mut raw = [0u8; 16];
            raw[..8].copy_from_slice(&left.as_secs().to_le_bytes());
            raw[8..].copy_from_slice(&small.to_le_bytes());
            // A timeout that cannot be written back is not an error.
            let _ = self.memory().write(timeout_at, &raw);
        }
        ready?;
        if fds.iter().any(|entry| entry.revents & poll::POLLNVAL != 0) {
            return Err(Errno::EBADF);
        }
        let mut found = [[0u64; FD_SETSIZE as usize / 64]; 3];
        let mut total = 0;
        for entry in &fds {
            let fd = entry.fd as usize;
            let hit = [
                poll::POLLIN | poll::POLLHUP | poll::POLLERR,
                poll::POLLOUT | poll::POLLHUP | poll::POLLERR,
                poll::POLLPRI,
            ];
            for (set, mask) in found.iter_mut().zip(hit) {
                let asked = entry.events & (mask & (poll::POLLIN | poll::POLLOUT | poll::POLLPRI));
                if asked != 0 && entry.revents & mask != 0 {
                    set[fd / 64] |= 1 << (fd % 64);
                    total += 1;
                }
            }
        }
        for (set, address) in found.iter().zip(sets) {
            if address != 0 && words > 0 {
                let raw: Vec<u8> = set[..words]
                    .iter()
                    .flat_map(|word| word.to_le_bytes())
                    .collect();
                self.memory().write(address, &raw)?;
            }
        }
        Ok(total)
    }

    /// The processes `getpriority` and `setpriority` mean: `which` is a
    /// process, a process group or a user, and `who` 0 is the caller's.
    /// The thread `PRIO_PROCESS` names: the caller for 0.
    fn priority_thread(&self, who: u32) -> Result<Arc<family::Thread>> {
        if who == 0 {
            return Ok(self.thread.clone());
        }
        self.find_thread_local(who).ok_or(Errno::ESRCH)
    }

    fn priority_targets(&self, which: u64, who: u32) -> Result<Vec<Arc<Shared>>> {
        let targets: Vec<Arc<Shared>> = match which {
            0 if who == 0 => alloc::vec![self.shared.clone()],
            0 => self.find_local(who).into_iter().collect(),
            1 => {
                let group = if who == 0 {
                    self.shared.group()
                } else {
                    self.global_id(who).ok_or(Errno::ESRCH)?
                };
                family::all()
                    .into_iter()
                    .filter(|process| process.group() == group)
                    .collect()
            }
            2 => {
                let user = if who == 0 {
                    self.shared.ids().ruid
                } else {
                    who
                };
                family::all()
                    .into_iter()
                    .filter(|process| process.ids().ruid == user)
                    .collect()
            }
            _ => return Err(Errno::EINVAL),
        };
        if targets.is_empty() {
            return Err(Errno::ESRCH);
        }
        Ok(targets)
    }

    /// `mlock`, `mlock2` (with `flags`) and `munlock` (`lock` false).
    fn mlock(&mut self, start: u64, len: u64, flags: u64, lock: bool) -> Result<u64> {
        const MLOCK_ONFAULT: u64 = 1;
        if flags & !MLOCK_ONFAULT != 0 {
            return Err(Errno::EINVAL);
        }
        let end = start
            .checked_add(len)
            .and_then(page_up)
            .ok_or(Errno::ENOMEM)?;
        let start = page_down(start);
        if start == end {
            return Ok(0);
        }
        if lock {
            self.may_lock(end - start)?;
        }
        self.memory()
            .set_locked(start, end, lock, flags & MLOCK_ONFAULT != 0)
            .map(|()| 0)
    }

    /// `mlockall`.
    fn mlockall(&mut self, flags: u64) -> Result<u64> {
        const MCL_CURRENT: u64 = 1;
        const MCL_FUTURE: u64 = 2;
        const MCL_ONFAULT: u64 = 4;
        if flags & !(MCL_CURRENT | MCL_FUTURE | MCL_ONFAULT) != 0
            || flags & (MCL_CURRENT | MCL_FUTURE) == 0
        {
            return Err(Errno::EINVAL);
        }
        let current = flags & MCL_CURRENT != 0;
        let mapped = if current { self.memory().mapped() } else { 0 };
        self.may_lock(mapped)?;
        self.memory()
            .lock_all(current, flags & MCL_FUTURE != 0, flags & MCL_ONFAULT != 0);
        Ok(0)
    }

    /// Whether `more` bytes may be locked: root may lock anything; others
    /// up to `RLIMIT_MEMLOCK` (`ENOMEM` past it), and nothing if it is 0
    /// (`EPERM`), as on Linux.
    fn may_lock(&mut self, more: u64) -> Result<()> {
        if self.shared.ids().euid == 0 {
            return Ok(());
        }
        let limit = self.group.limits.lock().get(limits::RLIMIT_MEMLOCK)?.soft;
        if limit == 0 {
            return Err(Errno::EPERM);
        }
        if limit != limits::INFINITY && self.memory().locked().saturating_add(more) > limit {
            return Err(Errno::ENOMEM);
        }
        Ok(())
    }

    /// `mincore`: one byte per page of `start..start + len` to `vector`, 1
    /// where the page is in memory.
    fn mincore(&mut self, start: u64, len: u64, vector: u64) -> Result<u64> {
        if !start.is_multiple_of(kestrel_core::mm::PAGE_SIZE as u64) {
            return Err(Errno::EINVAL);
        }
        let end = start
            .checked_add(len)
            .and_then(page_up)
            .filter(|&end| end <= vm::USER_END as u64)
            .ok_or(Errno::ENOMEM)?;
        let resident: Vec<u8> = {
            let memory = self.memory();
            if !memory.covers(start, end) {
                return Err(Errno::ENOMEM);
            }
            (start..end)
                .step_by(kestrel_core::mm::PAGE_SIZE)
                .map(|page| u8::from(memory.resident(page)))
                .collect()
        };
        self.memory().write(vector, &resident)?;
        Ok(0)
    }

    /// `madvise`: what a program expects of its memory. Only
    /// `MADV_DONTNEED` and `MADV_FREE` change anything (the pages go);
    /// the rest are taken, as hints Kestrel has no use for.
    fn madvise(&mut self, start: u64, len: u64, advice: u64) -> Result<u64> {
        const MADV_DONTNEED: u64 = 4;
        const MADV_FREE: u64 = 8;
        const MADV_REMOVE: u64 = 9;
        const MADV_DONTFORK: u64 = 10;
        const MADV_DOFORK: u64 = 11;
        const MADV_WIPEONFORK: u64 = 18;
        const MADV_KEEPONFORK: u64 = 19;
        if !start.is_multiple_of(kestrel_core::mm::PAGE_SIZE as u64) {
            return Err(Errno::EINVAL);
        }
        // What Linux has without huge pages, KSM or memory-failure
        // handling (those give EINVAL there too, when not configured).
        if !matches!(advice, 0..=4 | 8..=11 | 16..=23) {
            return Err(Errno::EINVAL);
        }
        let end = start
            .checked_add(len)
            .and_then(page_up)
            .ok_or(Errno::EINVAL)?;
        if start == end {
            return Ok(0);
        }
        let mut memory = self.memory();
        if !memory.covers(start, end) {
            return Err(Errno::ENOMEM);
        }
        // Advice that does not fit the kind of mapping, as Linux checks
        // it: freeing and wiping only private anonymous memory, removing
        // only from writable shared memory, discarding nothing locked.
        let refused = memory.kinds(start, end).iter().any(|kind| match advice {
            MADV_FREE | MADV_WIPEONFORK => kind.shared || kind.file,
            MADV_REMOVE => !kind.shared || !kind.writable,
            MADV_DONTNEED => kind.locked,
            _ => false,
        });
        if refused {
            return Err(Errno::EINVAL);
        }
        match advice {
            MADV_DONTNEED | MADV_FREE => memory.discard(start, end)?,
            MADV_DONTFORK => memory.set_fork(start, end, Fork::Skip),
            MADV_WIPEONFORK => memory.set_fork(start, end, Fork::Wipe),
            MADV_DOFORK | MADV_KEEPONFORK => memory.set_fork(start, end, Fork::Copy),
            _ => {}
        }
        Ok(0)
    }

    /// `sendfile`: copy from one descriptor to another in the kernel. From
    /// the file's position, or from `*offset` (which moves instead).
    fn sendfile(&mut self, out_fd: u64, in_fd: u64, offset: u64, count: u64) -> Result<u64> {
        // One statement each: two guards of one lock in a statement deadlock.
        let from = self.files().get(in_fd)?;
        let to = self.files().get(out_fd)?;
        // The input readable, the output writable and not appending.
        if !readable(&from) || !writable(&to) {
            return Err(Errno::EBADF);
        }
        if to.vfs().is_some_and(|open| open.options().append) {
            return Err(Errno::EINVAL);
        }
        let mut position = self.offset_at(offset)?;
        // A non-blocking output fails with EAGAIN rather than wait.
        let nonblocking = self.files().nonblocking(out_fd);
        let mut buffer = alloc::vec![0u8; (count as usize).min(64 * 1024)];
        let mut done = 0u64;
        while done < count {
            let want = buffer.len().min((count - done) as usize);
            let read = match position {
                Some(at) => from.read_at(at, &mut buffer[..want]),
                None => from.read(&mut buffer[..want]),
            };
            let read = match read {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if done == 0 => return Err(error),
                Err(_) => break,
            };
            let wrote = if nonblocking {
                to.try_write(&buffer[..read])
            } else {
                to.write(&buffer[..read])
            };
            let wrote = match wrote {
                Ok(wrote) => wrote,
                Err(error) if done == 0 => return Err(error),
                Err(_) => break,
            };
            done += wrote as u64;
            if let Some(at) = &mut position {
                *at += wrote as u64;
            }
            if wrote < read {
                break;
            }
        }
        if let (Some(at), true) = (position, offset != 0) {
            self.memory().write(offset, &at.to_le_bytes())?;
        }
        Ok(done)
    }

    /// `prlimit64` on `target`: the old limit `resource` to `old`, then the
    /// new one from `new` (either address may be 0).
    fn rlimit(
        &mut self,
        target: &dyn family::Inspect,
        resource: u64,
        new: u64,
        old: u64,
    ) -> Result<u64> {
        let resource = usize::try_from(resource).map_err(|_| Errno::EINVAL)?;
        let current = target.limit(resource)?;
        let wanted = if new != 0 {
            let mut bytes = [0u8; 16];
            self.memory().read(new, &mut bytes)?;
            Some(Limit::from_bytes(&bytes))
        } else {
            None
        };
        if old != 0 {
            self.memory().write(old, &current.to_bytes())?;
        }
        if let Some(wanted) = wanted {
            target.set_limit(resource, wanted)?;
            if resource == limits::RLIMIT_CPU {
                crate::cpuwatch::watch();
            }
        }
        Ok(0)
    }

    /// How much of a `len`-byte write at `position` to a regular file
    /// `RLIMIT_FSIZE` lets through. At or past the limit nothing: the
    /// process gets `SIGXFSZ` and the write `EFBIG`, as on Linux.
    fn file_size_allows(&self, file: &dyn File, position: u64, len: usize) -> Result<usize> {
        let limit = self.group.limits.lock().get(limits::RLIMIT_FSIZE)?.soft;
        if limit == limits::INFINITY || file.metadata().kind != FileType::Regular {
            return Ok(len);
        }
        if position >= limit {
            self.shared.send(signal::SIGXFSZ);
            return Err(Errno::EFBIG);
        }
        Ok(len.min((limit - position) as usize))
    }

    /// Whether a file may be made `size` bytes long under `RLIMIT_FSIZE`;
    /// if not, `SIGXFSZ` and `EFBIG`.
    fn size_within_limit(&self, size: u64) -> Result<()> {
        let limit = self.group.limits.lock().get(limits::RLIMIT_FSIZE)?.soft;
        if size > limit {
            self.shared.send(signal::SIGXFSZ);
            return Err(Errno::EFBIG);
        }
        Ok(())
    }

    /// The descriptor `fd`, if it is more than an `O_PATH` place: calls
    /// that read or change the file itself refuse those with `EBADF`.
    fn not_path_only(&self, fd: u64) -> Result<Arc<dyn File>> {
        let file = self.files().get(fd)?;
        if file.vfs().is_some_and(|open| open.options().path) {
            return Err(Errno::EBADF);
        }
        Ok(file)
    }

    /// Extended attributes, once the file was found: none of Kestrel's
    /// file systems keeps any, so there is nothing to list and nothing to
    /// get, set or remove.
    fn xattr(&self, call: Call) -> Result<u64> {
        match call {
            Call::Listxattr | Call::Llistxattr | Call::Flistxattr => Ok(0),
            _ => Err(Errno::EOPNOTSUPP),
        }
    }

    /// `readv`, `writev` and their positioned forms: `preadv` and
    /// `pwritev` at an offset, `preadv2` and `pwritev2` at an offset or (-1)
    /// the file position, with `RWF_*` flags.
    fn vectored(&mut self, call: Call, a: [u64; 6]) -> Result<u64> {
        // RWF_HIPRI, RWF_DSYNC, RWF_SYNC, RWF_NOWAIT.
        const KNOWN: u64 = 1 | 2 | 4 | 8;
        let write = matches!(call, Call::Writev | Call::Pwritev | Call::Pwritev2);
        let (offset, flags) = match call {
            Call::Readv | Call::Writev => (None, 0),
            Call::Preadv | Call::Pwritev => {
                if (a[3] as i64) < 0 {
                    return Err(Errno::EINVAL);
                }
                (Some(a[3]), 0)
            }
            _ => match a[3] as i64 {
                -1 => (None, a[5]),
                at if at < 0 => return Err(Errno::EINVAL),
                at => (Some(at as u64), a[5]),
            },
        };
        // The descriptor first, as on Linux: a bad one is EBADF whatever
        // the flags say.
        let file = self.files().get(a[0])?;
        if flags & !KNOWN != 0 {
            return Err(Errno::EOPNOTSUPP);
        }
        if a[2] > 1024 {
            return Err(Errno::EINVAL);
        }
        let mut vectors = Vec::new();
        let mut sum = 0u64;
        for index in 0..a[2] {
            let mut vector = [0; 16];
            self.memory()
                .read(user_address(a[1], 16 * index)?, &mut vector)?;
            let base = u64::from_le_bytes(vector[..8].try_into().expect("8 bytes"));
            let len = u64::from_le_bytes(vector[8..].try_into().expect("8 bytes"));
            // The lengths have to add up to something a result can say.
            sum = sum.saturating_add(len);
            if sum > i64::MAX as u64 {
                return Err(Errno::EINVAL);
            }
            vectors.push((base, len as usize));
        }
        // RLIMIT_FSIZE: the vectors are cut where the limit is.
        if write && let Some(position) = offset.or_else(|| write_position(&*file)) {
            let mut allowed = self.file_size_allows(&*file, position, sum as usize)?;
            for vector in &mut vectors {
                vector.1 = vector.1.min(allowed);
                allowed -= vector.1;
            }
        }
        let nowait = flags & 8 != 0 || self.files().nonblocking(a[0]);
        let mut total = 0u64;
        for (base, len) in vectors {
            let mut buffer = alloc::vec![0; len.min(1 << 20)];
            let at = offset.map(|offset| offset + total);
            let done = if write {
                self.memory().read(base, &mut buffer)?;
                let result = match (at, nowait) {
                    (Some(at), _) => file.write_at(at, &buffer),
                    (None, true) => file.try_write(&buffer),
                    (None, false) => file.write(&buffer),
                };
                match result {
                    Ok(done) => done,
                    Err(_) if total > 0 => break,
                    Err(error) => return Err(error),
                }
            } else {
                let result = match (at, nowait) {
                    (Some(at), _) => file.read_at(at, &mut buffer),
                    (None, true) => file.try_read(&mut buffer),
                    (None, false) => file.read(&mut buffer),
                };
                let read = match result {
                    Ok(read) => read,
                    Err(_) if total > 0 => break,
                    Err(error) => return Err(error),
                };
                self.memory().write(base, &buffer[..read])?;
                read
            };
            total += done as u64;
            if done < len {
                break;
            }
        }
        // RWF_DSYNC, RWF_SYNC: as if the file were opened O_SYNC.
        if write && flags & (2 | 4) != 0 {
            file.sync()?;
        }
        Ok(total)
    }

    /// Sleep for `duration`. If a signal ends it early (`EINTR`), the time
    /// left goes to the `struct timespec` at `remaining`, if that is not 0.
    fn sleep_for(&self, duration: Duration, remaining: u64) -> Result<u64> {
        let deadline = time::now().saturating_add(duration);
        let slept = self.sleep_until(deadline);
        if slept == Err(Errno::EINTR) && remaining != 0 {
            let left = deadline.saturating_sub(time::now());
            let mut out = [0u8; 16];
            out[..8].copy_from_slice(&left.as_secs().to_le_bytes());
            out[8..].copy_from_slice(&u64::from(left.subsec_nanos()).to_le_bytes());
            self.memory().write(remaining, &out)?;
        }
        slept
    }

    /// Sleep until `deadline`, or until a signal comes (`EINTR`).
    fn sleep_until(&self, deadline: Duration) -> Result<u64> {
        loop {
            if self.thread.interrupted() {
                return Err(Errno::EINTR);
            }
            let left = deadline.saturating_sub(time::now());
            if left.is_zero() {
                return Ok(0);
            }
            kestrel_sched::park_timeout(left);
        }
    }

    fn timespec(&mut self, address: u64) -> Result<Duration> {
        let mut raw = [0u8; 16];
        self.memory().read(address, &mut raw)?;
        let seconds = i64::from_le_bytes(raw[..8].try_into().expect("8 bytes"));
        let nanos = i64::from_le_bytes(raw[8..].try_into().expect("8 bytes"));
        if seconds < 0 || !(0..1_000_000_000).contains(&nanos) {
            return Err(Errno::EINVAL);
        }
        Ok(Duration::new(seconds as u64, nanos as u32))
    }

    fn open(&mut self, directory: u64, path: u64, flags: u64, mode: u64) -> Result<u64> {
        let path = self.path(path)?;
        let base = self.base(directory, &path)?;
        // `/proc/<pid>/ns/<name>`: the namespace itself, not what the
        // link's text says.
        if flags & abi::O_PATH == 0
            && let Ok(found) = self.vfs.resolve_as(&self.creds(), &base, &path, false)
            && let Some(namespace) = crate::procfs::namespace_of(found.inode())
        {
            if flags & abi::O_NOFOLLOW != 0 {
                return Err(Errno::ELOOP);
            }
            let file = Arc::new(crate::namespace::NsFile(namespace));
            return self
                .files()
                .add(file, flags & abi::O_CLOEXEC != 0)
                .map(|fd| fd as u64);
        }
        // Leases on the file are broken before the open (and its
        // truncation) happens.
        if flags & abi::O_PATH == 0
            && let Ok(found) =
                self.vfs
                    .resolve_as(&self.creds(), &base, &path, flags & abi::O_NOFOLLOW == 0)
            && found.inode().metadata().kind == FileType::Regular
        {
            let write = flags & 3 != 0 || flags & abi::O_TRUNC != 0;
            crate::lease::break_for(found.inode(), 0, write, flags & abi::O_NONBLOCK != 0)?;
        }
        let file = self.vfs.open_as(
            &self.creds(),
            &base,
            &path,
            abi::open_options(flags, mode & !u64::from(self.umask())),
        )?;
        let metadata = file.inode().metadata();
        // A device node on a nodev mount opens nothing.
        if matches!(metadata.kind, FileType::CharDevice | FileType::BlockDevice)
            && flags & abi::O_PATH == 0
            && self.vfs.flags_of(metadata.device) & kestrel_vfs::vfs::MOUNT_NO_DEV != 0
        {
            return Err(Errno::EACCES);
        }
        if flags & abi::O_TRUNC != 0 && metadata.kind == FileType::Regular {
            crate::pagecache::truncated(file.inode(), 0);
        }
        // O_NOATIME, owners only.
        if flags & 0o1000000 != 0 && !self.creds().owns(&metadata) {
            return Err(Errno::EPERM);
        }
        let file: Arc<dyn File> = match metadata.kind {
            // O_PATH: the node itself, whatever is behind it.
            _ if flags & abi::O_PATH != 0 => Arc::new(VfsFile::path_only(file)),
            FileType::CharDevice => open_device(metadata.rdev, (flags & 3).min(2))?,
            FileType::BlockDevice if metadata.rdev.0 == crate::loopdev::MAJOR => {
                crate::loopdev::open(metadata.rdev.1, file)?
            }
            FileType::BlockDevice
                if metadata.rdev.0 == crate::loopdev::PARTITION_MAJOR
                    && crate::loopdev::is_partition(metadata.rdev.1) =>
            {
                crate::loopdev::open_partition(metadata.rdev.1, file)?
            }
            FileType::BlockDevice => crate::blockdev::open(metadata.rdev, file)?,
            FileType::Fifo => {
                let access = flags & 3;
                crate::pipe::open_fifo(
                    file.inode().clone(),
                    access != 1,
                    access != 0,
                    flags & abi::O_NONBLOCK != 0,
                )?
            }
            _ => Arc::new(VfsFile::new(file)?),
        };
        let fd = self.files().add(file, flags & abi::O_CLOEXEC != 0)?;
        self.files()
            .set_nonblocking(fd as u64, flags & abi::O_NONBLOCK != 0)?;
        Ok(fd as u64)
    }

    fn stat(&mut self, directory: u64, path: u64, out: u64, flags: u64) -> Result<u64> {
        let metadata = self.metadata_at(directory, path, flags)?;
        let metadata = self.shown_metadata(metadata);
        self.memory().write(out, &abi::stat(&metadata))?;
        Ok(0)
    }

    /// What `fstatat` and `statx` describe: the file at `path` from
    /// `directory`, or the descriptor itself with an empty path and
    /// `AT_EMPTY_PATH`.
    fn metadata_at(
        &mut self,
        directory: u64,
        path: u64,
        flags: u64,
    ) -> Result<kestrel_vfs::Metadata> {
        let path = self.path(path)?;
        if path.is_empty() && flags & AT_EMPTY_PATH != 0 {
            let file = self.files().get(directory)?;
            return Ok(file.metadata());
        }
        let base = self.base(directory, &path)?;
        let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
        // A namespace link followed is the namespace (its inode number
        // tells namespaces apart).
        if follow
            && let Ok(found) = self.vfs.resolve_as(&self.creds(), &base, &path, false)
            && let Some(namespace) = crate::procfs::namespace_of(found.inode())
        {
            return Ok(crate::namespace::NsFile(namespace).metadata());
        }
        self.vfs.stat_as(&self.creds(), &base, &path, follow)
    }

    /// How far the process's time namespace has `clock` ahead of the
    /// kernel's, in nanoseconds: the monotonic offset for the monotonic
    /// clocks (1, 4, 6), the boot-time one for 7 and 9, none for others.
    fn clock_offset(&self, clock: u64) -> i64 {
        let offsets = self.shared.namespaces().time.offsets();
        match clock {
            1 | 4 | 6 => offsets.monotonic,
            7 | 9 => offsets.boottime,
            _ => 0,
        }
    }

    /// The kernel's `at` on `clock` as the process's time namespace has it.
    fn to_namespace_time(&self, clock: u64, at: Duration) -> Duration {
        shift_time(at, self.clock_offset(clock))
    }

    /// A time on `clock` in the process's time namespace, on the kernel's.
    fn to_kernel_time(&self, clock: u64, at: Duration) -> Duration {
        shift_time(at, -self.clock_offset(clock))
    }

    /// The kernel's user (or group) ID as the process's user namespace
    /// shows it.
    fn shown_id(&self, global: u32, gid: bool) -> u32 {
        self.shared.namespaces().user.shown_id(global, gid)
    }

    /// The kernel's ID for what the program calls `inside`: `-1` stays
    /// "unchanged", one its user namespace maps nothing for is `EINVAL`.
    fn real_id(&self, inside: u64, gid: bool) -> Result<u32> {
        let inside = inside as u32;
        if inside == u32::MAX {
            return Ok(u32::MAX);
        }
        self.shared
            .namespaces()
            .user
            .global_id(inside, gid)
            .ok_or(Errno::EINVAL)
    }

    /// `chown`'s owner and group in the kernel's terms.
    fn owner_change(&self, uid: u64, gid: u64) -> Result<Change> {
        Ok(owner(
            u64::from(self.real_id(uid, false)?),
            u64::from(self.real_id(gid, true)?),
        ))
    }

    /// `metadata` with its owner and group as the process's user
    /// namespace shows them.
    fn shown_metadata(&self, mut metadata: kestrel_vfs::Metadata) -> kestrel_vfs::Metadata {
        metadata.uid = self.shown_id(metadata.uid, false);
        metadata.gid = self.shown_id(metadata.gid, true);
        metadata
    }

    /// The process's PID namespace.
    fn pid_namespace(&self) -> Arc<crate::namespace::Namespace> {
        self.shared.namespaces().pid
    }

    /// The number the process's PID namespace shows for the kernel's ID
    /// `global`: 0 for a process outside it, as Linux answers.
    fn local_id(&self, global: u32) -> u32 {
        self.pid_namespace().local_pid(global).unwrap_or(0)
    }

    /// The kernel's ID for the process (or thread) the program calls
    /// `local`, if its PID namespace shows one.
    fn global_id(&self, local: u32) -> Option<u32> {
        self.pid_namespace().global_pid(local)
    }

    /// The process the program calls `local`.
    fn find_local(&self, local: u32) -> Option<Arc<Shared>> {
        family::find(self.global_id(local)?)
    }

    /// The thread the program calls `local`.
    fn find_thread_local(&self, local: u32) -> Option<Arc<family::Thread>> {
        family::find_thread(self.global_id(local)?)
    }

    /// `wait4`'s and `waitid`'s child selector in the kernel's numbers: a
    /// child or group the namespace does not show has nobody to wait for
    /// (`ECHILD`).
    fn global_which(&self, which: i64) -> Result<i64> {
        let global = |local: i64| {
            u32::try_from(local)
                .ok()
                .and_then(|local| self.global_id(local))
                .map(i64::from)
                .ok_or(Errno::ECHILD)
        };
        match which {
            which if which > 0 => global(which),
            which if which < -1 => Ok(-global(-which)?),
            which => Ok(which),
        }
    }

    /// Look at files through the process's mount namespace's tree, after
    /// `unshare` or `setns` may have changed it.
    fn follow_mount_namespace(&mut self) {
        let vfs = self.shared.namespaces().mount.vfs();
        *self.group.vfs.lock() = vfs.clone();
        self.vfs = vfs;
    }

    /// The System V objects and message queues of the process's IPC
    /// namespace.
    fn ipc(&self) -> Arc<crate::ipc::Space> {
        self.shared.namespaces().ipc.ipc_space()
    }

    /// `pivot_root`: the caller's root (its `chroot` root, or the tree's)
    /// is mounted at `put_old`, and `new_root`, the root of another mount,
    /// becomes the caller's root (and its working directory, if that was
    /// the old root). Other processes of the namespace keep their roots,
    /// where Linux moves those at the old root too.
    fn pivot_root(&mut self, new_root: u64, put_old: u64) -> Result<u64> {
        if self.shared.ids().euid != 0 {
            return Err(Errno::EPERM);
        }
        let (new_path, old_path) = (self.path(new_root)?, self.path(put_old)?);
        let (creds, cwd) = (self.creds(), self.cwd());
        let new = self.vfs.resolve_as(&creds, &cwd, &new_path, true)?;
        let old = self.vfs.resolve_as(&creds, &cwd, &old_path, true)?;
        if new.inode().kind() != FileType::Directory || old.inode().kind() != FileType::Directory {
            return Err(Errno::ENOTDIR);
        }
        let root = self
            .group
            .root
            .lock()
            .as_ref()
            .map_or_else(|| self.vfs.root(), |root| root.0.clone());
        let device = |location: &Location| location.inode().metadata().device;
        // Both on file systems other than the root's.
        if device(&new) == device(&root) || device(&old) == device(&root) {
            return Err(Errno::EBUSY);
        }
        // put_old under new_root, and new_root a mount's root.
        let (new_at, old_at) = (self.vfs.path_of(&new)?, self.vfs.path_of(&old)?);
        let under = old_at == new_at
            || old_at.starts_with(&new_at) && old_at.as_bytes().get(new_at.len()) == Some(&b'/');
        if !under || self.vfs.flags_at(&self.vfs.root(), &new_at).is_err() {
            return Err(Errno::EINVAL);
        }
        self.vfs
            .mount(&self.vfs.root(), &old_at, root.inode().clone())?;
        if cwd.is(&root) {
            *self.group.cwd.lock() = new.clone();
        }
        *self.group.root.lock() = Some(kestrel_vfs::Root(new));
        Ok(0)
    }

    /// `setns`: join the namespace that `fd` is open on (`nstype` 0, or
    /// its kind's flag). Root's (CAP_SYS_ADMIN).
    fn setns(&mut self, fd: u64, nstype: u64) -> Result<u64> {
        let file = self.files().get(fd)?;
        let namespace = file.namespace().cloned().ok_or(Errno::EINVAL)?;
        if nstype != 0 && crate::namespace::Kind::from_flag(nstype) != Some(namespace.kind) {
            return Err(Errno::EINVAL);
        }
        if self.shared.ids().euid != 0 {
            return Err(Errno::EPERM);
        }
        // A mount namespace is the whole process's file-system view: not
        // for one thread of several (EINVAL), as on Linux.
        if namespace.kind == crate::namespace::Kind::Mount && self.shared.thread_count() > 1 {
            return Err(Errno::EINVAL);
        }
        let mut set = self.shared.namespaces();
        set.join(namespace);
        self.shared.set_namespaces(set);
        self.follow_mount_namespace();
        Ok(0)
    }

    fn getdents(&mut self, fd: u64, out: u64, size: u64) -> Result<u64> {
        let file = self.files().get(fd)?;
        let metadata = file.metadata();
        if metadata.kind != FileType::Directory {
            return Err(Errno::ENOTDIR);
        }
        // A directory that was removed lists nothing, not even . and ..
        if metadata.links == 0 && file.vfs().is_some() {
            return Err(Errno::ENOENT);
        }
        let size = size as usize;
        // The smallest record (a one-letter name) has to fit.
        if size < 24 {
            return Err(Errno::EINVAL);
        }
        let mut used = 0usize;
        let entries = file.read_dir(&mut |entry| {
            let record = (19 + entry.name.len() + 1).next_multiple_of(8);
            if used + record > size {
                return false;
            }
            used += record;
            true
        })?;
        let mut bytes = Vec::with_capacity(used);
        for (index, entry) in entries.iter().enumerate() {
            let record = (19 + entry.name.len() + 1).next_multiple_of(8);
            let start = bytes.len();
            bytes.extend_from_slice(&entry.inode.to_le_bytes());
            bytes.extend_from_slice(&((index + 1) as i64).to_le_bytes());
            bytes.extend_from_slice(&(record as u16).to_le_bytes());
            bytes.push(entry.kind.dirent_type());
            bytes.extend_from_slice(entry.name.as_bytes());
            bytes.resize(start + record, 0);
        }
        self.memory().write(out, &bytes)?;
        Ok(bytes.len() as u64)
    }

    /// `mount`: a new `tmpfs` (or `ramfs`) or `proc` on `target`, or with
    /// `MS_BIND` what `source` names. Remounting and changing propagation
    /// change nothing here, so they succeed on a mount point. Another file
    /// system type is `ENODEV`: none is mounted from a device yet.
    fn mount(&mut self, source: u64, target: u64, kind: u64, flags: u64, data: u64) -> Result<u64> {
        const MS_REMOUNT: u64 = 32;
        const MS_BIND: u64 = 4096;
        const MS_MOVE: u64 = 8192;
        const PROPAGATION: u64 = 1 << 17 | 1 << 18 | 1 << 19 | 1 << 20;
        if self.shared.ids().euid != 0 {
            return Err(Errno::EPERM);
        }
        let target = self.path(target)?;
        let cwd = self.cwd();
        const MS_RDONLY: u64 = 1;
        let point = self.vfs.resolve_as(&self.creds(), &cwd, &target, true)?;
        // The VFS takes the place by its path in the whole tree: the
        // caller's may be inside a chroot.
        let (top, at) = (self.vfs.root(), self.vfs.path_of(&point)?);
        // The flags a mount keeps: read-only, nosuid, nodev, noexec,
        // nosymfollow.
        // ... and how access times go (noatime, nodiratime, strictatime).
        let kept = (flags & (MS_RDONLY | 2 | 4 | 8 | 0x100 | 0x400 | 0x800 | 1 << 24)) as u32;
        if flags & MS_REMOUNT != 0 {
            return self.vfs.set_flags(&top, &at, kept).map(|()| 0);
        }
        if flags & PROPAGATION != 0 {
            return Ok(0);
        }
        if flags & MS_MOVE != 0 {
            return Err(Errno::EINVAL);
        }
        let root = if flags & MS_BIND != 0 {
            let source = self.path(source)?;
            self.vfs
                .resolve_as(&self.creds(), &cwd, &source, true)?
                .inode()
                .clone()
        } else {
            if point.inode().kind() != FileType::Directory {
                return Err(Errno::ENOTDIR);
            }
            let name = self.memory().read_string(kind, 64)?;
            match name.as_slice() {
                b"tmpfs" | b"ramfs" => {
                    let options = if data != 0 {
                        self.memory().read_string(data, 4096)?
                    } else {
                        Vec::new()
                    };
                    Self::new_tmpfs(core::str::from_utf8(&options).unwrap_or(""))
                }
                b"proc" => crate::procfs::new(crate::namespace::initial_vfs()),
                // One tree, wherever it is mounted, as on Linux.
                b"configfs" => kernel::configfs::root(),
                b"ext2" => {
                    let source = self.path(source)?;
                    self.mount_ext2(&source)?
                }
                _ => return Err(Errno::ENODEV),
            }
        };
        self.vfs.mount_flags(&top, &at, root, kept).map(|()| 0)
    }

    /// The root of the ext2 file system on the block device at `source`:
    /// `ENOTBLK` for what is not a block device, `ENXIO` for a device with
    /// nothing behind it, `EINVAL` for what is not ext2.
    fn mount_ext2(&self, source: &str) -> Result<Arc<dyn kestrel_vfs::Inode>> {
        let node = self.vfs.stat_as(&self.creds(), &self.cwd(), source, true)?;
        if node.kind != FileType::BlockDevice {
            return Err(Errno::ENOTBLK);
        }
        let disk = crate::blockdev::disk(node.rdev)?;
        kestrel_ext2::mount(disk)
    }

    /// A tmpfs as `mount` and `fsconfig` make it: `size=` from `options`,
    /// or half the memory, as Linux's default.
    fn new_tmpfs(options: &str) -> Arc<dyn kestrel_vfs::Inode> {
        let memory = kestrel_core::mm::frame::stats().total as u64 * 4096;
        let limit = kestrel_vfs::ramfs::size_option(options, memory).unwrap_or(memory / 2);
        kestrel_vfs::ramfs::tmpfs(limit)
    }

    /// The mount API's object at `fd` (`EBADF` if none is open there,
    /// `EINVAL` if it is another file).
    fn mount_object(&self, fd: u64) -> Result<Arc<dyn File>> {
        let file = self.files().get(fd)?;
        if file.mount_object().is_none() {
            return Err(Errno::EINVAL);
        }
        Ok(file)
    }

    /// `fsopen`: a context for a new file system of the type `name`.
    fn fsopen(&mut self, name: u64, flags: u64) -> Result<u64> {
        const FSOPEN_CLOEXEC: u64 = 1;
        if self.shared.ids().euid != 0 {
            return Err(Errno::EPERM);
        }
        if flags & !FSOPEN_CLOEXEC != 0 {
            return Err(Errno::EINVAL);
        }
        let name = self.memory().read_string(name, 64)?;
        let kind = mountapi::Kind::named(&name)?;
        let context = mountapi::Context::new(mountapi::Target::New(kind));
        let cloexec = if flags & FSOPEN_CLOEXEC != 0 {
            abi::O_CLOEXEC
        } else {
            0
        };
        self.add_file(Arc::new(mountapi::Object::Context(context)), cloexec)
    }

    /// `fsconfig`: set an option of a context, make its file system
    /// (`FSCONFIG_CMD_CREATE`) or reconfigure the mount it picked
    /// (`FSCONFIG_CMD_RECONFIGURE`). The arguments each command takes are
    /// checked first, as on Linux.
    fn fsconfig(&mut self, a: [u64; 6]) -> Result<u64> {
        const SET_FLAG: u64 = 0;
        const SET_STRING: u64 = 1;
        const SET_BINARY: u64 = 2;
        const SET_PATH: u64 = 3;
        const SET_PATH_EMPTY: u64 = 4;
        const SET_FD: u64 = 5;
        const CMD_CREATE: u64 = 6;
        const CMD_RECONFIGURE: u64 = 7;
        const CMD_CREATE_EXCL: u64 = 8;
        let (fd, command, key, value, aux) = (a[0], a[1], a[2], a[3], a[4] as i32);
        if (fd as i32) < 0 {
            return Err(Errno::EINVAL);
        }
        let wrong = match command {
            SET_FLAG => key == 0 || value != 0 || aux != 0,
            SET_STRING => key == 0 || value == 0 || aux != 0,
            SET_BINARY => key == 0 || value == 0 || aux <= 0,
            SET_PATH | SET_PATH_EMPTY => key == 0 || value == 0 || (aux != -100 && aux < 0),
            SET_FD => key == 0 || value != 0 || aux < 0,
            CMD_CREATE | CMD_RECONFIGURE | CMD_CREATE_EXCL => key != 0 || value != 0 || aux != 0,
            _ => return Err(Errno::EOPNOTSUPP),
        };
        if wrong {
            return Err(Errno::EINVAL);
        }
        let file = self.mount_object(fd)?;
        let Some(mountapi::Object::Context(context)) = file.mount_object() else {
            return Err(Errno::EINVAL);
        };
        match command {
            CMD_CREATE | CMD_CREATE_EXCL => {
                let mountapi::Target::New(kind) = context.target else {
                    return Err(Errno::EINVAL);
                };
                let root = match kind {
                    mountapi::Kind::Tmpfs => Self::new_tmpfs(&context.options()),
                    mountapi::Kind::Proc => crate::procfs::new(crate::namespace::initial_vfs()),
                    mountapi::Kind::Configfs => kernel::configfs::root(),
                    mountapi::Kind::Ext2 => {
                        let source = context.source().ok_or(Errno::EINVAL)?;
                        self.mount_ext2(&source)?
                    }
                };
                context.set_created(root)?;
            }
            CMD_RECONFIGURE => {
                let mountapi::Target::Picked { start, path } = &context.target else {
                    return Err(Errno::EINVAL);
                };
                if let Some(read_only) = context.read_only() {
                    let flags = self.vfs.flags_at(start, path)?;
                    let flags = if read_only {
                        flags | kestrel_vfs::vfs::MOUNT_READ_ONLY
                    } else {
                        flags & !kestrel_vfs::vfs::MOUNT_READ_ONLY
                    };
                    self.vfs.set_flags(start, path, flags)?;
                }
            }
            _ => {
                let key = String::from_utf8(self.memory().read_string(key, 256)?)
                    .map_err(|_| Errno::EINVAL)?;
                let value = match command {
                    SET_STRING | SET_PATH | SET_PATH_EMPTY => Some(
                        String::from_utf8(self.memory().read_string(value, 4096)?)
                            .map_err(|_| Errno::EINVAL)?,
                    ),
                    _ => None,
                };
                context.set(key, value)?;
            }
        }
        Ok(0)
    }

    /// `fsmount`: the file system a context made, as a mount not attached
    /// anywhere yet, with the `MOUNT_ATTR_*` flags `attributes`.
    fn fsmount(&mut self, fd: u64, flags: u64, attributes: u64) -> Result<u64> {
        const FSMOUNT_CLOEXEC: u64 = 1;
        if flags & !FSMOUNT_CLOEXEC != 0 {
            return Err(Errno::EINVAL);
        }
        let mut mount_flags = mountapi::flags_of_attributes(attributes)?;
        let file = self.mount_object(fd)?;
        let Some(mountapi::Object::Context(context)) = file.mount_object() else {
            return Err(Errno::EINVAL);
        };
        let (root, read_only) = context.created().ok_or(Errno::EINVAL)?;
        if read_only {
            mount_flags |= kestrel_vfs::vfs::MOUNT_READ_ONLY;
        }
        let detached = mountapi::Detached {
            root,
            flags: core::sync::atomic::AtomicU32::new(mount_flags),
            attached: core::sync::atomic::AtomicBool::new(false),
        };
        let cloexec = if flags & FSMOUNT_CLOEXEC != 0 {
            abi::O_CLOEXEC
        } else {
            0
        };
        self.add_file(Arc::new(mountapi::Object::Detached(detached)), cloexec)
    }

    /// Where an `*at` call's `path` from `directory` is, as a starting
    /// point and a path the VFS can find again: with `empty_ok` an empty
    /// path is the descriptor's own file.
    fn place(&self, directory: u64, path: &str, empty_ok: bool) -> Result<(Arc<Location>, String)> {
        if path.is_empty() && empty_ok {
            let file = self.files().get(directory)?;
            let location = file.vfs().ok_or(Errno::EINVAL)?.location().clone();
            return Ok((location, String::from(".")));
        }
        Ok((self.base(directory, path)?, String::from(path)))
    }

    /// `fspick`: a context for reconfiguring the mount at `path`.
    fn fspick(&mut self, directory: u64, path: u64, flags: u64) -> Result<u64> {
        const FSPICK_CLOEXEC: u64 = 1;
        const FSPICK_EMPTY_PATH: u64 = 8;
        if self.shared.ids().euid != 0 {
            return Err(Errno::EPERM);
        }
        if flags & !0xF != 0 {
            return Err(Errno::EINVAL);
        }
        let path = self.path(path)?;
        let (start, path) = self.place(directory, &path, flags & FSPICK_EMPTY_PATH != 0)?;
        // Only the root of a mount can be picked.
        self.vfs.flags_at(&start, &path)?;
        let context = mountapi::Context::new(mountapi::Target::Picked { start, path });
        let cloexec = if flags & FSPICK_CLOEXEC != 0 {
            abi::O_CLOEXEC
        } else {
            0
        };
        self.add_file(Arc::new(mountapi::Object::Context(context)), cloexec)
    }

    /// `open_tree`: the file at `path` as an `O_PATH` descriptor, or with
    /// `OPEN_TREE_CLONE` a copy of the mounted tree there (a bind mount
    /// not attached anywhere yet).
    fn open_tree(&mut self, directory: u64, path: u64, flags: u64) -> Result<u64> {
        const OPEN_TREE_CLONE: u64 = 1;
        const AT_NO_AUTOMOUNT: u64 = 0x800;
        const AT_RECURSIVE: u64 = 0x8000;
        let known = OPEN_TREE_CLONE
            | abi::O_CLOEXEC
            | AT_EMPTY_PATH
            | AT_NO_AUTOMOUNT
            | AT_RECURSIVE
            | AT_SYMLINK_NOFOLLOW;
        if flags & !known != 0 {
            return Err(Errno::EINVAL);
        }
        let clone = flags & OPEN_TREE_CLONE != 0;
        if clone && self.shared.ids().euid != 0 {
            return Err(Errno::EPERM);
        }
        let path = self.path(path)?;
        let (start, path) = self.place(directory, &path, flags & AT_EMPTY_PATH != 0)?;
        let follow = flags & AT_SYMLINK_NOFOLLOW == 0;
        let creds = self.creds();
        let location = self.vfs.resolve_as(&creds, &start, &path, follow)?;
        let cloexec = flags & abi::O_CLOEXEC;
        if clone {
            let root = location.inode().clone();
            let mount_flags = self.vfs.flags_of(root.metadata().device);
            let detached = mountapi::Detached {
                root,
                flags: core::sync::atomic::AtomicU32::new(mount_flags),
                attached: core::sync::atomic::AtomicBool::new(false),
            };
            return self.add_file(Arc::new(mountapi::Object::Detached(detached)), cloexec);
        }
        let options = kestrel_vfs::vfs::OpenOptions {
            path: true,
            no_follow: !follow,
            ..Default::default()
        };
        let open = self.vfs.open_location(&creds, location, options)?;
        self.add_file(Arc::new(VfsFile::path_only(open)), cloexec)
    }

    /// `move_mount`: attach a mount `fsmount` or `open_tree` made at the
    /// place `to` names. Moving a mount that is attached is not supported
    /// (`EINVAL`).
    fn move_mount(&mut self, a: [u64; 6]) -> Result<u64> {
        const F_EMPTY_PATH: u64 = 0x4;
        const T_EMPTY_PATH: u64 = 0x40;
        if a[4] & !0x377 != 0 {
            return Err(Errno::EINVAL);
        }
        if self.shared.ids().euid != 0 {
            return Err(Errno::EPERM);
        }
        let (from_path, to_path) = (self.path(a[1])?, self.path(a[3])?);
        let file = if from_path.is_empty() && a[4] & F_EMPTY_PATH != 0 {
            self.files().get(a[0])?
        } else {
            // Inside a detached tree, or an attached mount: found, but not
            // movable here.
            let from = self.files().get(a[0]);
            if let Ok(file) = &from
                && let Some(mountapi::Object::Detached(detached)) = file.mount_object()
            {
                detached.root.lookup(&from_path)?;
                return Err(Errno::EINVAL);
            }
            let start = self.base(a[0], &from_path)?;
            self.vfs
                .resolve_as(&self.creds(), &start, &from_path, true)?;
            return Err(Errno::EINVAL);
        };
        let Some(mountapi::Object::Detached(detached)) = file.mount_object() else {
            return Err(Errno::EINVAL);
        };
        let (start, path) = self.place(a[2], &to_path, a[4] & T_EMPTY_PATH != 0)?;
        if detached.attached.load(Ordering::Acquire) {
            return Err(Errno::EINVAL);
        }
        let flags = detached.flags.load(Ordering::Acquire);
        self.vfs
            .mount_flags(&start, &path, detached.root.clone(), flags)?;
        detached.attached.store(true, Ordering::Release);
        Ok(0)
    }

    /// `mount_setattr`: set and clear `MOUNT_ATTR_*` flags of the mount at
    /// `path` (a detached one, or the root of an attached one).
    fn mount_setattr(&mut self, a: [u64; 6]) -> Result<u64> {
        const AT_NO_AUTOMOUNT: u64 = 0x800;
        const AT_RECURSIVE: u64 = 0x8000;
        if a[2] & !(AT_EMPTY_PATH | AT_SYMLINK_NOFOLLOW | AT_NO_AUTOMOUNT | AT_RECURSIVE) != 0 {
            return Err(Errno::EINVAL);
        }
        // struct mount_attr: attr_set, attr_clr, propagation, userns_fd.
        if a[4] < 32 {
            return Err(Errno::EINVAL);
        }
        if self.shared.ids().euid != 0 {
            return Err(Errno::EPERM);
        }
        let mut raw = [0u8; 32];
        self.memory().read(a[3], &mut raw)?;
        let word = |at: usize| u64::from_le_bytes(raw[at..at + 8].try_into().expect("8 bytes"));
        let (set, clear) = (
            mountapi::flags_of_attributes(word(0))?,
            mountapi::flags_of_attributes(word(8))?,
        );
        let path = self.path(a[1])?;
        if path.is_empty() && a[2] & AT_EMPTY_PATH != 0 {
            let file = self.files().get(a[0])?;
            if let Some(mountapi::Object::Detached(detached)) = file.mount_object() {
                let flags = detached.flags.load(Ordering::Acquire);
                detached
                    .flags
                    .store((flags | set) & !clear, Ordering::Release);
                return Ok(0);
            }
        }
        let (start, path) = self.place(a[0], &path, a[2] & AT_EMPTY_PATH != 0)?;
        let flags = self.vfs.flags_at(&start, &path)?;
        self.vfs.set_flags(&start, &path, (flags | set) & !clear)?;
        Ok(0)
    }

    /// `shmat`: attach segment `id` at `address` (rounded down with
    /// `SHM_RND`; replacing what is there only with `SHM_REMAP`), or
    /// wherever there is room.
    fn shmat(&mut self, id: i32, address: u64, flags: u64) -> Result<u64> {
        const PAGE: u64 = 4096;
        const SHM_RDONLY: u64 = 0o10000;
        const SHM_RND: u64 = 0o20000;
        const SHM_REMAP: u64 = 0o40000;
        let address = if flags & SHM_RND != 0 {
            address & !(PAGE - 1)
        } else if !address.is_multiple_of(PAGE) {
            return Err(Errno::EINVAL);
        } else {
            address
        };
        let read_only = flags & SHM_RDONLY != 0;
        let space = self.ipc();
        let now = wall_clock().as_secs();
        let (frames, _) =
            self.ipc()
                .attach(id, read_only, &self.shared.ids(), self.shared.pid, now)?;
        let len = frames.len() as u64 * PAGE;
        let attached = (|| {
            if address != 0 {
                let end = address.checked_add(len).ok_or(Errno::EINVAL)?;
                if flags & SHM_REMAP == 0 && self.memory().is_used(address, end) {
                    return Err(Errno::EINVAL);
                }
            }
            self.memory()
                .attach_frames((address != 0).then_some(address), &frames, read_only)
        })();
        match attached {
            Ok(at) => {
                self.group.shm.lock().push((at, len, id, space));
                Ok(at)
            }
            Err(error) => {
                space.detach(id, self.shared.pid, now);
                Err(error)
            }
        }
    }

    /// `semop` and `semtimedop`: `count` operations from `address`.
    fn semop(
        &mut self,
        id: i32,
        address: u64,
        count: u64,
        deadline: Option<Duration>,
    ) -> Result<u64> {
        if count as usize > crate::ipc::SEMOPM {
            return Err(Errno::E2BIG);
        }
        let mut bytes = alloc::vec![0u8; count as usize * 6];
        self.memory().read(address, &mut bytes)?;
        let ops: Vec<crate::ipc::SemOp> = bytes
            .as_chunks::<6>()
            .0
            .iter()
            .map(|op| crate::ipc::SemOp {
                number: u16::from_le_bytes([op[0], op[1]]),
                op: i16::from_le_bytes([op[2], op[3]]),
                flags: i16::from_le_bytes([op[4], op[5]]),
            })
            .collect();
        let space = self.ipc();
        let pid = self.shared.pid;
        space.semop(
            id,
            &ops,
            deadline,
            &self.shared.ids(),
            pid,
            wall_clock().as_secs(),
        )?;
        // The set keeps the sums; the process notes where to look at exit.
        if ops.iter().any(|op| op.flags & crate::ipc::SEM_UNDO != 0) {
            let mut sets = self.group.sem_undo.lock();
            if !sets
                .iter()
                .any(|(other, set, _)| Arc::ptr_eq(other, &space) && *set == id)
            {
                sets.push((space, id, pid));
            }
        }
        Ok(0)
    }

    /// `semctl`: `argument` is the `union semun` passed by value (a
    /// pointer, or `SETVAL`'s int).
    fn semctl(&mut self, id: i32, number: u64, command: u64, argument: u64) -> Result<u64> {
        use crate::ipc::{self, SemAnswer, SemControl};
        let ids = self.shared.ids();
        let now = wall_clock().as_secs();
        let pid = self.shared.pid;
        let command = command & !ipc::IPC_64;
        let index = number as usize;
        let control = match command {
            ipc::IPC_STAT | ipc::SEM_STAT => SemControl::Stat { any: false },
            // SEM_STAT_ANY
            20 => SemControl::Stat { any: true },
            ipc::IPC_SET => {
                let mut bytes = [0u8; 48];
                self.memory().read(argument, &mut bytes)?;
                let word =
                    |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"));
                SemControl::Set {
                    uid: word(4),
                    gid: word(8),
                    mode: word(20) as u16,
                }
            }
            ipc::IPC_RMID => SemControl::Remove,
            ipc::GETVAL => SemControl::GetValue(index),
            ipc::GETPID => SemControl::GetPid(index),
            ipc::GETNCNT => SemControl::GetWaitingMore(index),
            ipc::GETZCNT => SemControl::GetWaitingZero(index),
            ipc::GETALL => SemControl::GetAll,
            ipc::SETVAL => SemControl::SetValue(index, argument as i32),
            ipc::SETALL => {
                let count = self.ipc().sem_count(id)?;
                let mut bytes = alloc::vec![0u8; count * 2];
                self.memory().read(argument, &mut bytes)?;
                SemControl::SetAll(
                    bytes
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|value| i32::from(u16::from_le_bytes([value[0], value[1]])))
                        .collect(),
                )
            }
            ipc::IPC_INFO | ipc::SEM_INFO => {
                let (bytes, highest) = self.ipc().sem_info(command == ipc::SEM_INFO);
                self.memory().write(argument, &bytes)?;
                return Ok(highest as u64);
            }
            _ => return Err(Errno::EINVAL),
        };
        match self.ipc().semctl(id, control, &ids, pid, now)? {
            SemAnswer::Number(value) => Ok(value),
            SemAnswer::Stat(bytes) => {
                self.memory().write(argument, &bytes)?;
                Ok(if command == ipc::IPC_STAT {
                    0
                } else {
                    id as u64
                })
            }
            SemAnswer::Values(values) => {
                let bytes: Vec<u8> = values
                    .iter()
                    .flat_map(|value| value.to_le_bytes())
                    .collect();
                self.memory().write(argument, &bytes)?;
                Ok(0)
            }
        }
    }

    /// `msgctl`.
    fn msgctl(&mut self, id: i32, command: u64, buffer: u64) -> Result<u64> {
        use crate::ipc::{self, MsgControl};
        let ids = self.shared.ids();
        let now = wall_clock().as_secs();
        let command = command & !ipc::IPC_64;
        match command {
            ipc::IPC_STAT | ipc::MSG_STAT | 13 => {
                // MSG_STAT_ANY (13) looks whatever the permissions.
                let any = command == 13;
                let bytes = self
                    .ipc()
                    .msgctl(id, MsgControl::Stat { any }, &ids, now)?
                    .expect("stat answers");
                self.memory().write(buffer, &bytes)?;
                Ok(if command == ipc::IPC_STAT {
                    0
                } else {
                    id as u64
                })
            }
            ipc::IPC_SET => {
                let mut bytes = [0u8; 120];
                self.memory().read(buffer, &mut bytes)?;
                let word =
                    |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"));
                let limit = u64::from_le_bytes(bytes[88..96].try_into().expect("8 bytes"));
                self.ipc()
                    .msgctl(
                        id,
                        MsgControl::Set {
                            uid: word(4),
                            gid: word(8),
                            mode: word(20) as u16,
                            limit: limit as usize,
                        },
                        &ids,
                        now,
                    )
                    .map(|_| 0)
            }
            ipc::IPC_RMID => self
                .ipc()
                .msgctl(id, MsgControl::Remove, &ids, now)
                .map(|_| 0),
            ipc::IPC_INFO | ipc::MSG_INFO => {
                let (bytes, highest) = self.ipc().msg_info(command == ipc::MSG_INFO);
                self.memory().write(buffer, &bytes)?;
                Ok(highest as u64)
            }
            _ => Err(Errno::EINVAL),
        }
    }

    /// `shmctl`.
    fn shmctl(&mut self, id: i32, command: u64, buffer: u64) -> Result<u64> {
        use crate::ipc::{self, Control};
        let ids = self.shared.ids();
        let now = wall_clock().as_secs();
        match command & !ipc::IPC_64 {
            ipc::IPC_STAT | ipc::SHM_STAT | ipc::SHM_STAT_ANY => {
                let any = command & !ipc::IPC_64 == ipc::SHM_STAT_ANY;
                let bytes = self
                    .ipc()
                    .shmctl(id, Control::Stat { any }, &ids, now)?
                    .expect("stat answers");
                self.memory().write(buffer, &bytes)?;
                // SHM_STAT names the segment by index, and answers its ID.
                Ok(if command & !ipc::IPC_64 == ipc::IPC_STAT {
                    0
                } else {
                    id as u64
                })
            }
            ipc::IPC_SET => {
                let mut bytes = [0u8; 48];
                self.memory().read(buffer, &mut bytes)?;
                let word =
                    |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().expect("4 bytes"));
                self.ipc()
                    .shmctl(
                        id,
                        Control::Set {
                            uid: word(4),
                            gid: word(8),
                            mode: word(20) as u16,
                        },
                        &ids,
                        now,
                    )
                    .map(|_| 0)
            }
            ipc::IPC_RMID => self.ipc().shmctl(id, Control::Remove, &ids, now).map(|_| 0),
            ipc::SHM_LOCK | ipc::SHM_UNLOCK => {
                let lock = command & !ipc::IPC_64 == ipc::SHM_LOCK;
                self.ipc()
                    .shmctl(id, Control::Lock { lock }, &ids, now)
                    .map(|_| 0)
            }
            ipc::IPC_INFO => {
                let (bytes, highest) = self.ipc().shm_info_limits();
                self.memory().write(buffer, &bytes)?;
                Ok(highest as u64)
            }
            ipc::SHM_INFO => {
                let (bytes, highest) = self.ipc().shm_info_usage();
                self.memory().write(buffer, &bytes)?;
                Ok(highest as u64)
            }
            _ => Err(Errno::EINVAL),
        }
    }

    /// `mknod`: a regular file, FIFO, device node or socket node at
    /// `path`; `device` in Linux's encoding.
    fn mknod(&mut self, directory: u64, path: u64, mode: u64, device: u64) -> Result<u64> {
        let kind = match mode & 0o170000 {
            0 | 0o100000 => FileType::Regular,
            0o010000 => FileType::Fifo,
            0o020000 => FileType::CharDevice,
            0o060000 => FileType::BlockDevice,
            0o140000 => FileType::Socket,
            0o040000 => return Err(Errno::EPERM),
            _ => return Err(Errno::EINVAL),
        };
        // Device nodes take privilege (CAP_MKNOD).
        if matches!(kind, FileType::CharDevice | FileType::BlockDevice) && !self.creds().privileged
        {
            return Err(Errno::EPERM);
        }
        let rdev = if matches!(kind, FileType::CharDevice | FileType::BlockDevice) {
            let major = (device >> 8 & 0xFFF | device >> 32 & !0xFFF) as u32;
            let minor = (device & 0xFF | device >> 12 & !0xFF) as u32;
            (major, minor)
        } else {
            (0, 0)
        };
        let path = self.path(path)?;
        let base = self.base(directory, &path)?;
        self.vfs
            .make_node_as(
                &self.creds(),
                &base,
                &path,
                kind,
                (mode & 0o7777 & !u64::from(self.umask())) as u16,
                rdev,
            )
            .map(|_| 0)
    }

    fn mkdir(&mut self, directory: u64, path: u64, mode: u64) -> Result<u64> {
        let path = self.path(path)?;
        let base = self.base(directory, &path)?;
        self.vfs
            .make_node_as(
                &self.creds(),
                &base,
                &path,
                FileType::Directory,
                (mode & 0o7777 & !u64::from(self.umask())) as u16,
                (0, 0),
            )
            .map(|_| 0)
    }

    fn unlink(&mut self, directory: u64, path: u64, flags: u64) -> Result<u64> {
        // AT_REMOVEDIR is the only flag; Linux checks before anything else.
        if flags & !AT_REMOVEDIR != 0 {
            return Err(Errno::EINVAL);
        }
        let path = self.path(path)?;
        let base = self.base(directory, &path)?;
        self.vfs
            .unlink_as(&self.creds(), &base, &path, flags & AT_REMOVEDIR != 0)
            .map(|()| 0)
    }

    fn readlink(&mut self, directory: u64, path: u64, out: u64, size: u64) -> Result<u64> {
        if size as i32 <= 0 {
            return Err(Errno::EINVAL);
        }
        let path = self.path(path)?;
        // An empty path reads the link the descriptor is (`O_PATH`); the
        // working directory is none.
        if path.is_empty() && directory == AT_FDCWD {
            return Err(Errno::ENOENT);
        }
        let target = if path.is_empty() {
            let file = self.files().get(directory)?;
            file.vfs().ok_or(Errno::ENOENT)?.inode().read_link()?
        } else {
            let base = self.base(directory, &path)?;
            self.vfs
                .resolve_as(&self.creds(), &base, &path, false)?
                .inode()
                .read_link()?
        };
        let len = target.len().min(size as usize);
        self.memory().write(out, &target.as_bytes()[..len])?;
        Ok(len as u64)
    }

    /// `access` and `faccessat`: with the real IDs (the effective ones
    /// with `AT_EACCESS`), whether `mode` (read 4, write 2, execute 1, or
    /// 0 for existence) is allowed.
    fn access(&mut self, directory: u64, path: u64, mode: u64, flags: u64) -> Result<u64> {
        const AT_EACCESS: u64 = 0x200;
        if mode & !7 != 0 || flags & !(AT_EACCESS | AT_SYMLINK_NOFOLLOW | AT_EMPTY_PATH) != 0 {
            return Err(Errno::EINVAL);
        }
        let path = self.path(path)?;
        let ids = self.shared.ids();
        let creds = Credentials {
            root: self.group.root.lock().clone(),
            ..if flags & AT_EACCESS != 0 {
                ids.fs()
            } else {
                ids.real()
            }
        };
        let base = self.base(directory, &path)?;
        let location =
            self.vfs
                .resolve_as(&creds, &base, &path, flags & AT_SYMLINK_NOFOLLOW == 0)?;
        if mode != 0 {
            let metadata = location.inode().metadata();
            // Writing a regular file, directory or link on a read-only
            // file system: EROFS, whoever asks.
            if mode & 2 != 0
                && matches!(
                    metadata.kind,
                    FileType::Regular | FileType::Directory | FileType::Symlink
                )
                && self.vfs.is_read_only(metadata.device)
            {
                return Err(Errno::EROFS);
            }
            creds.check(&metadata, mode as u8)?;
        }
        Ok(0)
    }

    fn fcntl(&mut self, fd: u64, command: u64, argument: u64) -> Result<u64> {
        const F_DUPFD: u64 = 0;
        const F_GETFD: u64 = 1;
        const F_SETFD: u64 = 2;
        const F_GETFL: u64 = 3;
        const F_SETFL: u64 = 4;
        const F_DUPFD_CLOEXEC: u64 = 1030;
        match command {
            F_DUPFD | F_DUPFD_CLOEXEC => {
                Ok(self
                    .files()
                    .copy_from(fd, argument as usize, command == F_DUPFD_CLOEXEC)?
                    as u64)
            }
            F_GETFD => Ok(u64::from(self.files().close_on_exec(fd)?)),
            F_SETFD => self
                .files()
                .set_close_on_exec(fd, argument & 1 != 0)
                .map(|()| 0),
            F_GETFL => {
                let nonblocking = if self.files().nonblocking(fd) {
                    abi::O_NONBLOCK
                } else {
                    0
                };
                let file = self.files().get(fd)?;
                Ok(file.access_mode() | nonblocking)
            }
            F_SETFL => self
                .files()
                .set_nonblocking(fd, argument & abi::O_NONBLOCK != 0)
                .map(|()| 0),
            5..=7 | 36..=38 => self.record_lock(fd, command, argument),
            // F_SETPIPE_SZ, F_GETPIPE_SZ
            1031 | 1032 => {
                let file = self.files().get(fd)?;
                let pipe = file.pipe().cloned().ok_or(Errno::EBADF)?;
                if command == 1032 {
                    return Ok(pipe.capacity() as u64);
                }
                if argument > i32::MAX as u64 {
                    return Err(Errno::EINVAL);
                }
                // Past pipe-max-size only for root (CAP_SYS_RESOURCE).
                let max = crate::procfs::sys_number("fs", "pipe-max-size").unwrap_or(1 << 20);
                if argument > max && self.shared.ids().euid != 0 {
                    return Err(Errno::EPERM);
                }
                pipe.resize(argument as usize).map(|size| size as u64)
            }
            // F_SETOWN, F_GETOWN, F_SETSIG, F_GETSIG, F_SETOWN_EX,
            // F_GETOWN_EX: who gets SIGIO for the description, and which
            // signal.
            8 => {
                let id = argument as i32;
                let owner = match id {
                    0 => None,
                    id if id < 0 => Some((F_OWNER_PGRP, -id)),
                    id => Some((F_OWNER_PID, id)),
                };
                self.set_owner(fd, owner)
            }
            9 => {
                let file = self.files().get(fd)?;
                Ok(match owner_of(&file).owner {
                    Some((F_OWNER_PGRP, id)) => (-id) as i64 as u64,
                    Some((_, id)) => id as u64,
                    None => 0,
                })
            }
            10 => {
                if argument > u64::from(signal::NSIG) {
                    return Err(Errno::EINVAL);
                }
                let file = self.files().get(fd)?;
                change_owner(&file, |owner| owner.signal = argument as u8);
                Ok(0)
            }
            11 => {
                let file = self.files().get(fd)?;
                Ok(u64::from(owner_of(&file).signal))
            }
            15 => {
                let mut raw = [0u8; 8];
                self.memory().read(argument, &mut raw)?;
                let kind = i32::from_le_bytes(raw[..4].try_into().expect("4 bytes"));
                let id = i32::from_le_bytes(raw[4..].try_into().expect("4 bytes"));
                if !matches!(kind, F_OWNER_TID | F_OWNER_PID | F_OWNER_PGRP) {
                    return Err(Errno::EINVAL);
                }
                self.set_owner(fd, (id != 0).then_some((kind, id)))
            }
            16 => {
                let file = self.files().get(fd)?;
                let (kind, id) = owner_of(&file).owner.unwrap_or((F_OWNER_PID, 0));
                let mut raw = [0u8; 8];
                raw[..4].copy_from_slice(&kind.to_le_bytes());
                raw[4..].copy_from_slice(&id.to_le_bytes());
                self.memory().write(argument, &raw)?;
                Ok(0)
            }
            // F_SETLEASE, F_GETLEASE
            1024 => self.set_lease(fd, argument),
            1025 => {
                let file = self.files().get(fd)?;
                let lease = file
                    .vfs()
                    .and_then(|open| crate::lease::get(open.inode(), description_key(&file)));
                Ok(lease.map_or(F_UNLCK, u64::from))
            }
            _ => Err(Errno::EINVAL),
        }
    }

    /// `io_setup`: a context for `nr_events` requests, named by a page
    /// mapped for it (see [`crate::aio`]), whose address goes to `at`,
    /// which has to hold 0.
    fn io_setup(&mut self, nr_events: u64, at: u64) -> Result<u64> {
        let mut current = [0u8; 8];
        self.memory().read(at, &mut current)?;
        if current != [0; 8] || nr_events as u32 == 0 {
            return Err(Errno::EINVAL);
        }
        let asked = crate::aio::Contexts::reserve(nr_events as u32)?;
        const PAGE: u64 = 4096;
        let base = match self.mmap(0, PAGE, 3, 0x22, u64::MAX, 0) {
            Ok(base) => base,
            Err(error) => {
                crate::aio::Contexts::unreserve(asked);
                return Err(error);
            }
        };
        self.group.aio.add(base, PAGE, asked);
        if let Err(error) = self.memory().write(at, &base.to_le_bytes()) {
            let _ = self.group.aio.remove(base);
            let _ = self.memory().unmap(base, PAGE);
            return Err(error);
        }
        Ok(0)
    }

    /// `io_submit`: carry out up to `nr` requests (`struct iocb`s whose
    /// addresses are at `list`) and queue their completions. How many were
    /// taken; an error only if the first was refused.
    fn io_submit(&mut self, id: u64, nr: u64, list: u64) -> Result<u64> {
        if (nr as i64) < 0 {
            return Err(Errno::EINVAL);
        }
        let context = self.group.aio.get(id)?;
        let mut done = 0;
        while done < nr {
            match self.submit_one(&context, list.wrapping_add(done * 8)) {
                Ok(()) => done += 1,
                Err(error) if done == 0 => return Err(error),
                Err(_) => break,
            }
        }
        Ok(done)
    }

    fn submit_one(&mut self, context: &crate::aio::Context, at: u64) -> Result<()> {
        const PREAD: u16 = 0;
        const PWRITE: u16 = 1;
        const FSYNC: u16 = 2;
        const FDSYNC: u16 = 3;
        const PREADV: u16 = 7;
        const PWRITEV: u16 = 8;
        const IOCB_FLAG_RESFD: u32 = 1;
        let mut pointer = [0u8; 8];
        self.memory().read(at, &mut pointer)?;
        let address = u64::from_le_bytes(pointer);
        let mut iocb = [0u8; 64];
        self.memory().read(address, &mut iocb)?;
        let word = |at: usize| u64::from_le_bytes(iocb[at..at + 8].try_into().expect("8 bytes"));
        let half = |at: usize| u32::from_le_bytes(iocb[at..at + 4].try_into().expect("4 bytes"));
        let (data, opcode, fd) = (word(0), u16::from_le_bytes([iocb[16], iocb[17]]), half(20));
        let (buffer, len, offset) = (word(24), word(32), word(40));
        let (reserved, flags, resfd) = (word(48), half(56), half(60));
        if reserved != 0 {
            return Err(Errno::EINVAL);
        }
        let signal = if flags & IOCB_FLAG_RESFD != 0 {
            let file = self.files().get(u64::from(resfd))?;
            file.eventfd().ok_or(Errno::EINVAL)?;
            Some(file)
        } else {
            None
        };
        let file = self.files().get(u64::from(fd))?;
        let (reads, writes) = (file.access_mode() != 1, file.access_mode() != 0);
        match opcode {
            PREAD | PREADV if !reads => return Err(Errno::EBADF),
            PWRITE | PWRITEV if !writes => return Err(Errno::EBADF),
            PREAD | PWRITE | PREADV | PWRITEV | FSYNC | FDSYNC => {}
            _ => return Err(Errno::EINVAL),
        }
        if !context.has_room() {
            return Err(Errno::EAGAIN);
        }
        // The request is taken; how it went is in its completion.
        let pieces = match opcode {
            PREAD | PWRITE => Ok(alloc::vec![(buffer, len)]),
            PREADV | PWRITEV => self.iovec_array(buffer, len),
            _ => Ok(alloc::vec::Vec::new()),
        };
        let result = pieces.and_then(|pieces| {
            if (offset as i64) < 0 {
                return Err(Errno::EINVAL);
            }
            if matches!(opcode, FSYNC | FDSYNC) {
                return file.sync().map(|()| 0);
            }
            let mut moved = 0u64;
            for (base, len) in pieces {
                let len = len.min(io::MAX_TRANSFER as u64) as u32;
                let op = if matches!(opcode, PREAD | PREADV) {
                    Op::Read {
                        fd: u64::from(fd),
                        address: base,
                        len,
                        offset: Some(offset + moved),
                    }
                } else {
                    Op::Write {
                        fd: u64::from(fd),
                        address: base,
                        len,
                        offset: Some(offset + moved),
                    }
                };
                let step = io::execute(&self.memory, &self.group.files, &op, Mode::Wait)
                    .expect("waiting gives a result")?;
                moved += step;
                if step < u64::from(len) {
                    break;
                }
            }
            Ok(moved)
        });
        let result = match result {
            Ok(count) => count as i64,
            Err(error) => -i64::from(error.0),
        };
        context.complete(crate::aio::event(data, address, result));
        if let Some(eventfd) = signal.as_ref().and_then(|file| file.eventfd()) {
            eventfd.signal();
        }
        Ok(())
    }

    /// `count` `struct iovec`s at `at`: where and how long.
    fn iovec_array(&mut self, at: u64, count: u64) -> Result<Vec<(u64, u64)>> {
        if count > 1024 {
            return Err(Errno::EINVAL);
        }
        let mut raw = alloc::vec![0u8; count as usize * 16];
        self.memory().read(at, &mut raw)?;
        Ok(raw
            .as_chunks::<16>()
            .0
            .iter()
            .map(|pair| {
                let word =
                    |at: usize| u64::from_le_bytes(pair[at..at + 8].try_into().expect("8 bytes"));
                (word(0), word(8))
            })
            .collect())
    }

    /// `io_getevents` and `io_pgetevents` (whose `struct { sigmask, size }`
    /// at `masking`, if any, holds while it waits): at least `least` and at
    /// most `most` completions into the `struct io_event`s at `out`,
    /// waiting at most the `struct timespec` at `timeout` (forever if
    /// none).
    fn io_getevents(
        &mut self,
        id: u64,
        least: u64,
        most: u64,
        out: u64,
        timeout: u64,
        masking: u64,
    ) -> Result<u64> {
        let context = self.group.aio.get(id)?;
        let (least, most) = (least as i64, most as i64);
        if least < 0 || most < 0 || least > most {
            return Err(Errno::EINVAL);
        }
        let timeout = if timeout == 0 {
            None
        } else {
            Some(self.timespec(timeout)?)
        };
        if masking != 0 {
            let mut pair = [0u8; 16];
            self.memory().read(masking, &mut pair)?;
            let mask = u64::from_le_bytes(pair[..8].try_into().expect("8 bytes"));
            if mask != 0 {
                let mut set = [0u8; 8];
                self.memory().read(mask, &mut set)?;
                self.restore_mask = Some(self.thread.blocked());
                self.thread.set_blocked(u64::from_le_bytes(set));
            }
        }
        let deadline = timeout.map(|timeout| time::now() + timeout);
        loop {
            let alive = self.group.aio.get(id).is_ok();
            if context.completed() >= least as usize || !alive {
                break;
            }
            if family::interrupted() {
                return Err(Errno::EINTR);
            }
            let left = match deadline {
                Some(deadline) => match deadline.checked_sub(time::now()) {
                    Some(left) if !left.is_zero() => left,
                    _ => break,
                },
                None => Duration::from_millis(100),
            };
            let _ = context.ready.wait_until_timeout(left, || {
                (context.completed() >= least as usize || family::interrupted()).then_some(())
            });
        }
        let events = context.take(most as usize);
        for (index, event) in events.iter().enumerate() {
            self.memory()
                .write(out + (index * crate::aio::EVENT_SIZE) as u64, event)?;
        }
        Ok(events.len() as u64)
    }

    /// `F_SETOWN` and `F_SETOWN_EX`: the process or group must exist.
    fn set_owner(&mut self, fd: u64, owner: Option<(i32, i32)>) -> Result<u64> {
        let file = self.files().get(fd)?;
        if let Some((kind, id)) = owner {
            let exists = match kind {
                F_OWNER_TID => self.find_thread_local(id as u32).is_some(),
                F_OWNER_PGRP => family::all()
                    .iter()
                    .any(|process| Some(process.group()) == self.global_id(id as u32)),
                _ => self.find_local(id as u32).is_some(),
            };
            if !exists {
                return Err(Errno::ESRCH);
            }
        }
        change_owner(&file, |current| current.owner = owner);
        Ok(0)
    }

    /// `F_SETLEASE`: a read lease (0) on a file opened only for reading
    /// that nobody writes to, a write lease (1) on one nobody else has
    /// open for writing, or none (2); the file's owner's (or root's). The
    /// caller becomes the description's owner, who is told when the lease
    /// is broken (see [`crate::lease`]).
    fn set_lease(&mut self, fd: u64, kind: u64) -> Result<u64> {
        let file = self.files().get(fd)?;
        let Some(open) = file.vfs() else {
            return Err(Errno::EINVAL);
        };
        let metadata = open.inode().metadata();
        if metadata.kind != FileType::Regular || kind > 2 {
            return Err(Errno::EINVAL);
        }
        let ids = self.shared.ids();
        if ids.fsuid != 0 && ids.fsuid != metadata.uid {
            return Err(Errno::EACCES);
        }
        let writers = crate::file::text::writers(open.inode());
        let own = u32::from(file.access_mode() != 0);
        let lease = match kind {
            0 if file.access_mode() != 0 || writers > 0 => return Err(Errno::EAGAIN),
            0 => Some(false),
            1 if writers > own => return Err(Errno::EAGAIN),
            1 => Some(true),
            _ => None,
        };
        let pid = self.shared.pid;
        let state = owner_of(&file);
        crate::lease::set(
            open.inode(),
            description_key(&file),
            lease,
            pid,
            state.signal,
        )?;
        if lease.is_some() {
            // As the caller numbers itself (F_GETOWN reports it so).
            let own = self.local_id(pid) as i32;
            change_owner(&file, |owner| owner.owner = Some((F_OWNER_PID, own)));
        }
        Ok(0)
    }

    /// `F_GETLK`, `F_SETLK`, `F_SETLKW` (5 to 7) and their `F_OFD_*`
    /// forms (36 to 38), on the `struct flock` at `address`.
    fn record_lock(&mut self, fd: u64, command: u64, address: u64) -> Result<u64> {
        const F_RDLCK: i16 = 0;
        const F_WRLCK: i16 = 1;
        const F_UNLCK: i16 = 2;
        let file = self.files().get(fd)?;
        let mut flock = [0u8; 32];
        self.memory().read(address, &mut flock)?;
        let kind = i16::from_le_bytes([flock[0], flock[1]]);
        let whence = i16::from_le_bytes([flock[2], flock[3]]);
        let start = i64::from_le_bytes(flock[8..16].try_into().expect("8 bytes"));
        let len = i64::from_le_bytes(flock[16..24].try_into().expect("8 bytes"));
        let pid = i32::from_le_bytes(flock[24..28].try_into().expect("4 bytes"));
        let description = command >= 36;
        if description && pid != 0 {
            return Err(Errno::EINVAL);
        }
        let owner = if description {
            locks::Owner::Description(Arc::as_ptr(&file) as *const () as usize)
        } else {
            locks::Owner::Process(self.shared.pid)
        };
        let base = match whence {
            0 => 0,
            1 => file.seek(0, Whence::Current)? as i64,
            2 => file.metadata().size as i64,
            _ => return Err(Errno::EINVAL),
        };
        let first = base.checked_add(start).ok_or(Errno::EOVERFLOW)?;
        let (from, to) = match len {
            0 => (first, i64::MAX),
            len if len > 0 => (first, first.checked_add(len).ok_or(Errno::EOVERFLOW)?),
            len => (first + len, first),
        };
        if from < 0 {
            return Err(Errno::EINVAL);
        }
        let (from, to) = (
            from as u64,
            if to == i64::MAX { u64::MAX } else { to as u64 },
        );
        let write = match kind {
            F_RDLCK => Some(false),
            F_WRLCK => Some(true),
            F_UNLCK => None,
            _ => return Err(Errno::EINVAL),
        };
        let metadata = file.metadata();
        let key = (metadata.device, metadata.inode);
        if matches!(command, 5 | 36) {
            let write = write.ok_or(Errno::EINVAL)?;
            let mut out = flock;
            match locks::conflict(key, owner, from, to, write) {
                None => out[..2].copy_from_slice(&F_UNLCK.to_le_bytes()),
                Some(lock) => {
                    let kind = if lock.write { F_WRLCK } else { F_RDLCK };
                    out[..2].copy_from_slice(&kind.to_le_bytes());
                    out[2..4].copy_from_slice(&0i16.to_le_bytes());
                    out[8..16].copy_from_slice(&(lock.start as i64).to_le_bytes());
                    let len = if lock.end == u64::MAX {
                        0
                    } else {
                        (lock.end - lock.start) as i64
                    };
                    out[16..24].copy_from_slice(&len.to_le_bytes());
                    let holder = match lock.owner {
                        locks::Owner::Process(pid) => self.local_id(pid) as i32,
                        locks::Owner::Description(_) => -1,
                    };
                    out[24..28].copy_from_slice(&holder.to_le_bytes());
                }
            }
            self.memory().write(address, &out)?;
            return Ok(0);
        }
        // A read lock needs a file open for reading, a write lock one open
        // for writing.
        let mode = file.access_mode();
        match write {
            Some(false) if mode == 1 => return Err(Errno::EBADF),
            Some(true) if mode == 0 => return Err(Errno::EBADF),
            _ => {}
        }
        locks::set(key, owner, from, to, write, matches!(command, 7 | 38)).map(|()| 0)
    }

    /// The `ioctl`s of `/dev/loop-control` and of loop devices.
    fn loop_ioctl(&mut self, file: &Arc<dyn File>, request: u64, argument: u64) -> Result<u64> {
        const LOOP_SET_FD: u64 = 0x4C00;
        const LOOP_CLR_FD: u64 = 0x4C01;
        const LOOP_SET_STATUS: u64 = 0x4C02;
        const LOOP_GET_STATUS: u64 = 0x4C03;
        const LOOP_SET_STATUS64: u64 = 0x4C04;
        const LOOP_GET_STATUS64: u64 = 0x4C05;
        const LOOP_CHANGE_FD: u64 = 0x4C06;
        const LOOP_SET_CAPACITY: u64 = 0x4C07;
        const LOOP_SET_DIRECT_IO: u64 = 0x4C08;
        const LOOP_SET_BLOCK_SIZE: u64 = 0x4C09;
        const LOOP_CONFIGURE: u64 = 0x4C0A;
        const LOOP_CTL_ADD: u64 = 0x4C80;
        const LOOP_CTL_REMOVE: u64 = 0x4C81;
        const LOOP_CTL_GET_FREE: u64 = 0x4C82;
        const BLKGETSIZE: u64 = 0x1260;
        const BLKFLSBUF: u64 = 0x1261;
        const BLKSSZGET: u64 = 0x1268;
        const BLKBSZGET: u64 = 0x8008_1270;
        const BLKGETSIZE64: u64 = 0x8008_1272;
        const BLKRRPART: u64 = 0x125F;
        if file.loop_control() {
            return match request {
                LOOP_CTL_GET_FREE => {
                    crate::loopdev::free(crate::namespace::initial_vfs()).map(u64::from)
                }
                LOOP_CTL_ADD => {
                    crate::loopdev::add(crate::namespace::initial_vfs(), argument as u32)
                        .map(|()| argument)
                }
                LOOP_CTL_REMOVE => {
                    crate::loopdev::remove(crate::namespace::initial_vfs(), argument as u32)
                        .map(|()| argument)
                }
                _ => Err(Errno::ENOTTY),
            };
        }
        let device = file.loop_device().ok_or(Errno::ENOTTY)?.device.clone();
        // The backing file of LOOP_SET_FD, LOOP_CHANGE_FD and
        // LOOP_CONFIGURE, and whether it may be written.
        let backing = |process: &Process, fd: u64| -> Result<(Arc<dyn File>, bool)> {
            let backing = process.files().get(fd)?;
            let writable = backing.vfs().is_some_and(|open| open.options().write);
            Ok((backing, writable))
        };
        match request {
            LOOP_SET_FD => {
                let (backing, writable) = backing(self, argument)?;
                device.bind(crate::namespace::initial_vfs(), backing, writable, None, 0)?;
            }
            LOOP_CONFIGURE => {
                // struct loop_config: fd, block_size, loop_info64.
                let mut raw = [0u8; 8 + crate::loopdev::Info::SIZE];
                self.memory().read(argument, &mut raw)?;
                let fd = u32::from_le_bytes(raw[..4].try_into().expect("4 bytes"));
                let block_size = u32::from_le_bytes(raw[4..8].try_into().expect("4 bytes"));
                let info = crate::loopdev::Info::from_bytes(&raw[8..]);
                let (backing, writable) = backing(self, u64::from(fd))?;
                device.bind(
                    crate::namespace::initial_vfs(),
                    backing,
                    writable,
                    Some(&info),
                    block_size,
                )?;
            }
            LOOP_CLR_FD => device.unbind(crate::namespace::initial_vfs())?,
            LOOP_CHANGE_FD => {
                let (backing, _) = backing(self, argument)?;
                device.change(crate::namespace::initial_vfs(), backing)?;
            }
            LOOP_SET_STATUS | LOOP_SET_STATUS64 => {
                let info = if request == LOOP_SET_STATUS64 {
                    let mut raw = [0u8; crate::loopdev::Info::SIZE];
                    self.memory().read(argument, &mut raw)?;
                    crate::loopdev::Info::from_bytes(&raw)
                } else {
                    let mut raw = [0u8; crate::loopdev::OLD_INFO_SIZE];
                    self.memory().read(argument, &mut raw)?;
                    crate::loopdev::Info::from_old_bytes(&raw)
                };
                device.set_status(crate::namespace::initial_vfs(), &info)?;
            }
            LOOP_GET_STATUS64 => {
                let out = device.status(&file.metadata())?;
                self.memory().write(argument, &out)?;
            }
            LOOP_GET_STATUS => {
                let out = device.old_status(&file.metadata())?;
                self.memory().write(argument, &out)?;
            }
            LOOP_SET_CAPACITY => device.refresh(crate::namespace::initial_vfs())?,
            LOOP_SET_DIRECT_IO => {
                device.set_direct(crate::namespace::initial_vfs(), argument != 0)?
            }
            LOOP_SET_BLOCK_SIZE => device.set_block_size(argument)?,
            BLKGETSIZE64 => self
                .memory()
                .write(argument, &device.size().to_le_bytes())?,
            BLKGETSIZE => self
                .memory()
                .write(argument, &(device.size() / 512).to_le_bytes())?,
            BLKSSZGET => self
                .memory()
                .write(argument, &device.block_size().to_le_bytes())?,
            BLKBSZGET => self
                .memory()
                .write(argument, &device.block_size().to_le_bytes())?,
            BLKFLSBUF => {}
            BLKRRPART => crate::loopdev::rescan(crate::namespace::initial_vfs(), device.index)?,
            _ => return Err(Errno::ENOTTY),
        }
        Ok(0)
    }

    /// `ioctl` on a namespace file: its type, its owner's user ID (of a
    /// user namespace), or a new descriptor for its owner or parent.
    fn namespace_ioctl(
        &mut self,
        namespace: Arc<crate::namespace::Namespace>,
        request: u32,
        argument: u64,
    ) -> Result<u64> {
        use crate::namespace::{Kind, NS_GET_NSTYPE, NS_GET_OWNER_UID, NsFile};
        match request {
            NS_GET_NSTYPE => Ok(namespace.kind.flag()),
            NS_GET_OWNER_UID if namespace.kind == Kind::User => {
                self.memory()
                    .write(argument, &namespace.creator.to_le_bytes())?;
                Ok(0)
            }
            NS_GET_OWNER_UID => Err(Errno::EINVAL),
            _ => {
                let related = NsFile(namespace).related(request, &self.shared.namespaces())?;
                let fd = self.files().add(Arc::new(NsFile(related)), true)?;
                Ok(fd as u64)
            }
        }
    }

    /// `ioctl` on a socket: the interfaces and routes (see [`netdev`]) and
    /// the urgent-data mark.
    fn socket_ioctl(&mut self, file: &Arc<dyn File>, request: u32, argument: u64) -> Result<u64> {
        const SIOCATMARK: u32 = 0x8905;
        let privileged = self.shared.ids().euid == 0;
        if netdev::is_interface_request(request) {
            let mut ifreq = [0u8; netdev::IFREQ_SIZE];
            self.memory().read(argument, &mut ifreq)?;
            let stack = self.shared.namespaces().net.stack();
            let named = core::str::from_utf8(netdev::name_of(&ifreq)).unwrap_or("");
            let ethernet = (request != netdev::SIOCGIFNAME && named != "lo")
                .then(|| stack.interface(named))
                .flatten();
            if let Some(interface) = ethernet {
                netdev::answer_ethernet(request, &mut ifreq, privileged, &stack, &interface)?;
            } else if request == netdev::SIOCGIFNAME {
                let index = i32::from_le_bytes(ifreq[16..20].try_into().expect("4 bytes"));
                let name = netdev::name_by_index(&stack, index).ok_or(Errno::ENODEV)?;
                let len = name.len().min(15);
                ifreq[..16].fill(0);
                ifreq[..len].copy_from_slice(&name.as_bytes()[..len]);
            } else {
                netdev::answer(request, &mut ifreq, privileged, stack.is_up(), |up| {
                    stack.set_up(up)
                })?;
            }
            self.memory().write(argument, &ifreq)?;
            return Ok(0);
        }
        match request {
            // No urgent data is ever kept, so a stream is never at the
            // mark; other sockets do not know the request.
            SIOCATMARK => {
                let stream = file
                    .socket()
                    .is_none_or(|socket| socket.socket().kind().is_stream());
                if !stream || file.packet().is_some() {
                    return Err(Errno::ENOTTY);
                }
                self.memory().write(argument, &0i32.to_le_bytes())?;
                Ok(0)
            }
            netdev::SIOCGIFCONF => {
                // `struct ifconf`: a length, then (aligned) the buffer.
                let mut header = [0u8; 16];
                self.memory().read(argument, &mut header)?;
                let room = i32::from_le_bytes(header[..4].try_into().expect("4 bytes"));
                let buffer = u64::from_le_bytes(header[8..].try_into().expect("8 bytes"));
                let entries = netdev::configuration(&self.shared.namespaces().net.stack());
                let len = if buffer == 0 {
                    entries.len()
                } else {
                    // Whole entries that fit, as Linux gives them.
                    let fit = (room.max(0) as usize / netdev::IFREQ_SIZE) * netdev::IFREQ_SIZE;
                    let len = fit.min(entries.len());
                    self.memory().write(buffer, &entries[..len])?;
                    len
                };
                self.memory().write(argument, &(len as i32).to_le_bytes())?;
                Ok(0)
            }
            netdev::SIOCADDRT | netdev::SIOCDELRT => {
                if !privileged {
                    return Err(Errno::EPERM);
                }
                let mut entry = [0u8; netdev::RTENTRY_SIZE];
                self.memory().read(argument, &mut entry)?;
                let route = netdev::route_request(&entry)?;
                let device = if route.device == 0 {
                    None
                } else {
                    let name = self.memory().read_string(route.device, 16)?;
                    Some(String::from_utf8(name).map_err(|_| Errno::ENODEV)?)
                };
                let stack = self.shared.namespaces().net.stack();
                netdev::change_route(
                    &stack,
                    request == netdev::SIOCADDRT,
                    &route,
                    device.as_deref(),
                )?;
                Ok(0)
            }
            _ => Err(Errno::ENOTTY),
        }
    }

    /// `ioctl` on `/dev/rtcN`: the size of what is copied in or out is
    /// in the request, as Linux encodes it.
    fn rtc_ioctl(
        &mut self,
        rtc: &crate::rtcdev::RtcFile,
        request: u32,
        argument: u64,
    ) -> Result<u64> {
        let size = (request >> 16 & 0x3fff) as usize;
        let writes_in = request >> 30 == 1;
        let mut input = alloc::vec![0u8; if writes_in { size } else { 0 }];
        if writes_in {
            self.memory().read(argument, &mut input)?;
        }
        // Setting the clock is root's (CAP_SYS_TIME).
        let privileged = self.shared.ids().euid == 0;
        let output = rtc.ioctl(request, &input, privileged)?;
        if !output.is_empty() {
            self.memory().write(argument, &output)?;
        }
        Ok(0)
    }

    /// `ioctl` on `/dev/input/eventN`: a request that writes passes a
    /// pointer to its value, except `EVIOCGRAB` and `EVIOCREVOKE`, which
    /// take the value itself; a request that reads names the size of the
    /// caller's buffer, and returns how much it filled.
    fn evdev_ioctl(
        &mut self,
        evdev: &crate::evdev::EvdevFile,
        request: u32,
        argument: u64,
    ) -> Result<u64> {
        use crate::evdev::{EVIOCGRAB, EVIOCREVOKE};
        let size = (request >> 16 & 0x3fff) as usize;
        let writes_in = request >> 30 == 1 && request != EVIOCGRAB && request != EVIOCREVOKE;
        // `EVIOCGMTSLOTS` has the axis it asks for in the reply's first word.
        let given = match crate::evdev::is_mt_request(request) {
            true => size.min(4),
            false if writes_in => size,
            false => 0,
        };
        let mut input = alloc::vec![0u8; given];
        if given > 0 {
            self.memory().read(argument, &mut input)?;
        }
        let (output, result) = evdev.ioctl(request, &input, argument)?;
        if !output.is_empty() {
            self.memory().write(argument, &output)?;
        }
        Ok(result)
    }

    fn ioctl(&mut self, fd: u64, request: u64, argument: u64) -> Result<u64> {
        // The request is an unsigned int; C libraries that pass an int
        // sign-extend it, and Linux ignores the upper half.
        let request = request as u32 as u64;
        const TCGETS: u64 = 0x5401;
        const TCSETS: u64 = 0x5402;
        const TCSETSF: u64 = 0x5404;
        const TIOCGPGRP: u64 = 0x540F;
        const TIOCSPGRP: u64 = 0x5410;
        const TIOCSCTTY: u64 = 0x540E;
        const TIOCGWINSZ: u64 = 0x5413;
        // `struct termios2`: `struct termios`, then the input and output
        // speeds in baud. Recent C libraries use these for `tcgetattr`.
        const TCGETS2: u64 = 0x802C_542A;
        const TCSETS2: u64 = 0x402C_542B;
        const TCSETSF2: u64 = 0x402C_542D;
        const SPEED: u32 = 115_200;
        const FIONBIO: u64 = 0x5421;
        const FIONREAD: u64 = 0x541B;
        const BLKSSZGET: u64 = 0x1268;
        const BLKROGET: u64 = 0x125e;
        const BLKFLSBUF: u64 = 0x1261;
        let file = self.files().get(fd)?;
        if file.loop_device().is_some() || file.loop_control() {
            return self.loop_ioctl(&file, request, argument);
        }
        if let Some(rtc) = file.rtc() {
            return self.rtc_ioctl(rtc, request as u32, argument);
        }
        if let Some(evdev) = file.evdev() {
            return self.evdev_ioctl(evdev, request as u32, argument);
        }
        if let Some(i2c) = file.i2c_dev() {
            // Each copy takes the memory lock alone: the transfer sleeps.
            let mut user = LockedMemory(&self.memory);
            return i2c.ioctl(request as u32, argument, &mut user);
        }
        if let Some(block) = file.block_device() {
            let range = || {
                let mut raw = [0u8; 16];
                self.memory().read(argument, &mut raw)?;
                Ok([
                    u64::from_le_bytes(raw[..8].try_into().expect("8 bytes")),
                    u64::from_le_bytes(raw[8..].try_into().expect("8 bytes")),
                ])
            };
            if let Some(answer) = block.range_ioctl(request, range) {
                return answer.map(|()| 0);
            }
        }
        const BLKDISCARDZEROES: u64 = 0x127c;
        if let Some(block) = file.block_device()
            && let Some(answer) = block.ioctl(request)
        {
            let value = answer?;
            match request {
                BLKFLSBUF => {}
                // An int.
                BLKSSZGET | BLKROGET | BLKDISCARDZEROES => self
                    .memory()
                    .write(argument, &(value as u32).to_le_bytes())?,
                _ => self.memory().write(argument, &value.to_le_bytes())?,
            }
            return Ok(0);
        }
        if request == FIONREAD
            && let Some(count) = file.readable_bytes()
        {
            let count = i32::try_from(count).unwrap_or(i32::MAX);
            self.memory().write(argument, &count.to_le_bytes())?;
            return Ok(0);
        }
        if request == FIONBIO {
            let mut on = [0u8; 4];
            self.memory().read(argument, &mut on)?;
            return self.files().set_nonblocking(fd, on != [0; 4]).map(|()| 0);
        }
        if file.socket().is_some() || file.unix().is_some() || file.packet().is_some() {
            return self.socket_ioctl(&file, request as u32, argument);
        }
        if let Some(namespace) = file.namespace() {
            let namespace = namespace.clone();
            return self.namespace_ioctl(namespace, request as u32, argument);
        }
        // FS_IOC_GETFLAGS and FS_IOC_SETFLAGS, and their 32-bit forms: an
        // int either way.
        const GETFLAGS: [u64; 2] = [0x8008_6601, 0x8004_6601];
        const SETFLAGS: [u64; 2] = [0x4008_6602, 0x4004_6602];
        if let Some(open) = file.vfs()
            && (GETFLAGS.contains(&request) || SETFLAGS.contains(&request))
        {
            let inode = open.inode().clone();
            if GETFLAGS.contains(&request) {
                let flags = inode.attribute_flags().ok_or(Errno::ENOTTY)?;
                self.memory().write(argument, &flags.to_le_bytes())?;
                return Ok(0);
            }
            let mut flags = [0u8; 4];
            self.memory().read(argument, &mut flags)?;
            let flags = u32::from_le_bytes(flags);
            let old = inode.attribute_flags().ok_or(Errno::ENOTTY)?;
            // The owner's (or CAP_FOWNER), and immutable and append-only
            // only root's (CAP_LINUX_IMMUTABLE).
            let ids = self.shared.ids();
            let owner = inode.metadata().uid;
            if ids.euid != 0
                && (ids.fsuid != owner || (flags ^ old) & kestrel_vfs::inode::ATTRIBUTE_FLAGS != 0)
            {
                return Err(Errno::EPERM);
            }
            return inode.set_attribute_flags(flags).map(|()| 0);
        }
        let terminal = file.terminal().ok_or(Errno::ENOTTY)?;
        let modem = request as u32;
        if (crate::serialtty::TIOCMGET..=crate::serialtty::TIOCMSET).contains(&modem) {
            // A terminal without modem lines (the console) has none.
            let serial = file.serial().ok_or(Errno::ENOTTY)?;
            if modem == crate::serialtty::TIOCMGET {
                let lines = serial.tiocmget()?;
                self.memory().write(argument, &lines.to_le_bytes())?;
            } else {
                let mut value = [0u8; 4];
                self.memory().read(argument, &mut value)?;
                serial.tiocmset(modem, u32::from_le_bytes(value))?;
            }
            return Ok(0);
        }
        match request {
            TCGETS => {
                self.memory()
                    .write(argument, &terminal.termios().to_bytes())?;
                Ok(0)
            }
            TCSETS..=TCSETSF | TCSETS2..=TCSETSF2 => {
                let mut bytes = [0u8; crate::tty::Termios::SIZE];
                self.memory().read(argument, &mut bytes)?;
                terminal.set_termios(crate::tty::Termios::from_bytes(&bytes));
                Ok(0)
            }
            TCGETS2 => {
                let mut bytes = [0u8; crate::tty::Termios::SIZE + 8];
                bytes[..crate::tty::Termios::SIZE].copy_from_slice(&terminal.termios().to_bytes());
                bytes[crate::tty::Termios::SIZE..][..4].copy_from_slice(&SPEED.to_le_bytes());
                bytes[crate::tty::Termios::SIZE + 4..].copy_from_slice(&SPEED.to_le_bytes());
                self.memory().write(argument, &bytes)?;
                Ok(0)
            }
            TIOCSPGRP => {
                let mut group = [0u8; 4];
                self.memory().read(argument, &mut group)?;
                let group = self
                    .global_id(u32::from_le_bytes(group))
                    .ok_or(Errno::EPERM)?;
                terminal.set_foreground(group);
                Ok(0)
            }
            TIOCGPGRP => {
                let group =
                    self.local_id(terminal.foreground().unwrap_or_else(|| self.shared.group()));
                self.memory().write(argument, &group.to_le_bytes())?;
                Ok(0)
            }
            // Only a session leader takes a controlling terminal; one that
            // another session holds only with an argument of 1 and root's
            // rights (CAP_SYS_ADMIN on Linux).
            TIOCSCTTY => {
                let session = self.shared.session();
                if session != self.shared.pid {
                    return Err(Errno::EPERM);
                }
                let steal = argument == 1 && self.shared.ids().euid == 0;
                terminal
                    .set_controlling(session, self.shared.group(), steal)
                    .map(|()| 0)
            }
            TIOCGWINSZ => {
                let size = [24u16, 80, 0, 0];
                let mut bytes = [0u8; 8];
                for (index, value) in size.iter().enumerate() {
                    bytes[2 * index..2 * index + 2].copy_from_slice(&value.to_le_bytes());
                }
                self.memory().write(argument, &bytes)?;
                Ok(0)
            }
            _ => {
                kestrel_core::warn!(
                    "linux: process {} made unknown terminal ioctl {:#x}",
                    self.shared.pid,
                    request
                );
                Err(Errno::ENOTTY)
            }
        }
    }

    fn mmap(
        &mut self,
        address: u64,
        len: u64,
        protection: u64,
        flags: u64,
        fd: u64,
        offset: u64,
    ) -> Result<u64> {
        const MAP_SHARED: u64 = 0x01;
        const MAP_PRIVATE: u64 = 0x02;
        const MAP_SHARED_VALIDATE: u64 = 0x03;
        const MAP_TYPE: u64 = 0x0F;
        const MAP_FIXED: u64 = 0x10;
        const MAP_ANONYMOUS: u64 = 0x20;
        const MAP_LOCKED: u64 = 0x2000;
        const MAP_FIXED_NOREPLACE: u64 = 0x10_0000;
        /// Every flag `MAP_SHARED_VALIDATE` takes: Linux's legacy ones
        /// and `MAP_FIXED_NOREPLACE`, not `MAP_SYNC` (no DAX here).
        const KNOWN: u64 = 0x0F
            | 0x10
            | 0x20
            | 0x100
            | 0x800
            | 0x1000
            | 0x2000
            | 0x4000
            | 0x8000
            | 0x1_0000
            | 0x2_0000
            | 0x4_0000
            | 0x10_0000
            | 0x400_0000;
        const PROT_WRITE: u64 = 2;
        // In Linux's order: the descriptor, the length, the offset, the
        // kind of mapping, then what the file allows.
        let file = if flags & MAP_ANONYMOUS == 0 {
            Some(self.files().get(fd)?)
        } else {
            None
        };
        if len == 0 || !offset.is_multiple_of(4096) {
            return Err(Errno::EINVAL);
        }
        let len = page_up(len).ok_or(Errno::ENOMEM)?;
        offset.checked_add(len).ok_or(Errno::EOVERFLOW)?;
        let shared = match flags & MAP_TYPE {
            MAP_SHARED => true,
            MAP_SHARED_VALIDATE if flags & !KNOWN != 0 => return Err(Errno::EOPNOTSUPP),
            MAP_SHARED_VALIDATE => true,
            MAP_PRIVATE => false,
            _ => return Err(Errno::EINVAL),
        };
        // A shared mapping of a file open for reading only never becomes
        // writable (mprotect says EACCES), /dev/zero's included.
        let read_only = file.as_ref().is_some_and(|file| file.access_mode() == 0);
        // /dev/zero maps as anonymous memory, shared or not.
        let file = file.filter(|file| file.metadata().rdev != ZERO_DEVICE);
        if let Some(file) = &file {
            let metadata = file.metadata();
            match metadata.kind {
                FileType::Regular | FileType::BlockDevice => {}
                _ => return Err(Errno::ENODEV),
            }
            let mode = file.access_mode();
            if mode == 1 || (shared && protection & PROT_WRITE != 0 && mode == 0) {
                return Err(Errno::EACCES);
            }
            // Code from a noexec mount does not run (EPERM, as on Linux).
            const PROT_EXEC: u64 = 4;
            if protection & PROT_EXEC != 0
                && self.vfs.flags_of(metadata.device) & kestrel_vfs::vfs::MOUNT_NO_EXEC != 0
            {
                return Err(Errno::EPERM);
            }
        }
        let protection_bits = Protection::from_bits(protection);
        let start = if flags & (MAP_FIXED | MAP_FIXED_NOREPLACE) != 0 {
            if !address.is_multiple_of(4096) {
                return Err(Errno::EINVAL);
            }
            address
        } else {
            self.memory().find_space(len).ok_or(Errno::ENOMEM)?
        };
        let end = start.checked_add(len).ok_or(Errno::ENOMEM)?;
        if flags & MAP_FIXED_NOREPLACE != 0 && self.memory().is_used(start, end) {
            return Err(Errno::EEXIST);
        }
        if flags & MAP_LOCKED != 0 {
            self.may_lock(len)?;
        }
        let lock = |process: &mut Self| {
            if flags & MAP_LOCKED != 0 {
                let _ = process.memory().set_locked(start, end, true, false);
            }
        };
        if shared {
            // Shared, with the file (written back) or with the children.
            let file = file.map(|file| (file, offset));
            self.memory()
                .add_shared(start, end, protection_bits, file, read_only)?;
            lock(self);
            return Ok(start);
        }
        self.memory().add(start, end, protection_bits)?;
        lock(self);
        if let Some(file) = file {
            self.memory().set_from_file(start);
            // A private copy of the file's contents, a page at a time: the
            // mapping's size is the program's to choose, and the kernel
            // takes no buffer of that size for it.
            let mut page = [0u8; 4096];
            let mut at = 0;
            while at < len {
                let mut filled = 0;
                while filled < page.len() {
                    let read = file.read_at(offset + at + filled as u64, &mut page[filled..])?;
                    if read == 0 {
                        break;
                    }
                    filled += read;
                }
                if filled == 0 {
                    break;
                }
                self.memory().fill(start + at, &page[..filled])?;
                if filled < page.len() {
                    break;
                }
                at += 4096;
            }
        }
        Ok(start)
    }

    fn arch_prctl(&mut self, code: u64, address: u64) -> Result<u64> {
        #[cfg(not(target_arch = "aarch64"))]
        {
            const ARCH_SET_GS: u64 = 0x1001;
            const ARCH_SET_FS: u64 = 0x1002;
            const ARCH_GET_FS: u64 = 0x1003;
            const ARCH_GET_GS: u64 = 0x1004;
            const ARCH_GET_CPUID: u64 = 0x1011;
            const ARCH_SET_CPUID: u64 = 0x1012;
            // Linux's TASK_SIZE_MAX: a base past user space is refused.
            const USER_TOP: u64 = (1 << 47) - 4096;
            match code {
                ARCH_SET_FS | ARCH_SET_GS if address >= USER_TOP => Err(Errno::EPERM),
                ARCH_SET_FS => {
                    self.context.fs_base = address;
                    Ok(0)
                }
                ARCH_SET_GS => {
                    self.context.gs_base = address;
                    Ok(0)
                }
                ARCH_GET_FS | ARCH_GET_GS => {
                    let base = if code == ARCH_GET_FS {
                        self.context.fs_base
                    } else {
                        self.context.gs_base
                    };
                    self.memory().write(address, &base.to_le_bytes())?;
                    Ok(0)
                }
                // CPUID always works: Kestrel does not make it fault, so
                // it cannot be turned off (ENODEV, as on a CPU without
                // CPUID faulting).
                ARCH_GET_CPUID => Ok(1),
                ARCH_SET_CPUID => Err(Errno::ENODEV),
                _ => Err(Errno::EINVAL),
            }
        }
        #[cfg(target_arch = "aarch64")]
        {
            let _ = (code, address);
            Err(Errno::ENOSYS)
        }
    }
}

/// The signal a CPU exception means.
/// Where a plain `write` to `file` goes, for a file that has a place: the
/// end when it appends.
fn write_position(file: &dyn File) -> Option<u64> {
    let open = file.vfs()?;
    Some(if open.options().append {
        open.inode().metadata().size
    } else {
        open.position()
    })
}

/// `si_code` of a `SIGSEGV`: nothing mapped there, or a mapping that does
/// not allow the access.
const SEGV_MAPERR: i32 = 1;
const SEGV_ACCERR: i32 = 2;

fn signal_for(reason: ReturnReason) -> u8 {
    if reason.memory_fault().is_some() {
        return SIGSEGV;
    }
    #[cfg(not(target_arch = "aarch64"))]
    if let ReturnReason::Exception { vector, .. } = reason {
        return match vector {
            0 => SIGFPE,
            3 => SIGTRAP,
            6 => SIGILL,
            17 => SIGBUS,
            _ => SIGSEGV,
        };
    }
    #[cfg(target_arch = "aarch64")]
    if let ReturnReason::Exception { class, .. } = reason {
        return match class {
            0x00 | 0x0E => SIGILL,
            0x22 | 0x26 => SIGBUS,
            0x3C => SIGTRAP,
            _ => SIGSEGV,
        };
    }
    SIGSEGV
}

/// A program's memory, locked for each copy alone, for requests that
/// sleep between copies (`/dev/i2c-N`'s transfers).
struct LockedMemory<'a>(&'a Mutex<Memory>);

impl crate::i2cdev::UserMemory for LockedMemory<'_> {
    fn read(&mut self, address: u64, buffer: &mut [u8]) -> Result<()> {
        self.0.lock().read(address, buffer)
    }

    fn write(&mut self, address: u64, data: &[u8]) -> Result<()> {
        self.0.lock().write(address, data)
    }
}
