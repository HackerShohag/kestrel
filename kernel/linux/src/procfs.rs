// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `/proc`: the processes and the kernel, as files made when they are
//! read.
//!
//! Each process has a directory with `cmdline`, `comm`, `stat`, `status`,
//! `maps`, the links `cwd` and `exe`, and `fd/` with a link for each
//! descriptor. `self` points at the reader's own. At the top are
//! `mounts`, `meminfo`, `cpuinfo`, `uptime`, `loadavg`, `version` and
//! `filesystems`, in the formats Linux uses, so that `ps`, `df`, `free`,
//! `tty` and C libraries read them as they would on Linux.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt::Write;

use kestrel_core::sync::SpinLock;
use kestrel_core::{cpu, mm, time};
use kestrel_vfs::{DirEntry, Errno, FileType, FsStats, Inode, Metadata, Result, Times, Vfs};

use crate::family::{self, Shared};
use crate::netsysctl::DEFAULTS as NET_IPV4;

/// `PROC_SUPER_MAGIC`.
pub const MAGIC: u64 = 0x9fa0;
const DEVICE: u64 = 0x5052_4f43;

const GLOBALS: [&str; 9] = [
    "config.gz",
    "cpuinfo",
    "filesystems",
    "loadavg",
    "meminfo",
    "mounts",
    "partitions",
    "uptime",
    "version",
];
const PER_PROCESS: [(&str, FileType); 19] = [
    ("cmdline", FileType::Regular),
    ("comm", FileType::Regular),
    ("cwd", FileType::Symlink),
    ("exe", FileType::Symlink),
    ("fd", FileType::Directory),
    ("fdinfo", FileType::Directory),
    ("gid_map", FileType::Regular),
    ("maps", FileType::Regular),
    ("mountinfo", FileType::Regular),
    ("mounts", FileType::Regular),
    ("ns", FileType::Directory),
    ("setgroups", FileType::Regular),
    ("smaps", FileType::Regular),
    ("stat", FileType::Regular),
    ("status", FileType::Regular),
    ("task", FileType::Directory),
    ("timens_offsets", FileType::Regular),
    ("timerslack_ns", FileType::Regular),
    ("uid_map", FileType::Regular),
];

/// `/proc/sys`: the settings programs and test suites read, as Kestrel
/// has them. Read-only.
/// Paths below `/proc/sys`, a subdirectory after its parent.
const SYS_DIRECTORIES: [&str; 7] = [
    "fs",
    "fs/inotify",
    "fs/mqueue",
    "kernel",
    "net",
    "net/ipv4",
    "vm",
];
const SYS: [(&str, &str, &str); 39] = [
    ("fs", "aio-max-nr", "65536\n"),
    ("fs", "file-max", "1048576\n"),
    ("fs", "lease-break-time", "45\n"),
    ("fs/inotify", "max_queued_events", "16384\n"),
    ("fs/inotify", "max_user_instances", "128\n"),
    ("fs/inotify", "max_user_watches", "8192\n"),
    ("fs/mqueue", "msg_default", "10\n"),
    ("fs/mqueue", "msg_max", "10\n"),
    ("fs/mqueue", "msgsize_default", "8192\n"),
    ("fs/mqueue", "msgsize_max", "8192\n"),
    ("fs/mqueue", "queues_max", "256\n"),
    ("fs", "nr_open", "1024\n"),
    ("fs", "pipe-max-size", "65536\n"),
    // Pages of pipe buffers per user: 0 is "no limit", which is so here.
    ("fs", "pipe-user-pages-hard", "0\n"),
    ("fs", "pipe-user-pages-soft", "0\n"),
    ("kernel", "core_pattern", "core\n"),
    ("kernel", "core_uses_pid", "0\n"),
    ("kernel", "hostname", "kestrel\n"),
    ("kernel", "printk", "4\t4\t1\t7\n"),
    ("kernel", "osrelease", "6.6.0-kestrel\n"),
    ("kernel", "ostype", "Linux\n"),
    ("kernel", "msgmax", "8192\n"),
    ("kernel", "msgmnb", "16384\n"),
    ("kernel", "msgmni", "32000\n"),
    ("kernel", "pid_max", "4194304\n"),
    ("kernel", "sem", "32000\t1024000000\t500\t32000\n"),
    ("kernel", "shmall", "18446744073692774399\n"),
    ("kernel", "shmmax", "18446744073692774399\n"),
    ("kernel", "shmmni", "4096\n"),
    ("kernel", "tainted", "0\n"),
    ("kernel", "threads-max", "65536\n"),
    ("net/ipv4", "tcp_ecn", NET_IPV4[0].1),
    ("net/ipv4", "tcp_moderate_rcvbuf", NET_IPV4[1].1),
    ("net/ipv4", "tcp_rmem", NET_IPV4[2].1),
    ("net/ipv4", "tcp_timestamps", NET_IPV4[3].1),
    ("net/ipv4", "tcp_tw_reuse", NET_IPV4[4].1),
    ("net/ipv4", "tcp_wmem", NET_IPV4[5].1),
    ("vm", "max_map_count", "65530\n"),
    ("vm", "overcommit_memory", "0\n"),
];

/// The TCP options a new socket starts with, from `/proc/sys/net/ipv4`.
pub fn tcp_options() -> kestrel_net::tcp::Options {
    crate::netsysctl::tcp_options(|name| {
        let index = SYS
            .iter()
            .position(|&(within, entry, _)| within == "net/ipv4" && entry == name)?;
        SYS_WRITTEN.lock().get(&index).cloned()
    })
}

/// What has been written to `/proc/sys` files, by index in `SYS`: read
/// back instead of the default. Writing takes root (the files are 0644).
static SYS_WRITTEN: SpinLock<BTreeMap<usize, String>> = SpinLock::new(BTreeMap::new());

/// The value of `/proc/sys/<directory>/<name>` as a number, for what
/// follows a setting (the System V limits).
pub fn sys_number(directory: &str, name: &str) -> Option<u64> {
    let index = SYS
        .iter()
        .position(|&(within, entry, _)| within == directory && entry == name)?;
    let written = SYS_WRITTEN.lock().get(&index).cloned();
    written
        .as_deref()
        .unwrap_or(SYS[index].2)
        .trim()
        .parse()
        .ok()
}

/// `/proc/sysvipc`: the System V objects, a table each.
const SYSV_IPC: [&str; 3] = ["msg", "sem", "shm"];

/// `/proc/net`: the reader's network namespace's tables (see `netdev`).
const NET: [&str; 5] = ["arp", "dev", "dev_mcast", "pnp", "route"];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Node {
    Root,
    Sys,
    SysvIpc,
    SysvIpcFile(usize),
    Net,
    NetFile(usize),
    SysDirectory(usize),
    SysFile(usize),
    SelfLink,
    Global(usize),
    Process(u32),
    /// One of `PER_PROCESS`.
    Entry(u32, usize),
    Fd(u32, usize),
    /// `/proc/<pid>/fdinfo/<fd>`.
    FdInfo(u32, usize),
    /// `/proc/<pid>/task/<tid>` and its `stat`.
    Thread(u32, u32),
    ThreadStat(u32, u32),
    /// `/proc/<pid>/task/<tid>/comm`.
    ThreadComm(u32, u32),
    /// `/proc/<pid>/ns/<name>`, one of `namespace::LINKS`.
    NsLink(u32, usize),
}

/// A thread's state as `stat` shows it: running in user mode, or in a
/// system call (most of which wait).
fn thread_state(call: Option<u64>) -> char {
    if call.is_some() { 'S' } else { 'R' }
}

/// A process's state: a zombie, running if any thread is, else sleeping.
fn process_state(shared: &Shared) -> char {
    if shared.is_zombie() {
        'Z'
    } else if shared.is_stopped() {
        'T'
    } else if shared.thread_calls().iter().any(|(_, call)| call.is_none()) {
        'R'
    } else {
        'S'
    }
}

/// A `stat` line (proc(5)'s 52 fields; what is not kept is 0) for `id`, a
/// process or one of its threads.
fn stat_line(shared: &Shared, id: u32, state: char) -> String {
    let size: u64 = shared.inspect().map_or(0, |inspect| {
        inspect
            .maps()
            .iter()
            .map(|(start, end, _)| end - start)
            .sum()
    });
    // CPU times in clock ticks (100 a second): the process's own, then
    // its reaped children's.
    let ticks = |time: core::time::Duration| time.as_millis() / 10;
    let (own, children) = (shared.times(), shared.children_times());
    let nice = shared.nice.load(core::sync::atomic::Ordering::Relaxed);
    // The foreground group of its controlling terminal (the console is
    // the only one taken with `TIOCSCTTY`), -1 without one.
    let console = crate::console::console();
    let foreground = match console.session() {
        Some(session) if session == shared.session() => console.foreground().map_or(-1, i64::from),
        _ => -1,
    };
    let mut out = String::new();
    let _ = write!(
        out,
        "{id} ({}) {state} {} {} {} 0 {foreground} 0 0 0 0 0 {} {} {} {} {} {nice} {} 0 0 {size} 0",
        comm(shared),
        shared.parent_pid(),
        shared.group(),
        shared.session(),
        ticks(own.user),
        ticks(own.system()),
        ticks(children.user),
        ticks(children.system()),
        20 + nice,
        shared.thread_count()
    );
    out.push_str(&" 0".repeat(52 - 23));
    out.push('\n');
    out
}

pub struct ProcInode {
    vfs: &'static Vfs,
    node: Node,
    /// For `/proc/<pid>`: the process it was found for, so that an open
    /// directory stands for that process even if its number is reused
    /// (`pidfd_send_signal` takes one as a pidfd).
    process: Option<alloc::sync::Weak<Shared>>,
}

/// The root of a `/proc` showing the processes and the mounts of `vfs`.
pub fn new(vfs: &'static Vfs) -> Arc<dyn Inode> {
    Arc::new(ProcInode {
        vfs,
        node: Node::Root,
        process: None,
    })
}

/// The name of a file system, by its `statfs` magic number.
fn fs_name(magic: u64) -> &'static str {
    match magic {
        0x8584_58f6 => "ramfs",
        0x0102_1994 => "tmpfs",
        0x4b4c_4653 => "kestrel-lfs",
        kernel::configfs::CONFIGFS_MAGIC => "configfs",
        MAGIC => "proc",
        _ => "unknown",
    }
}

fn process(pid: u32) -> Result<Arc<Shared>> {
    family::find(pid).ok_or(Errno::ENOENT)
}

/// What `comm` shows: the program's name, at most 15 bytes.
/// `/proc/mounts` (`info` false), or `/proc/<pid>/mountinfo`: a line a
/// mount. A mount's ID is its file system's device number, which is
/// what `statx` reports as `stx_mnt_id`.
fn mounts(vfs: &Vfs, info: bool, out: &mut String) {
    let list = vfs.mounts();
    let root_device = list.first().map_or(0, |(_, root)| root.metadata().device);
    for (at, root) in list {
        let kind = fs_name(root.statfs().map_or(0, |stats| stats.kind));
        if !info {
            let _ = writeln!(out, "{kind} {at} {kind} rw 0 0");
            continue;
        }
        let device = root.metadata().device;
        let major = (device >> 8) & 0xFFF | (device >> 32) & !0xFFF;
        let minor = device & 0xFF | (device >> 12) & !0xFF;
        let parent = if at == "/" { device } else { root_device };
        let _ = writeln!(
            out,
            "{device} {parent} {major}:{minor} / {at} rw - {kind} {kind} rw"
        );
    }
}

/// A process's name (`comm`): what `PR_SET_NAME` set, else its
/// program's, 15 bytes at most.
pub fn comm(shared: &Shared) -> String {
    if let Some(name) = shared.controls().name {
        return name;
    }
    let command = shared.command();
    let name = command.path.rsplit('/').next().unwrap_or("");
    let mut name = String::from(name);
    name.truncate(15);
    name
}

impl ProcInode {
    fn at(&self, node: Node) -> Arc<dyn Inode> {
        Arc::new(ProcInode {
            vfs: self.vfs,
            node,
            process: None,
        })
    }

    /// The process a `/proc/<pid>` directory was found for, while it has
    /// not ended.
    pub fn process(&self) -> Option<Arc<Shared>> {
        self.process
            .as_ref()?
            .upgrade()
            .filter(|process| !process.is_zombie())
    }

    fn kind(&self) -> FileType {
        match self.node {
            Node::Root
            | Node::Process(_)
            | Node::Sys
            | Node::SysDirectory(_)
            | Node::SysvIpc
            | Node::Net => FileType::Directory,
            Node::SysFile(_)
            | Node::SysvIpcFile(_)
            | Node::NetFile(_)
            | Node::ThreadStat(..)
            | Node::ThreadComm(..) => FileType::Regular,
            Node::Thread(..) => FileType::Directory,
            Node::SelfLink | Node::Fd(..) | Node::NsLink(..) => FileType::Symlink,
            Node::FdInfo(..) => FileType::Regular,
            Node::Global(_) => FileType::Regular,
            Node::Entry(_, index) => PER_PROCESS[index].1,
        }
    }

    fn number(&self) -> u64 {
        match self.node {
            Node::Root => 1,
            Node::SelfLink => 2,
            Node::Sys => 20,
            Node::SysvIpc => 16,
            Node::SysvIpcFile(index) => 17 + index as u64,
            Node::Net => 12,
            Node::NetFile(index) => 13 + index as u64,
            Node::SysDirectory(index) => 21 + index as u64,
            Node::SysFile(index) => 32 + index as u64,
            Node::Global(index) => 3 + index as u64,
            Node::Process(pid) => u64::from(pid) << 16,
            Node::Entry(pid, index) => u64::from(pid) << 16 | (1 + index as u64),
            Node::Fd(pid, fd) => u64::from(pid) << 16 | 0x8000 | fd as u64,
            Node::FdInfo(pid, fd) => u64::from(pid) << 16 | 0x4000 | fd as u64,
            Node::NsLink(pid, index) => u64::from(pid) << 16 | 0x2000 | index as u64,
            Node::Thread(_, tid) => 1 << 62 | u64::from(tid) << 2,
            Node::ThreadStat(_, tid) => 1 << 62 | u64::from(tid) << 2 | 1,
            Node::ThreadComm(_, tid) => 1 << 62 | u64::from(tid) << 2 | 2,
        }
    }

    /// A file's contents, made now.
    fn contents(&self) -> Result<String> {
        let mut out = String::new();
        match self.node {
            Node::Global(index) => self.global(GLOBALS[index], &mut out),
            Node::SysFile(index) => match SYS_WRITTEN.lock().get(&index) {
                Some(value) => out.push_str(value),
                None => out.push_str(SYS[index].2),
            },
            Node::NetFile(index) => {
                let stack = family::current().map_or_else(
                    || crate::socket::stack().clone(),
                    |me| me.namespaces().net.stack(),
                );
                out = match NET[index] {
                    "arp" => crate::netdev::arp_table(&stack),
                    "dev" => crate::netdev::device_table(&stack),
                    "dev_mcast" => crate::netdev::multicast_table(&stack),
                    "pnp" => crate::netdev::PNP.lock().clone(),
                    _ => crate::netdev::route_table(&stack),
                }
            }
            Node::SysvIpcFile(index) => {
                out = match SYSV_IPC[index] {
                    "msg" => current_ipc().msg_table(),
                    "sem" => current_ipc().sem_table(),
                    _ => current_ipc().shm_table(),
                }
            }
            Node::ThreadStat(pid, tid) => {
                let shared = process(pid)?;
                let (_, call) = shared
                    .thread_calls()
                    .into_iter()
                    .find(|&(thread, _)| thread == tid)
                    .ok_or(Errno::ENOENT)?;
                out = stat_line(&shared, tid, thread_state(call));
            }
            // Threads share the process's name.
            Node::FdInfo(pid, fd) => {
                out = process(pid)?
                    .inspect()
                    .and_then(|inspect| inspect.fd_info(fd))
                    .ok_or(Errno::ENOENT)?;
            }
            Node::ThreadComm(pid, _) => {
                let _ = writeln!(out, "{}", comm(&*process(pid)?));
            }
            Node::Entry(pid, index) => {
                let shared = process(pid)?;
                match PER_PROCESS[index].0 {
                    "cmdline" => {
                        for argument in shared.command().arguments {
                            out.push_str(&String::from_utf8_lossy(&argument));
                            out.push('\0');
                        }
                    }
                    "comm" => {
                        let _ = writeln!(out, "{}", comm(&shared));
                    }
                    // The process's mount namespace's.
                    "mounts" => mounts(&shared.namespaces().mount.vfs(), false, &mut out),
                    "mountinfo" => mounts(&shared.namespaces().mount.vfs(), true, &mut out),
                    "timerslack_ns" => {
                        let _ = writeln!(out, "{}", shared.controls().timer_slack);
                    }
                    "uid_map" => out.push_str(&shared.namespaces().user.map_text(false)),
                    "gid_map" => out.push_str(&shared.namespaces().user.map_text(true)),
                    "setgroups" => out.push_str(shared.namespaces().user.setgroups_text()),
                    "timens_offsets" => {
                        let offsets = shared.namespaces().time_for_children.offsets();
                        for (name, nanos) in [
                            ("monotonic", offsets.monotonic),
                            ("boottime", offsets.boottime),
                        ] {
                            let _ = writeln!(
                                out,
                                "{name:<10} {:>10} {:>9}",
                                nanos.div_euclid(1_000_000_000),
                                nanos.rem_euclid(1_000_000_000)
                            );
                        }
                    }
                    "status" => {
                        let state = match process_state(&shared) {
                            'Z' => "Z (zombie)",
                            'T' => "T (stopped)",
                            'R' => "R (running)",
                            _ => "S (sleeping)",
                        };
                        let ids = shared.ids();
                        let _ = write!(
                            out,
                            "Name:\t{}\nState:\t{}\nTgid:\t{pid}\nPid:\t{pid}\nPPid:\t{}\nUid:\t{}\t{}\t{}\t{}\nGid:\t{}\t{}\t{}\t{}\nThreads:\t{}\n",
                            comm(&shared),
                            state,
                            shared.parent_pid(),
                            ids.ruid,
                            ids.euid,
                            ids.suid,
                            ids.fsuid,
                            ids.rgid,
                            ids.egid,
                            ids.sgid,
                            ids.fsgid,
                            shared.thread_count()
                        );
                        let _ = writeln!(
                            out,
                            "NoNewPrivs:\t{}",
                            u8::from(shared.controls().no_new_privileges)
                        );
                        if let Some(inspect) = shared.inspect() {
                            let (size, locked) = inspect.memory_use();
                            let _ = write!(
                                out,
                                "VmSize:\t{} kB\nVmLck:\t{} kB\n",
                                size / 1024,
                                locked / 1024
                            );
                        }
                        // Not in Linux's status: where each thread is, by system
                        // call number, to see what waits.
                        for (tid, call) in shared.thread_calls() {
                            match call {
                                Some(number) => {
                                    let _ = writeln!(
                                        out,
                                        "Kestrel-Thread:\t{tid} in system call {number}"
                                    );
                                }
                                None => {
                                    let _ = writeln!(out, "Kestrel-Thread:\t{tid} running");
                                }
                            }
                        }
                    }
                    "stat" => out = stat_line(&shared, pid, process_state(&shared)),
                    name @ ("maps" | "smaps") => {
                        let inspect = shared.inspect();
                        let usage = match (&inspect, name) {
                            (Some(inspect), "smaps") => inspect.region_use(),
                            _ => Default::default(),
                        };
                        for (start, end, perms) in
                            inspect.map(|inspect| inspect.maps()).unwrap_or_default()
                        {
                            let _ = writeln!(
                                out,
                                "{start:08x}-{end:08x} {} 00000000 00:00 0",
                                core::str::from_utf8(&perms).unwrap_or("----")
                            );
                            if name == "smaps" {
                                let (resident, locked) =
                                    usage.get(&start).copied().unwrap_or_default();
                                let size = (end - start) / 1024;
                                let resident = resident / 1024;
                                let locked = if locked { resident } else { 0 };
                                let _ = write!(
                                    out,
                                    "Size:\t{size} kB\nRss:\t{resident} kB\nPss:\t{resident} kB\nLocked:\t{locked} kB\n"
                                );
                            }
                        }
                    }
                    _ => return Err(Errno::EINVAL),
                }
            }
            _ => return Err(Errno::EISDIR),
        }
        Ok(out)
    }

    fn global(&self, name: &str, out: &mut String) {
        match name {
            // The reader's mount namespace's.
            "mounts" => match family::current() {
                Some(me) => mounts(&me.namespaces().mount.vfs(), false, out),
                None => mounts(self.vfs, false, out),
            },
            "meminfo" => {
                let frames = mm::frame::stats();
                let total = frames.total * 4;
                let free = frames.free * 4;
                let _ = write!(
                    out,
                    "MemTotal:       {total} kB\nMemFree:        {free} kB\nMemAvailable:   {free} kB\nBuffers:        0 kB\nCached:         0 kB\nSwapTotal:      0 kB\nSwapFree:       0 kB\n"
                );
            }
            "cpuinfo" => {
                for index in 0..cpu::present_count() {
                    let _ = writeln!(
                        out,
                        "processor\t: {index}\nmodel name\t: Kestrel {}\n",
                        crate::abi::MACHINE_NAME
                    );
                }
            }
            "uptime" => {
                // As the reader's time namespace has it.
                let offset =
                    family::current().map_or(0, |me| me.namespaces().time.offsets().boottime);
                let moved = time::now().as_nanos() as i128 + i128::from(offset);
                let now = core::time::Duration::from_nanos(moved.max(0) as u64);
                let _ = writeln!(
                    out,
                    "{}.{:02} 0.00",
                    now.as_secs(),
                    now.subsec_millis() / 10
                );
            }
            "loadavg" => {
                let processes = family::processes();
                let last = processes
                    .iter()
                    .map(|process| process.pid)
                    .max()
                    .unwrap_or(0);
                let _ = writeln!(out, "0.00 0.00 0.00 1/{} {last}", processes.len());
            }
            "version" => {
                let _ = writeln!(
                    out,
                    "Linux version {} (kestrel) #1 SMP",
                    crate::abi::RELEASE
                );
            }
            "partitions" => out.push_str(&crate::blockdev::partitions()),
            "filesystems" => out.push_str(
                "nodev\tramfs\nnodev\ttmpfs\nnodev\tproc\nnodev\tconfigfs\n\tkestrel-lfs\n\text2\n",
            ),
            _ => {}
        }
    }
}

/// The IPC objects of the reader's namespace, which `/proc/sysvipc` shows.
fn current_ipc() -> Arc<crate::ipc::Space> {
    family::current()
        .map_or_else(crate::namespace::Set::initial, |me| me.namespaces())
        .ipc
        .ipc_space()
}

/// `/proc/<pid>/timens_offsets` written: lines of a clock (its number or
/// name) and an offset in seconds and nanoseconds, for the time namespace
/// the process's children go into. Root's (CAP_SYS_TIME).
fn write_offsets(pid: u32, data: &[u8]) -> Result<usize> {
    if family::current().is_some_and(|me| me.ids().euid != 0) {
        return Err(Errno::EPERM);
    }
    let namespace = process(pid)?.namespaces().time_for_children;
    let text = core::str::from_utf8(data).map_err(|_| Errno::EINVAL)?;
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let mut words = line.split_whitespace();
        let clock = match words.next() {
            Some("monotonic") => 1,
            Some("boottime") => 7,
            Some(number) => number.parse::<u64>().map_err(|_| Errno::EINVAL)?,
            None => return Err(Errno::EINVAL),
        };
        let seconds: i64 = words
            .next()
            .ok_or(Errno::EINVAL)?
            .parse()
            .map_err(|_| Errno::EINVAL)?;
        let nanos: i64 = words
            .next()
            .ok_or(Errno::EINVAL)?
            .parse()
            .map_err(|_| Errno::EINVAL)?;
        if !(0..1_000_000_000).contains(&nanos) {
            return Err(Errno::EINVAL);
        }
        let total = seconds
            .checked_mul(1_000_000_000)
            .and_then(|total| total.checked_add(nanos))
            .ok_or(Errno::ERANGE)?;
        // The namespace's clock may not start out negative, as on Linux.
        if (time::now().as_nanos() as i128) + i128::from(total) < 0 {
            return Err(Errno::ERANGE);
        }
        namespace.set_offset(clock, total)?;
    }
    Ok(data.len())
}

/// `/proc/<pid>/uid_map`, `gid_map` or `setgroups` written, for the
/// process's user namespace. Root (CAP_SETUID in the namespace above) may
/// map anything; anyone else only its own effective ID, once
/// `setgroups` is denied for a gid map.
fn write_user_namespace(pid: u32, file: &str, data: &[u8]) -> Result<usize> {
    let me = family::current().ok_or(Errno::EPERM)?;
    let namespace = process(pid)?.namespaces().user;
    let text = core::str::from_utf8(data).map_err(|_| Errno::EINVAL)?;
    let ids = me.ids();
    let gid = file == "gid_map";
    let own = namespace.parent.as_ref().map_or(0, |parent| {
        parent.shown_id(if gid { ids.egid } else { ids.euid }, gid)
    });
    match file {
        "setgroups" => match text.trim() {
            "allow" => namespace.set_setgroups(true)?,
            "deny" => namespace.set_setgroups(false)?,
            _ => return Err(Errno::EINVAL),
        },
        _ => namespace.write_map(gid, text, ids.euid == 0, own)?,
    }
    Ok(data.len())
}

/// The namespace `inode` stands for, if it is a `/proc/<pid>/ns/<name>`
/// link: what opening it gives, rather than following its text.
pub fn namespace_of(inode: &Arc<dyn Inode>) -> Option<Arc<crate::namespace::Namespace>> {
    let proc = inode.as_any().downcast_ref::<ProcInode>()?;
    let Node::NsLink(pid, index) = proc.node else {
        return None;
    };
    let shared = process(pid).ok()?;
    Some(shared.namespaces().links()[index].1.clone())
}

impl Inode for ProcInode {
    fn metadata(&self) -> Metadata {
        let kind = self.kind();
        Metadata {
            device: DEVICE,
            inode: self.number(),
            kind,
            permissions: match (kind, self.node) {
                (FileType::Directory, _) => 0o555,
                (FileType::Symlink, _) => 0o777,
                // Settings root may change.
                (_, Node::SysFile(_)) => 0o644,
                (_, Node::Entry(_, index))
                    if matches!(
                        PER_PROCESS[index].0,
                        "timens_offsets" | "uid_map" | "gid_map" | "setgroups"
                    ) =>
                {
                    0o644
                }
                _ => 0o444,
            },
            links: 1,
            uid: 0,
            gid: 0,
            // Made when read: the size is not known, as on Linux.
            size: 0,
            rdev: (0, 0),
            times: Times::default(),
        }
    }

    fn kind(&self) -> FileType {
        ProcInode::kind(self)
    }

    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> Result<usize> {
        // The one file that is not text.
        let binary = matches!(self.node, Node::Global(index) if GLOBALS[index] == "config.gz")
            .then(|| crate::kconfig::gzip(&crate::kconfig::text()));
        let contents = match &binary {
            Some(_) => String::new(),
            None => self.contents()?,
        };
        let bytes = binary.as_deref().unwrap_or(contents.as_bytes());
        let start = (offset as usize).min(bytes.len());
        let len = (bytes.len() - start).min(buffer.len());
        buffer[..len].copy_from_slice(&bytes[start..start + len]);
        Ok(len)
    }

    /// A setting written: it replaces the value, as a write at the start
    /// of a `/proc/sys` file does on Linux. What is not a number where a
    /// number is kept is `EINVAL`.
    fn write_at(&self, offset: u64, data: &[u8]) -> Result<usize> {
        if let Node::Entry(pid, index) = self.node {
            match PER_PROCESS[index].0 {
                "timens_offsets" => return write_offsets(pid, data),
                "uid_map" | "gid_map" | "setgroups" => {
                    return write_user_namespace(pid, PER_PROCESS[index].0, data);
                }
                _ => {}
            }
        }
        let Node::SysFile(index) = self.node else {
            return Err(Errno::EINVAL);
        };
        if offset != 0 {
            return Ok(data.len());
        }
        let text = core::str::from_utf8(data).map_err(|_| Errno::EINVAL)?;
        if SYS[index].0 == "net/ipv4" && !crate::netsysctl::valid(SYS[index].1, text) {
            return Err(Errno::EINVAL);
        }
        let numeric = SYS[index]
            .2
            .split_whitespace()
            .all(|word| word.parse::<i64>().is_ok());
        if numeric
            && !text
                .split_whitespace()
                .all(|word| word.parse::<i64>().is_ok() || word.parse::<u64>().is_ok())
        {
            return Err(Errno::EINVAL);
        }
        let mut value = String::from(text.trim_end());
        value.push('\n');
        SYS_WRITTEN.lock().insert(index, value);
        Ok(data.len())
    }

    /// Opening a setting to write it cuts it first: nothing to do.
    fn truncate(&self, _len: u64) -> Result<()> {
        match self.node {
            Node::SysFile(_) => Ok(()),
            Node::Entry(_, index)
                if matches!(
                    PER_PROCESS[index].0,
                    "timens_offsets" | "uid_map" | "gid_map" | "setgroups"
                ) =>
            {
                Ok(())
            }
            _ => Err(Errno::EINVAL),
        }
    }

    fn lookup(&self, name: &str) -> Result<Arc<dyn Inode>> {
        match self.node {
            Node::Root => {
                if name == "self" {
                    return Ok(self.at(Node::SelfLink));
                }
                if name == "sys" {
                    return Ok(self.at(Node::Sys));
                }
                if name == "sysvipc" {
                    return Ok(self.at(Node::SysvIpc));
                }
                if name == "net" {
                    return Ok(self.at(Node::Net));
                }
                if let Some(index) = GLOBALS.iter().position(|&global| global == name) {
                    return Ok(self.at(Node::Global(index)));
                }
                let pid: u32 = name.parse().map_err(|_| Errno::ENOENT)?;
                let found = process(pid)?;
                Ok(Arc::new(ProcInode {
                    vfs: self.vfs,
                    node: Node::Process(pid),
                    process: Some(Arc::downgrade(&found)),
                }))
            }
            Node::Sys => {
                let index = SYS_DIRECTORIES
                    .iter()
                    .position(|&directory| directory == name)
                    .ok_or(Errno::ENOENT)?;
                Ok(self.at(Node::SysDirectory(index)))
            }
            Node::SysDirectory(directory)
                if let Some(index) = SYS_DIRECTORIES.iter().position(|&path| {
                    path.strip_prefix(SYS_DIRECTORIES[directory])
                        .and_then(|rest| rest.strip_prefix('/'))
                        == Some(name)
                }) =>
            {
                Ok(self.at(Node::SysDirectory(index)))
            }
            Node::Net => {
                let index = NET
                    .iter()
                    .position(|&file| file == name)
                    .ok_or(Errno::ENOENT)?;
                Ok(self.at(Node::NetFile(index)))
            }
            Node::SysvIpc => {
                let index = SYSV_IPC
                    .iter()
                    .position(|&file| file == name)
                    .ok_or(Errno::ENOENT)?;
                Ok(self.at(Node::SysvIpcFile(index)))
            }
            Node::SysDirectory(directory) => {
                let index = SYS
                    .iter()
                    .position(|&(within, entry, _)| {
                        within == SYS_DIRECTORIES[directory] && entry == name
                    })
                    .ok_or(Errno::ENOENT)?;
                Ok(self.at(Node::SysFile(index)))
            }
            Node::Process(pid) => {
                let index = PER_PROCESS
                    .iter()
                    .position(|&(entry, _)| entry == name)
                    .ok_or(Errno::ENOENT)?;
                Ok(self.at(Node::Entry(pid, index)))
            }
            Node::Entry(pid, index) if PER_PROCESS[index].0 == "fdinfo" => {
                let fd: usize = name.parse().map_err(|_| Errno::ENOENT)?;
                process(pid)?
                    .inspect()
                    .and_then(|inspect| inspect.fd_info(fd))
                    .ok_or(Errno::ENOENT)?;
                Ok(self.at(Node::FdInfo(pid, fd)))
            }
            Node::Entry(pid, index) if PER_PROCESS[index].0 == "fd" => {
                let fd: usize = name.parse().map_err(|_| Errno::ENOENT)?;
                let files = process(pid)?
                    .inspect()
                    .map(|inspect| inspect.files())
                    .unwrap_or_default();
                files
                    .iter()
                    .find(|(open, _)| *open == fd)
                    .ok_or(Errno::ENOENT)?;
                Ok(self.at(Node::Fd(pid, fd)))
            }
            Node::Entry(pid, index) if PER_PROCESS[index].0 == "ns" => {
                let link = crate::namespace::LINKS
                    .iter()
                    .position(|&link| link == name)
                    .ok_or(Errno::ENOENT)?;
                process(pid)?;
                Ok(self.at(Node::NsLink(pid, link)))
            }
            Node::Entry(pid, index) if PER_PROCESS[index].0 == "task" => {
                let tid: u32 = name.parse().map_err(|_| Errno::ENOENT)?;
                process(pid)?
                    .thread_calls()
                    .iter()
                    .find(|&&(thread, _)| thread == tid)
                    .ok_or(Errno::ENOENT)?;
                Ok(self.at(Node::Thread(pid, tid)))
            }
            Node::Thread(pid, tid) if name == "stat" => Ok(self.at(Node::ThreadStat(pid, tid))),
            Node::Thread(pid, tid) if name == "comm" => Ok(self.at(Node::ThreadComm(pid, tid))),
            Node::Thread(..) => Err(Errno::ENOENT),
            _ => Err(Errno::ENOTDIR),
        }
    }

    fn read_dir(&self, index: usize) -> Result<Option<DirEntry>> {
        let mut entries: Vec<(String, u64, FileType)> = alloc::vec![
            (String::from("."), self.number(), FileType::Directory),
            (String::from(".."), 1, FileType::Directory),
        ];
        match self.node {
            Node::Sys => {
                for (index, name) in SYS_DIRECTORIES.iter().enumerate() {
                    if !name.contains('/') {
                        entries.push((String::from(*name), 21 + index as u64, FileType::Directory));
                    }
                }
            }
            Node::SysvIpc => {
                for (index, name) in SYSV_IPC.iter().enumerate() {
                    entries.push((String::from(*name), 17 + index as u64, FileType::Regular));
                }
            }
            Node::Net => {
                for (index, name) in NET.iter().enumerate() {
                    entries.push((String::from(*name), 13 + index as u64, FileType::Regular));
                }
            }
            Node::SysDirectory(directory) => {
                for (index, path) in SYS_DIRECTORIES.iter().enumerate() {
                    if let Some(name) = path
                        .strip_prefix(SYS_DIRECTORIES[directory])
                        .and_then(|rest| rest.strip_prefix('/'))
                    {
                        entries.push((String::from(name), 21 + index as u64, FileType::Directory));
                    }
                }
                for (index, (within, name, _)) in SYS.iter().enumerate() {
                    if *within == SYS_DIRECTORIES[directory] {
                        entries.push((String::from(*name), 32 + index as u64, FileType::Regular));
                    }
                }
            }
            Node::Root => {
                entries.push((String::from("self"), 2, FileType::Symlink));
                entries.push((String::from("sys"), 20, FileType::Directory));
                entries.push((String::from("sysvipc"), 16, FileType::Directory));
                entries.push((String::from("net"), 12, FileType::Directory));
                for (offset, name) in GLOBALS.iter().enumerate() {
                    entries.push((String::from(*name), 3 + offset as u64, FileType::Regular));
                }
                for process in family::processes() {
                    entries.push((
                        alloc::format!("{}", process.pid),
                        u64::from(process.pid) << 16,
                        FileType::Directory,
                    ));
                }
            }
            Node::Process(pid) => {
                for (offset, (name, kind)) in PER_PROCESS.iter().enumerate() {
                    entries.push((
                        String::from(*name),
                        u64::from(pid) << 16 | (1 + offset as u64),
                        *kind,
                    ));
                }
            }
            Node::Entry(pid, slot) if matches!(PER_PROCESS[slot].0, "fd" | "fdinfo") => {
                let info = PER_PROCESS[slot].0 == "fdinfo";
                for (fd, _) in process(pid)?
                    .inspect()
                    .map(|inspect| inspect.files())
                    .unwrap_or_default()
                {
                    entries.push((
                        alloc::format!("{fd}"),
                        u64::from(pid) << 16 | if info { 0x4000 } else { 0x8000 } | fd as u64,
                        if info {
                            FileType::Regular
                        } else {
                            FileType::Symlink
                        },
                    ));
                }
            }
            Node::Entry(pid, slot) if PER_PROCESS[slot].0 == "ns" => {
                for (index, name) in crate::namespace::LINKS.iter().enumerate() {
                    entries.push((
                        String::from(*name),
                        u64::from(pid) << 16 | 0x2000 | index as u64,
                        FileType::Symlink,
                    ));
                }
            }
            Node::Entry(pid, slot) if PER_PROCESS[slot].0 == "task" => {
                for (tid, _) in process(pid)?.thread_calls() {
                    entries.push((
                        alloc::format!("{tid}"),
                        1 << 62 | u64::from(tid) << 2,
                        FileType::Directory,
                    ));
                }
            }
            Node::Thread(_, tid) => {
                entries.push((
                    String::from("stat"),
                    1 << 62 | u64::from(tid) << 2 | 1,
                    FileType::Regular,
                ));
                entries.push((
                    String::from("comm"),
                    1 << 62 | u64::from(tid) << 2 | 2,
                    FileType::Regular,
                ));
            }
            _ => return Err(Errno::ENOTDIR),
        }
        Ok(entries
            .into_iter()
            .nth(index)
            .map(|(name, inode, kind)| DirEntry { name, inode, kind }))
    }

    fn read_link(&self) -> Result<String> {
        match self.node {
            Node::SelfLink => {
                let me = family::current().ok_or(Errno::ENOENT)?;
                Ok(alloc::format!("{}", me.pid))
            }
            Node::Entry(pid, index) => {
                let shared = process(pid)?;
                match PER_PROCESS[index].0 {
                    "cwd" => Ok(shared
                        .inspect()
                        .map(|inspect| inspect.cwd())
                        .ok_or(Errno::ENOENT)?),
                    "exe" => Ok(shared.command().path),
                    _ => Err(Errno::EINVAL),
                }
            }
            Node::NsLink(pid, index) => Ok(process(pid)?.namespaces().links()[index].1.link_text()),
            Node::Fd(pid, fd) => {
                let files = process(pid)?
                    .inspect()
                    .map(|inspect| inspect.files())
                    .unwrap_or_default();
                files
                    .into_iter()
                    .find(|(open, _)| *open == fd)
                    .map(|(_, target)| target)
                    .ok_or(Errno::ENOENT)
            }
            _ => Err(Errno::EINVAL),
        }
    }

    fn statfs(&self) -> Result<FsStats> {
        Ok(FsStats {
            kind: MAGIC,
            block_size: 4096,
            name_max: 255,
            ..FsStats::default()
        })
    }

    fn as_any(&self) -> &dyn core::any::Any {
        self
    }
}
