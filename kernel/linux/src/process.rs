// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! A Linux process: loading a program, running it, and its system calls.
//!
//! A process runs on the task that calls [`Process::run`], which returns
//! when the program exits or is killed. One thread per process for now.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use core::time::Duration;

use kestrel_core::arch::user::{ReturnReason, UserContext};
use kestrel_core::mm::vm::{self, VmPerms};
use kestrel_core::time;
use kestrel_vfs::{Errno, FileType, Location, Result, Vfs, Whence};

use crate::abi::{self, Call};
use crate::elf;
use crate::file::{File, Files, VfsFile, open_device};
use crate::memory::{Memory, Protection, STACK_SIZE, STACK_TOP, page_down, page_up};
use crate::stack::{self, Start};

/// How a process ended, as `wait` reports it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Exit {
    /// `exit` with this code.
    Code(u8),
    /// Killed by this signal.
    Signal(u8),
}

pub const SIGILL: u8 = 4;
pub const SIGTRAP: u8 = 5;
pub const SIGBUS: u8 = 7;
pub const SIGFPE: u8 = 8;
pub const SIGSEGV: u8 = 11;

/// The largest executable the loader reads.
const MAX_EXECUTABLE: u64 = 256 << 20;
/// The longest path a system call takes.
const PATH_MAX: usize = 4096;
/// `AT_FDCWD`: relative to the working directory.
const AT_FDCWD: u64 = (-100i64) as u64;
const AT_SYMLINK_NOFOLLOW: u64 = 0x100;
const AT_REMOVEDIR: u64 = 0x200;
const AT_EMPTY_PATH: u64 = 0x1000;
/// The wall clock at boot: 2026-11-17 00:00 UTC, until there is a real
/// clock to read.
const BOOT_EPOCH: u64 = 1_794_873_600;

static PIDS: AtomicU32 = AtomicU32::new(1);
static RANDOM: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);

/// Bytes that are hard to guess from outside, not cryptographic.
fn random_bytes(out: &mut [u8]) {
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

/// A process.
pub struct Process {
    vfs: &'static Vfs,
    memory: Memory,
    context: UserContext,
    files: Files,
    cwd: Arc<Location>,
    pid: u32,
    clear_tid: u64,
}

fn errno_result(result: Result<u64>) -> u64 {
    match result {
        Ok(value) => value,
        Err(errno) => (-i64::from(errno.0)) as u64,
    }
}

impl Process {
    /// Load the program `program.path` (resolved from `cwd`) into a new
    /// process, ready to run.
    pub fn start(vfs: &'static Vfs, cwd: Arc<Location>, program: Program<'_>) -> Result<Process> {
        let location = vfs.resolve(&cwd, program.path, true)?;
        let metadata = location.inode().metadata();
        if metadata.kind != FileType::Regular {
            return Err(Errno::EACCES);
        }
        if metadata.permissions & 0o111 == 0 {
            return Err(Errno::EACCES);
        }
        if metadata.size > MAX_EXECUTABLE {
            return Err(Errno::ENOMEM);
        }
        let mut image = alloc::vec![0; metadata.size as usize];
        let mut read = 0;
        while read < image.len() {
            let got = location.inode().read_at(read as u64, &mut image[read..])?;
            if got == 0 {
                break;
            }
            read += got;
        }
        image.truncate(read);
        let parsed = elf::parse(&image, elf::MACHINE, STACK_TOP - STACK_SIZE)?;

        let mut memory = Memory::new()?;
        // Pages of the segments, with what they allow; a page two segments
        // share allows what either does.
        let mut pages: alloc::collections::BTreeMap<u64, VmPerms> =
            alloc::collections::BTreeMap::new();
        for segment in &parsed.segments {
            let perms = VmPerms {
                write: segment.access.write,
                execute: segment.access.execute,
            };
            let end = page_up(segment.address + segment.memory_size).ok_or(Errno::ENOEXEC)?;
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
            memory.add(page, page + 4096, Protection(Some(perms)))?;
            top = top.max(page + 4096);
        }
        for segment in &parsed.segments {
            let start = segment.file_offset as usize;
            let bytes = &image[start..start + segment.file_size as usize];
            memory.fill(segment.address, bytes)?;
        }
        memory.set_brk_start(top);
        memory.add(
            STACK_TOP - STACK_SIZE,
            STACK_TOP,
            Protection(Some(VmPerms::READ_WRITE)),
        )?;

        let auxiliary = [
            (stack::AT_PHDR, parsed.headers),
            (stack::AT_PHENT, u64::from(parsed.header_size)),
            (stack::AT_PHNUM, u64::from(parsed.header_count)),
            (stack::AT_PAGESZ, 4096),
            (stack::AT_BASE, 0),
            (stack::AT_FLAGS, 0),
            (stack::AT_ENTRY, parsed.entry),
            (stack::AT_UID, 0),
            (stack::AT_EUID, 0),
            (stack::AT_GID, 0),
            (stack::AT_EGID, 0),
            (stack::AT_HWCAP, 0),
            (stack::AT_CLKTCK, 100),
            (stack::AT_SECURE, 0),
        ];
        let mut random = [0; 16];
        random_bytes(&mut random);
        let start = Start {
            arguments: program.arguments,
            environment: program.environment,
            auxiliary: &auxiliary,
            platform: abi::MACHINE_NAME.as_bytes(),
            random,
            path: program.path.as_bytes(),
        };
        let (stack_image, pointer) = stack::build(STACK_TOP, &start)?;
        memory.write(pointer, &stack_image)?;

        let mut context = UserContext::new();
        context.set_pc(parsed.entry);
        context.set_stack_pointer(pointer);
        Ok(Process {
            vfs,
            memory,
            context,
            files: program.files,
            cwd,
            pid: PIDS.fetch_add(1, Ordering::Relaxed),
            clear_tid: 0,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// Run the program until it exits or is killed.
    pub fn run(&mut self) -> Exit {
        let exit = loop {
            match self.context.execute(&self.memory.vm) {
                ReturnReason::Syscall => {
                    if let Some(exit) = self.system_call() {
                        break exit;
                    }
                }
                ReturnReason::Interrupted => {}
                reason => {
                    if let Some(address) = reason.memory_fault()
                        && self.memory.fault(address as u64)
                    {
                        continue;
                    }
                    break Exit::Signal(signal_for(reason));
                }
            }
        };
        // The CPU lets go of the address space, so that it goes with the
        // process.
        vm::leave_user_space();
        exit
    }

    fn system_call(&mut self) -> Option<Exit> {
        let number = self.context.syscall_number();
        let arguments = self.context.syscall_arguments();
        let Some(call) = abi::call(number) else {
            kestrel_core::warn!(
                "linux: process {} made unknown system call {}",
                self.pid,
                number
            );
            self.context
                .set_syscall_result((-i64::from(Errno::ENOSYS.0)) as u64);
            return None;
        };
        match call {
            Call::Exit | Call::ExitGroup => return Some(Exit::Code(arguments[0] as u8)),
            _ => {}
        }
        let result = self.dispatch(call, arguments);
        self.context.set_syscall_result(errno_result(result));
        None
    }

    fn path(&mut self, address: u64) -> Result<String> {
        let bytes = self.memory.read_string(address, PATH_MAX)?;
        String::from_utf8(bytes).map_err(|_| Errno::ENOENT)
    }

    /// Where a `*at` call's relative paths start.
    fn base(&self, directory: u64) -> Result<Arc<Location>> {
        if directory == AT_FDCWD || directory as i32 == -100 {
            return Ok(self.cwd.clone());
        }
        let file = self.files.get(directory)?;
        let location = file.vfs().ok_or(Errno::ENOTDIR)?.location().clone();
        if location.inode().kind() != FileType::Directory {
            return Err(Errno::ENOTDIR);
        }
        Ok(location)
    }

    fn dispatch(&mut self, call: Call, a: [u64; 6]) -> Result<u64> {
        match call {
            Call::Read => {
                let file = self.files.get(a[0])?;
                let mut buffer = alloc::vec![0; (a[2] as usize).min(1 << 20)];
                let read = file.read(&mut buffer)?;
                self.memory.write(a[1], &buffer[..read])?;
                Ok(read as u64)
            }
            Call::Write => {
                let file = self.files.get(a[0])?;
                let mut buffer = alloc::vec![0; (a[2] as usize).min(1 << 20)];
                self.memory.read(a[1], &mut buffer)?;
                Ok(file.write(&buffer)? as u64)
            }
            Call::Pread64 => {
                let file = self.files.get(a[0])?;
                let mut buffer = alloc::vec![0; (a[2] as usize).min(1 << 20)];
                let read = file.read_at(a[3], &mut buffer)?;
                self.memory.write(a[1], &buffer[..read])?;
                Ok(read as u64)
            }
            Call::Readv | Call::Writev => {
                let file = self.files.get(a[0])?;
                if a[2] > 1024 {
                    return Err(Errno::EINVAL);
                }
                let mut total = 0u64;
                for index in 0..a[2] {
                    let mut vector = [0; 16];
                    self.memory.read(a[1] + 16 * index, &mut vector)?;
                    let base = u64::from_le_bytes(vector[..8].try_into().expect("8 bytes"));
                    let len = u64::from_le_bytes(vector[8..].try_into().expect("8 bytes")) as usize;
                    let mut buffer = alloc::vec![0; len.min(1 << 20)];
                    let done = if call == Call::Writev {
                        self.memory.read(base, &mut buffer)?;
                        file.write(&buffer)?
                    } else {
                        let read = file.read(&mut buffer)?;
                        self.memory.write(base, &buffer[..read])?;
                        read
                    };
                    total += done as u64;
                    if done < len {
                        break;
                    }
                }
                Ok(total)
            }
            Call::Open => self.open(AT_FDCWD, a[0], a[1], a[2]),
            Call::Openat => self.open(a[0], a[1], a[2], a[3]),
            Call::Close => self.files.close(a[0]).map(|()| 0),
            Call::Lseek => {
                let whence = match a[2] {
                    0 => Whence::Start,
                    1 => Whence::Current,
                    2 => Whence::End,
                    _ => return Err(Errno::EINVAL),
                };
                self.files.get(a[0])?.seek(a[1] as i64, whence)
            }
            Call::Fstat => {
                let metadata = self.files.get(a[0])?.metadata();
                self.memory.write(a[1], &abi::stat(&metadata))?;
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
            Call::Getdents64 => self.getdents(a[0], a[1], a[2]),
            Call::Getcwd => {
                let mut path = self.vfs.path_of(&self.cwd)?.into_bytes();
                path.push(0);
                if path.len() as u64 > a[1] {
                    return Err(Errno::ERANGE);
                }
                self.memory.write(a[0], &path)?;
                Ok(path.len() as u64)
            }
            Call::Chdir => {
                let path = self.path(a[0])?;
                let location = self.vfs.resolve(&self.cwd, &path, true)?;
                if location.inode().kind() != FileType::Directory {
                    return Err(Errno::ENOTDIR);
                }
                self.cwd = location;
                Ok(0)
            }
            Call::Mkdir => self.mkdir(AT_FDCWD, a[0], a[1]),
            Call::Mkdirat => self.mkdir(a[0], a[1], a[2]),
            Call::Rmdir => self.unlink(AT_FDCWD, a[0], AT_REMOVEDIR),
            Call::Unlink => self.unlink(AT_FDCWD, a[0], 0),
            Call::Unlinkat => self.unlink(a[0], a[1], a[2]),
            Call::Readlink => self.readlink(AT_FDCWD, a[0], a[1], a[2]),
            Call::Readlinkat => self.readlink(a[0], a[1], a[2], a[3]),
            Call::Access => self.access(AT_FDCWD, a[0]),
            Call::Faccessat => self.access(a[0], a[1]),
            Call::Dup => {
                let file = self.files.get(a[0])?;
                Ok(self.files.add(file, false)? as u64)
            }
            Call::Dup2 | Call::Dup3 => {
                let file = self.files.get(a[0])?;
                if a[0] == a[1] {
                    return if call == Call::Dup2 {
                        Ok(a[1])
                    } else {
                        Err(Errno::EINVAL)
                    };
                }
                let close_on_exec = call == Call::Dup3 && a[2] & abi::O_CLOEXEC != 0;
                self.files.set(a[1] as usize, file, close_on_exec)?;
                Ok(a[1])
            }
            Call::Fcntl => self.fcntl(a[0], a[1], a[2]),
            Call::Ioctl => self.ioctl(a[0], a[1], a[2]),
            Call::Brk => Ok(self.memory.brk(a[0])),
            Call::Mmap => self.mmap(a[0], a[1], a[2], a[3], a[4], a[5]),
            Call::Munmap => self.memory.unmap(a[0], a[1]).map(|()| 0),
            Call::Mprotect => self
                .memory
                .protect(a[0], a[1], Protection::from_bits(a[2]))
                .map(|()| 0),
            Call::Madvise => Ok(0),
            Call::Uname => {
                let mut name = [0u8; 6 * 65];
                let fields = [
                    "Linux",
                    "kestrel",
                    "6.6.0-kestrel",
                    "#1 SMP",
                    abi::MACHINE_NAME,
                    "(none)",
                ];
                for (index, field) in fields.iter().enumerate() {
                    name[65 * index..65 * index + field.len()].copy_from_slice(field.as_bytes());
                }
                self.memory.write(a[0], &name)?;
                Ok(0)
            }
            Call::Getpid | Call::Gettid => Ok(u64::from(self.pid)),
            Call::Getppid => Ok(0),
            Call::Getuid | Call::Geteuid | Call::Getgid | Call::Getegid => Ok(0),
            Call::SetTidAddress => {
                self.clear_tid = a[0];
                Ok(u64::from(self.pid))
            }
            Call::SetRobustList => Ok(0),
            Call::RtSigaction => {
                // No signal is ever delivered yet: every action is the
                // default.
                if a[2] != 0 {
                    #[cfg(not(target_arch = "aarch64"))]
                    let size = 32;
                    #[cfg(target_arch = "aarch64")]
                    let size = 24;
                    self.memory.write(a[2], &[0; 32][..size])?;
                }
                Ok(0)
            }
            Call::RtSigprocmask => {
                if a[2] != 0 {
                    self.memory.write(a[2], &[0; 8])?;
                }
                Ok(0)
            }
            Call::ArchPrctl => self.arch_prctl(a[0], a[1]),
            Call::ClockGettime => {
                let now = time::now();
                let seconds = match a[0] {
                    0 | 5 | 8 | 11 => now.as_secs() + BOOT_EPOCH,
                    1 | 2 | 3 | 4 | 6 | 7 | 9 => now.as_secs(),
                    _ => return Err(Errno::EINVAL),
                };
                let mut out = [0u8; 16];
                out[..8].copy_from_slice(&seconds.to_le_bytes());
                out[8..].copy_from_slice(&u64::from(now.subsec_nanos()).to_le_bytes());
                self.memory.write(a[1], &out)?;
                Ok(0)
            }
            Call::Nanosleep => {
                let duration = self.timespec(a[0])?;
                kestrel_sched::sleep(duration);
                Ok(0)
            }
            Call::ClockNanosleep => {
                let duration = self.timespec(a[2])?;
                if a[1] & 1 != 0 {
                    let epoch = if matches!(a[0], 0 | 5 | 8 | 11) {
                        Duration::from_secs(BOOT_EPOCH)
                    } else {
                        Duration::ZERO
                    };
                    kestrel_sched::sleep_until(duration.saturating_sub(epoch));
                } else {
                    kestrel_sched::sleep(duration);
                }
                Ok(0)
            }
            Call::SchedYield => {
                kestrel_core::task::yield_now();
                Ok(0)
            }
            Call::Getrandom => {
                let mut bytes = alloc::vec![0; (a[1] as usize).min(1 << 16)];
                random_bytes(&mut bytes);
                self.memory.write(a[0], &bytes)?;
                Ok(bytes.len() as u64)
            }
            Call::Prlimit64 => {
                if a[0] != 0 && a[0] != u64::from(self.pid) {
                    return Err(Errno::ESRCH);
                }
                if a[3] != 0 {
                    let limit: u64 = match a[1] {
                        3 => STACK_SIZE,
                        7 => crate::file::MAX_FILES as u64,
                        _ => u64::MAX,
                    };
                    let mut out = [0u8; 16];
                    out[..8].copy_from_slice(&limit.to_le_bytes());
                    out[8..].copy_from_slice(&limit.to_le_bytes());
                    self.memory.write(a[3], &out)?;
                }
                Ok(0)
            }
            Call::Exit | Call::ExitGroup => unreachable!("handled before"),
        }
    }

    fn timespec(&mut self, address: u64) -> Result<Duration> {
        let mut raw = [0u8; 16];
        self.memory.read(address, &mut raw)?;
        let seconds = i64::from_le_bytes(raw[..8].try_into().expect("8 bytes"));
        let nanos = i64::from_le_bytes(raw[8..].try_into().expect("8 bytes"));
        if seconds < 0 || !(0..1_000_000_000).contains(&nanos) {
            return Err(Errno::EINVAL);
        }
        Ok(Duration::new(seconds as u64, nanos as u32))
    }

    fn open(&mut self, directory: u64, path: u64, flags: u64, mode: u64) -> Result<u64> {
        let path = self.path(path)?;
        let base = self.base(directory)?;
        let file = self
            .vfs
            .open(&base, &path, abi::open_options(flags, mode))?;
        let metadata = file.inode().metadata();
        let file: Arc<dyn File> = match metadata.kind {
            FileType::CharDevice => open_device(metadata.rdev)?,
            _ => Arc::new(VfsFile(file)),
        };
        Ok(self.files.add(file, flags & abi::O_CLOEXEC != 0)? as u64)
    }

    fn stat(&mut self, directory: u64, path: u64, out: u64, flags: u64) -> Result<u64> {
        let path = self.path(path)?;
        let metadata = if path.is_empty() && flags & AT_EMPTY_PATH != 0 {
            self.files.get(directory)?.metadata()
        } else {
            let base = self.base(directory)?;
            self.vfs
                .stat(&base, &path, flags & AT_SYMLINK_NOFOLLOW == 0)?
        };
        self.memory.write(out, &abi::stat(&metadata))?;
        Ok(0)
    }

    fn getdents(&mut self, fd: u64, out: u64, size: u64) -> Result<u64> {
        let file = self.files.get(fd)?;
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
        self.memory.write(out, &bytes)?;
        Ok(bytes.len() as u64)
    }

    fn mkdir(&mut self, directory: u64, path: u64, mode: u64) -> Result<u64> {
        let path = self.path(path)?;
        let base = self.base(directory)?;
        self.vfs
            .make_node(
                &base,
                &path,
                FileType::Directory,
                (mode & 0o7777) as u16,
                (0, 0),
            )
            .map(|_| 0)
    }

    fn unlink(&mut self, directory: u64, path: u64, flags: u64) -> Result<u64> {
        let path = self.path(path)?;
        let base = self.base(directory)?;
        self.vfs
            .unlink(&base, &path, flags & AT_REMOVEDIR != 0)
            .map(|()| 0)
    }

    fn readlink(&mut self, directory: u64, path: u64, out: u64, size: u64) -> Result<u64> {
        let path = self.path(path)?;
        let base = self.base(directory)?;
        let target = self.vfs.resolve(&base, &path, false)?.inode().read_link()?;
        let len = target.len().min(size as usize);
        self.memory.write(out, &target.as_bytes()[..len])?;
        Ok(len as u64)
    }

    fn access(&mut self, directory: u64, path: u64) -> Result<u64> {
        let path = self.path(path)?;
        let base = self.base(directory)?;
        self.vfs.resolve(&base, &path, true).map(|_| 0)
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
                let file = self.files.get(fd)?;
                Ok(self
                    .files
                    .add_from(argument as usize, file, command == F_DUPFD_CLOEXEC)?
                    as u64)
            }
            F_GETFD => Ok(u64::from(self.files.close_on_exec(fd)?)),
            F_SETFD => self
                .files
                .set_close_on_exec(fd, argument & 1 != 0)
                .map(|()| 0),
            F_GETFL => Ok(self.files.get(fd)?.access_mode()),
            F_SETFL => self.files.get(fd).map(|_| 0),
            _ => Err(Errno::EINVAL),
        }
    }

    fn ioctl(&mut self, fd: u64, request: u64, argument: u64) -> Result<u64> {
        const TCGETS: u64 = 0x5401;
        const TCSETS: u64 = 0x5402;
        const TCSETSF: u64 = 0x5404;
        const TIOCGPGRP: u64 = 0x540F;
        const TIOCSPGRP: u64 = 0x5410;
        const TIOCGWINSZ: u64 = 0x5413;
        let file = self.files.get(fd)?;
        if !file.is_terminal() {
            return Err(Errno::ENOTTY);
        }
        match request {
            TCGETS => {
                // Input: CR to NL; output: post-process, NL to CR NL; 38400
                // baud, 8 bits, reading on; canonical with echo and signals.
                let mut termios = [0u8; 36];
                termios[0..4].copy_from_slice(&0o400u32.to_le_bytes());
                termios[4..8].copy_from_slice(&0o5u32.to_le_bytes());
                termios[8..12].copy_from_slice(&0o277u32.to_le_bytes());
                termios[12..16].copy_from_slice(&0o105073u32.to_le_bytes());
                self.memory.write(argument, &termios)?;
                Ok(0)
            }
            TCSETS..=TCSETSF | TIOCSPGRP => Ok(0),
            TIOCGPGRP => {
                self.memory.write(argument, &self.pid.to_le_bytes())?;
                Ok(0)
            }
            TIOCGWINSZ => {
                let size = [24u16, 80, 0, 0];
                let mut bytes = [0u8; 8];
                for (index, value) in size.iter().enumerate() {
                    bytes[2 * index..2 * index + 2].copy_from_slice(&value.to_le_bytes());
                }
                self.memory.write(argument, &bytes)?;
                Ok(0)
            }
            _ => Err(Errno::ENOTTY),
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
        const MAP_FIXED: u64 = 0x10;
        const MAP_ANONYMOUS: u64 = 0x20;
        let len = page_up(len).filter(|&len| len > 0).ok_or(Errno::EINVAL)?;
        if !offset.is_multiple_of(4096) {
            return Err(Errno::EINVAL);
        }
        let protection_bits = Protection::from_bits(protection);
        let file = if flags & MAP_ANONYMOUS == 0 {
            let file = self.files.get(fd)?;
            if flags & MAP_SHARED != 0 && protection & 2 != 0 {
                // Writing back to the file is not done yet.
                return Err(Errno::ENODEV);
            }
            Some(file)
        } else {
            None
        };
        let start = if flags & MAP_FIXED != 0 {
            if !address.is_multiple_of(4096) {
                return Err(Errno::EINVAL);
            }
            address
        } else {
            self.memory.find_space(len).ok_or(Errno::ENOMEM)?
        };
        self.memory.add(start, start + len, protection_bits)?;
        if let Some(file) = file {
            // A private copy of the file's contents.
            let mut buffer = alloc::vec![0; len as usize];
            let mut done = 0;
            while done < buffer.len() {
                let read = file.read_at(offset + done as u64, &mut buffer[done..])?;
                if read == 0 {
                    break;
                }
                done += read;
            }
            self.memory.fill(start, &buffer[..done])?;
        }
        Ok(start)
    }

    fn arch_prctl(&mut self, code: u64, address: u64) -> Result<u64> {
        #[cfg(not(target_arch = "aarch64"))]
        {
            const ARCH_SET_FS: u64 = 0x1002;
            const ARCH_GET_FS: u64 = 0x1003;
            match code {
                ARCH_SET_FS => {
                    self.context.fs_base = address;
                    Ok(0)
                }
                ARCH_GET_FS => {
                    let base = self.context.fs_base;
                    self.memory.write(address, &base.to_le_bytes())?;
                    Ok(0)
                }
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
