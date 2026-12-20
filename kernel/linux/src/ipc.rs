// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! System V IPC: shared memory segments, semaphore sets and message
//! queues.
//!
//! A segment is made (`shmget`) under a key, or privately, and named by an
//! ID; processes attach its frames to their memory (`shmat`, a shared
//! region that `fork` shares) and detach them (`shmdt`). A segment marked
//! for removal (`IPC_RMID`) goes when the last process detaches. Access is
//! checked against the segment's owner, group and mode bits as Linux's
//! `ipcperms` does; privilege (an effective user ID of 0) passes.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;

use kestrel_core::mm::vm::UFrame;
use kestrel_core::sync::SpinLock;
use kestrel_vfs::{Errno, Result};

use kestrel_sync::WaitQueue;

use crate::credentials::Ids;

pub const IPC_PRIVATE: i32 = 0;
pub const IPC_CREAT: u64 = 0o1000;
pub const IPC_EXCL: u64 = 0o2000;
pub const IPC_RMID: u64 = 0;
pub const IPC_SET: u64 = 1;
pub const IPC_STAT: u64 = 2;
pub const IPC_INFO: u64 = 3;
pub const SHM_STAT: u64 = 13;
pub const SHM_INFO: u64 = 14;
pub const SHM_STAT_ANY: u64 = 15;
pub const SHM_LOCK: u64 = 11;
pub const SHM_UNLOCK: u64 = 12;
/// In a segment's mode: `SHM_LOCK` was asked.
const SHM_LOCKED: u16 = 0o2000;
/// Callers may add this to a command to ask for the 64-bit layouts, which
/// are the only ones.
pub const IPC_64: u64 = 0x100;

/// The largest segment, the most segments, and the most pages of all:
/// Linux's defaults.
pub const SHMMAX: u64 = u64::MAX - (1 << 24);
pub const SHMMNI: usize = 4096;
pub const SHMALL: u64 = u64::MAX - (1 << 24);

const PAGE: u64 = 4096;

/// `struct ipc64_perm`'s fields.
#[derive(Clone, Copy, Debug)]
pub struct Perm {
    pub key: i32,
    pub uid: u32,
    pub gid: u32,
    pub cuid: u32,
    pub cgid: u32,
    pub mode: u16,
    pub seq: u16,
}

impl Perm {
    /// Whether `ids` may have `want` (read 4, write 2) of it.
    pub fn allows(&self, ids: &Ids, want: u16) -> bool {
        if ids.euid == 0 {
            return true;
        }
        let bits = if ids.euid == self.uid || ids.euid == self.cuid {
            self.mode >> 6
        } else if [self.gid, self.cgid]
            .iter()
            .any(|&gid| ids.egid == gid || ids.groups.contains(&gid))
        {
            self.mode >> 3
        } else {
            self.mode
        } & 7;
        bits & want == want
    }

    /// Whether `ids` may change or remove it: its owner or creator, or
    /// privilege.
    pub fn owned_by(&self, ids: &Ids) -> bool {
        ids.euid == 0 || ids.euid == self.uid || ids.euid == self.cuid
    }

    /// `struct ipc64_perm` (48 bytes).
    pub fn to_bytes(&self) -> [u8; 48] {
        let mut out = [0u8; 48];
        out[..4].copy_from_slice(&self.key.to_le_bytes());
        for (index, value) in [self.uid, self.gid, self.cuid, self.cgid]
            .iter()
            .enumerate()
        {
            out[4 + index * 4..8 + index * 4].copy_from_slice(&value.to_le_bytes());
        }
        out[20..24].copy_from_slice(&u32::from(self.mode).to_le_bytes());
        out[24..26].copy_from_slice(&self.seq.to_le_bytes());
        out
    }
}

struct Segment {
    perm: Perm,
    frames: Vec<UFrame>,
    size: u64,
    cpid: u32,
    lpid: u32,
    attached: u64,
    attach_time: u64,
    detach_time: u64,
    change_time: u64,
    /// `IPC_RMID` came: it goes with its last detach, and no new `shmget`
    /// or `shmat` finds it.
    removed: bool,
}

struct Table {
    segments: BTreeMap<i32, Segment>,
    next: i32,
}

/// `struct shmid64_ds` (112 bytes) of a segment.
fn shmid_ds(segment: &Segment) -> [u8; 112] {
    let mut out = [0u8; 112];
    out[..48].copy_from_slice(&segment.perm.to_bytes());
    let longs = [
        segment.size,
        segment.attach_time,
        segment.detach_time,
        segment.change_time,
    ];
    for (index, value) in longs.iter().enumerate() {
        out[48 + index * 8..56 + index * 8].copy_from_slice(&value.to_le_bytes());
    }
    out[80..84].copy_from_slice(&segment.cpid.to_le_bytes());
    out[84..88].copy_from_slice(&segment.lpid.to_le_bytes());
    out[88..96].copy_from_slice(&segment.attached.to_le_bytes());
    out
}

/// What `shmctl` asks of segment `id`.
pub enum Control {
    /// `IPC_STAT`, `SHM_STAT`: the `struct shmid64_ds`; with `any`
    /// (`SHM_STAT_ANY`) whatever the permissions.
    Stat {
        any: bool,
    },
    /// `IPC_SET`: owner, group and mode bits.
    Set {
        uid: u32,
        gid: u32,
        mode: u16,
    },
    Remove,
    /// `SHM_LOCK` (`lock`), `SHM_UNLOCK`: nothing is ever swapped out
    /// here; the mode says it was asked.
    Lock {
        lock: bool,
    },
}

/// What a wait for a semaphore or a message ends with besides success: a
/// signal, a timeout, or the set or queue removed under it.
fn waited<T>(
    queue: &WaitQueue,
    deadline: Option<core::time::Duration>,
    mut attempt: impl FnMut() -> Option<Result<T>>,
) -> Result<T> {
    let mut check =
        || attempt().or_else(|| crate::family::interrupted().then_some(Err(Errno::EINTR)));
    match deadline {
        None => queue.wait_until(check),
        Some(deadline) => {
            let left = deadline.saturating_sub(kestrel_core::time::now());
            queue
                .wait_until_timeout(left, &mut check)
                .unwrap_or(Err(Errno::EAGAIN))
        }
    }
}

// Semaphores.

pub const SEMMSL: usize = 32_000;
pub const SEMMNI: usize = 32_000;
pub const SEMOPM: usize = 500;
pub const SEMVMX: i32 = 32_767;
pub const SEM_UNDO: i16 = 0x1000;
pub const IPC_NOWAIT: i16 = 0o4000;

pub const GETPID: u64 = 11;
pub const GETVAL: u64 = 12;
pub const GETALL: u64 = 13;
pub const GETNCNT: u64 = 14;
pub const GETZCNT: u64 = 15;
pub const SETVAL: u64 = 16;
pub const SETALL: u64 = 17;
pub const SEM_STAT: u64 = 18;
pub const SEM_INFO: u64 = 19;

#[derive(Clone, Copy, Default)]
struct Semaphore {
    value: i32,
    /// The last process that changed it (`GETPID`).
    pid: u32,
}

struct SemSet {
    perm: Perm,
    semaphores: Vec<Semaphore>,
    op_time: u64,
    change_time: u64,
    removed: bool,
    /// Who waits for a value to grow, or to reach zero (`GETNCNT`,
    /// `GETZCNT`), by semaphore.
    waiting_more: Vec<u32>,
    waiting_zero: Vec<u32>,
    /// What `SEM_UNDO` takes back when a process ends (Linux's `semadj`),
    /// by process and then semaphore: one sum each, so the end changes
    /// every value once, however many operations made the sum.
    undo: BTreeMap<u32, Vec<i32>>,
}

/// The range of a semaphore's `SEM_UNDO` sum (Linux's `SEMAEM`).
const SEMADJ: core::ops::RangeInclusive<i32> = -SEMVMX - 1..=SEMVMX;

static SEM_CHANGED: WaitQueue = WaitQueue::new();

/// One `struct sembuf`: which semaphore, what to do, `IPC_NOWAIT` and
/// `SEM_UNDO`.
#[derive(Clone, Copy, Debug)]
pub struct SemOp {
    pub number: u16,
    pub op: i16,
    pub flags: i16,
}

/// What `semctl` asks.
pub enum SemControl {
    /// With `any` (`SEM_STAT_ANY`) whatever the permissions.
    Stat {
        any: bool,
    },
    Set {
        uid: u32,
        gid: u32,
        mode: u16,
    },
    Remove,
    GetValue(usize),
    GetPid(usize),
    GetWaitingMore(usize),
    GetWaitingZero(usize),
    GetAll,
    SetValue(usize, i32),
    SetAll(Vec<i32>),
}

/// What `semctl` answers: a number, a `struct semid64_ds`, or every value.
pub enum SemAnswer {
    Number(u64),
    Stat(Vec<u8>),
    Values(Vec<u16>),
}

/// `struct semid64_ds`, as each architecture lays it out.
fn semid_ds(set: &SemSet) -> Vec<u8> {
    #[cfg(not(target_arch = "aarch64"))]
    let (size, ctime, count) = (104, 64, 80);
    #[cfg(target_arch = "aarch64")]
    let (size, ctime, count) = (88, 56, 64);
    let mut out = alloc::vec![0u8; size];
    out[..48].copy_from_slice(&set.perm.to_bytes());
    out[48..56].copy_from_slice(&set.op_time.to_le_bytes());
    out[ctime..ctime + 8].copy_from_slice(&set.change_time.to_le_bytes());
    out[count..count + 8].copy_from_slice(&(set.semaphores.len() as u64).to_le_bytes());
    out
}

// Message queues.

pub const MSGMAX: usize = 8192;
pub const MSGMNB: usize = 16_384;
pub const MSGMNI: usize = 32_000;
pub const MSG_NOERROR: u64 = 0o10000;
pub const MSG_EXCEPT: u64 = 0o20000;
pub const MSG_COPY: u64 = 0o40000;
pub const MSG_STAT: u64 = 11;
pub const MSG_INFO: u64 = 12;

struct Queue {
    perm: Perm,
    messages: alloc::collections::VecDeque<(i64, Vec<u8>)>,
    bytes: usize,
    limit: usize,
    send_time: u64,
    receive_time: u64,
    change_time: u64,
    send_pid: u32,
    receive_pid: u32,
}

static QUEUES_CHANGED: WaitQueue = WaitQueue::new();

/// What `msgctl` asks.
pub enum MsgControl {
    /// With `any` (`MSG_STAT_ANY`) whatever the permissions.
    Stat {
        any: bool,
    },
    Set {
        uid: u32,
        gid: u32,
        mode: u16,
        limit: usize,
    },
    Remove,
}

/// The System V objects of one IPC namespace, and its POSIX message
/// queues: every namespace starts with none.
pub struct Space {
    shm: SpinLock<Table>,
    sems: SpinLock<BTreeMap<i32, SemSet>>,
    sem_next: SpinLock<i32>,
    queues: SpinLock<BTreeMap<i32, Queue>>,
    queue_next: SpinLock<i32>,
    /// POSIX message queues, by name.
    pub message_queues:
        SpinLock<BTreeMap<alloc::string::String, alloc::sync::Arc<crate::mqueue::Queue>>>,
}

impl Default for Space {
    fn default() -> Space {
        Space::new()
    }
}

impl Space {
    pub fn new() -> Space {
        Space {
            shm: SpinLock::new(Table {
                segments: BTreeMap::new(),
                next: 1,
            }),
            sems: SpinLock::new(BTreeMap::new()),
            sem_next: SpinLock::new(1),
            queues: SpinLock::new(BTreeMap::new()),
            queue_next: SpinLock::new(1),
            message_queues: SpinLock::new(BTreeMap::new()),
        }
    }

    /// `shmget`: the segment under `key`, made with `size` bytes if
    /// `IPC_CREAT` asks and there is none. `now` is the wall clock in seconds.
    pub fn shmget(
        &self,
        key: i32,
        size: u64,
        flags: u64,
        ids: &Ids,
        pid: u32,
        now: u64,
    ) -> Result<i32> {
        let mode = (flags & 0o777) as u16;
        let mut table = self.shm.lock();
        if key != IPC_PRIVATE
            && let Some((&id, segment)) = table
                .segments
                .iter()
                .find(|(_, segment)| segment.perm.key == key && !segment.removed)
        {
            if flags & IPC_CREAT != 0 && flags & IPC_EXCL != 0 {
                return Err(Errno::EEXIST);
            }
            if size > segment.size {
                return Err(Errno::EINVAL);
            }
            // What the caller asks for has to be allowed (read 4, write 2).
            let want = (mode >> 6) & 6;
            if !segment.perm.allows(ids, want) {
                return Err(Errno::EACCES);
            }
            return Ok(id);
        }
        if key != IPC_PRIVATE && flags & IPC_CREAT == 0 {
            return Err(Errno::ENOENT);
        }
        // SHM_HUGETLB: there are no huge pages (CONFIG_HUGETLBFS is not set).
        if flags & 0o4000 != 0 {
            return Err(Errno::EINVAL);
        }
        let shmmax = crate::procfs::sys_number("kernel", "shmmax").unwrap_or(SHMMAX);
        if size == 0 || size > shmmax {
            return Err(Errno::EINVAL);
        }
        let shmmni = crate::procfs::sys_number("kernel", "shmmni").map_or(SHMMNI, |n| n as usize);
        if table.segments.len() >= shmmni {
            return Err(Errno::ENOSPC);
        }
        let pages = size.div_ceil(PAGE);
        let mut frames = Vec::new();
        frames
            .try_reserve_exact(pages as usize)
            .map_err(|_| Errno::ENOMEM)?;
        for _ in 0..pages {
            frames.push(UFrame::alloc_zeroed().ok_or(Errno::ENOMEM)?);
        }
        let id = table.next;
        table.next = table.next.checked_add(1).unwrap_or(1);
        table.segments.insert(
            id,
            Segment {
                perm: Perm {
                    key,
                    uid: ids.euid,
                    gid: ids.egid,
                    cuid: ids.euid,
                    cgid: ids.egid,
                    mode,
                    seq: 0,
                },
                frames,
                size,
                cpid: pid,
                lpid: 0,
                attached: 0,
                attach_time: 0,
                detach_time: 0,
                change_time: now,
                removed: false,
            },
        );
        Ok(id)
    }

    /// `shmat`'s part here: the frames of segment `id` and its size, counted
    /// as attached once more. Reading, and writing unless `read_only`, have to
    /// be allowed.
    pub fn attach(
        &self,
        id: i32,
        read_only: bool,
        ids: &Ids,
        pid: u32,
        now: u64,
    ) -> Result<(Vec<UFrame>, u64)> {
        let mut table = self.shm.lock();
        let segment = table.segments.get_mut(&id).ok_or(Errno::EINVAL)?;
        let want = if read_only { 4 } else { 6 };
        if !segment.perm.allows(ids, want) {
            return Err(Errno::EACCES);
        }
        segment.attached += 1;
        segment.attach_time = now;
        segment.lpid = pid;
        Ok((segment.frames.clone(), segment.size))
    }

    /// A process that has segment `id` attached forked: one more attachment.
    pub fn attached_again(&self, id: i32) {
        if let Some(segment) = self.shm.lock().segments.get_mut(&id) {
            segment.attached += 1;
        }
    }

    /// One attachment of segment `id` went; a removed segment goes with its
    /// last.
    pub fn detach(&self, id: i32, pid: u32, now: u64) {
        let mut table = self.shm.lock();
        let Some(segment) = table.segments.get_mut(&id) else {
            return;
        };
        segment.attached = segment.attached.saturating_sub(1);
        segment.detach_time = now;
        segment.lpid = pid;
        if segment.removed && segment.attached == 0 {
            table.segments.remove(&id);
        }
    }

    /// `shmctl` on segment `id`: the bytes to give back for `Stat`.
    pub fn shmctl(
        &self,
        id: i32,
        control: Control,
        ids: &Ids,
        now: u64,
    ) -> Result<Option<[u8; 112]>> {
        let mut table = self.shm.lock();
        let segment = table.segments.get_mut(&id).ok_or(Errno::EINVAL)?;
        match control {
            Control::Stat { any } => {
                if !any && !segment.perm.allows(ids, 4) {
                    return Err(Errno::EACCES);
                }
                Ok(Some(shmid_ds(segment)))
            }
            Control::Set { uid, gid, mode } => {
                if !segment.perm.owned_by(ids) {
                    return Err(Errno::EPERM);
                }
                segment.perm.uid = uid;
                segment.perm.gid = gid;
                // The permission bits; SHM_LOCKED stays as it is.
                segment.perm.mode = segment.perm.mode & !0o777 | mode & 0o777;
                segment.change_time = now;
                Ok(None)
            }
            Control::Remove => {
                if !segment.perm.owned_by(ids) {
                    return Err(Errno::EPERM);
                }
                segment.removed = true;
                // Key gone: a new shmget with it makes a new segment.
                segment.perm.key = IPC_PRIVATE;
                if segment.attached == 0 {
                    table.segments.remove(&id);
                }
                Ok(None)
            }
            Control::Lock { lock } => {
                if ids.euid != 0 && !segment.perm.owned_by(ids) {
                    return Err(Errno::EPERM);
                }
                // Its pages stay in memory: with no swap, they always do; the
                // mode says so (SHM_LOCKED).
                if lock {
                    segment.perm.mode |= SHM_LOCKED;
                } else {
                    segment.perm.mode &= !SHM_LOCKED;
                }
                Ok(None)
            }
        }
    }

    /// `IPC_INFO`: `struct shminfo64` (shmmax, shmmin, shmmni, shmseg,
    /// shmall, then unused), and the highest index in use.
    pub fn shm_info_limits(&self) -> ([u8; 72], i32) {
        let mut out = [0u8; 72];
        let values = [SHMMAX, 1, SHMMNI as u64, SHMMNI as u64, SHMALL];
        for (index, value) in values.iter().enumerate() {
            out[index * 8..index * 8 + 8].copy_from_slice(&value.to_le_bytes());
        }
        (out, self.highest())
    }

    /// `SHM_INFO`: `struct shm_info` (used IDs, then pages in all, resident,
    /// swapped, and two swap counters), and the highest index in use.
    pub fn shm_info_usage(&self) -> ([u8; 48], i32) {
        let table = self.shm.lock();
        let pages: u64 = table
            .segments
            .values()
            .map(|segment| segment.frames.len() as u64)
            .sum();
        let mut out = [0u8; 48];
        out[..4].copy_from_slice(&(table.segments.len() as i32).to_le_bytes());
        out[8..16].copy_from_slice(&pages.to_le_bytes());
        out[16..24].copy_from_slice(&pages.to_le_bytes());
        drop(table);
        (out, self.highest())
    }

    /// `/proc/sysvipc/shm`: a header, then a line a segment, as Linux has
    /// them.
    pub fn shm_table(&self) -> String {
        let mut out = String::from(
            "       key      shmid perms                  size  cpid  lpid nattch   uid   gid  cuid  cgid      atime      dtime      ctime                   rss                  swap\n",
        );
        for (id, segment) in &self.shm.lock().segments {
            let perm = &segment.perm;
            let _ = writeln!(
                out,
                "{:10} {:10}  {:4o} {:21} {:5} {:5}  {:5} {:5} {:5} {:5} {:5} {:10} {:10} {:10} {:21} {:21}",
                perm.key,
                id,
                perm.mode,
                segment.size,
                segment.cpid,
                segment.lpid,
                segment.attached,
                perm.uid,
                perm.gid,
                perm.cuid,
                perm.cgid,
                segment.attach_time,
                segment.detach_time,
                segment.change_time,
                segment.frames.len() as u64 * PAGE,
                0
            );
        }
        out
    }

    /// The highest segment ID in use, or 0.
    fn highest(&self) -> i32 {
        self.shm
            .lock()
            .segments
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0)
    }

    /// `SHM_STAT`: the segment named by index, which here is its ID.
    pub fn exists(&self, id: i32) -> bool {
        self.shm.lock().segments.contains_key(&id)
    }

    /// `/proc/sysvipc/sem`: a header, then a line a set.
    pub fn sem_table(&self) -> String {
        let mut out = String::from(
            "       key      semid perms      nsems   uid   gid  cuid  cgid      otime      ctime\n",
        );
        for (id, set) in self.sems.lock().iter() {
            let perm = &set.perm;
            let _ = writeln!(
                out,
                "{:10} {:10}  {:4o} {:10} {:5} {:5} {:5} {:5} {:10} {:10}",
                perm.key,
                id,
                perm.mode,
                set.semaphores.len(),
                perm.uid,
                perm.gid,
                perm.cuid,
                perm.cgid,
                set.op_time,
                set.change_time
            );
        }
        out
    }

    /// `semget`: the set under `key`, made with `count` semaphores if
    /// `IPC_CREAT` asks and there is none.
    pub fn semget(&self, key: i32, count: u64, flags: u64, ids: &Ids, now: u64) -> Result<i32> {
        let mode = (flags & 0o777) as u16;
        let mut sets = self.sems.lock();
        if key != IPC_PRIVATE
            && let Some((&id, set)) = sets
                .iter()
                .find(|(_, set)| set.perm.key == key && !set.removed)
        {
            if flags & IPC_CREAT != 0 && flags & IPC_EXCL != 0 {
                return Err(Errno::EEXIST);
            }
            if count as usize > set.semaphores.len() {
                return Err(Errno::EINVAL);
            }
            if !set.perm.allows(ids, (mode >> 6) & 6) {
                return Err(Errno::EACCES);
            }
            return Ok(id);
        }
        if key != IPC_PRIVATE && flags & IPC_CREAT == 0 {
            return Err(Errno::ENOENT);
        }
        if count == 0 || count as usize > SEMMSL {
            return Err(Errno::EINVAL);
        }
        if sets.len() >= SEMMNI {
            return Err(Errno::ENOSPC);
        }
        let mut next = self.sem_next.lock();
        let id = *next;
        *next = next.checked_add(1).unwrap_or(1);
        drop(next);
        let count = count as usize;
        sets.insert(
            id,
            SemSet {
                perm: Perm {
                    key,
                    uid: ids.euid,
                    gid: ids.egid,
                    cuid: ids.euid,
                    cgid: ids.egid,
                    mode,
                    seq: 0,
                },
                semaphores: alloc::vec![Semaphore::default(); count],
                op_time: 0,
                change_time: now,
                removed: false,
                waiting_more: alloc::vec![0; count],
                waiting_zero: alloc::vec![0; count],
                undo: BTreeMap::new(),
            },
        );
        Ok(id)
    }

    /// `semop` and `semtimedop` by process `pid`: all of `ops` at once, or
    /// wait until they can be (unless one has `IPC_NOWAIT`: `EAGAIN`).
    /// Those with `SEM_UNDO` add to what [`undo`](Self::undo) takes back
    /// when the process ends; a sum outside Linux's range is `ERANGE`.
    pub fn semop(
        &self,
        id: i32,
        ops: &[SemOp],
        deadline: Option<core::time::Duration>,
        ids: &Ids,
        pid: u32,
        now: u64,
    ) -> Result<()> {
        if ops.is_empty() {
            return Err(Errno::EINVAL);
        }
        if ops.len() > SEMOPM {
            return Err(Errno::E2BIG);
        }
        let alters = ops.iter().any(|op| op.op != 0);
        {
            let sets = self.sems.lock();
            let set = sets.get(&id).ok_or(Errno::EINVAL)?;
            if ops
                .iter()
                .any(|op| usize::from(op.number) >= set.semaphores.len())
            {
                return Err(Errno::EFBIG);
            }
            if !set.perm.allows(ids, if alters { 2 } else { 4 }) {
                return Err(Errno::EACCES);
            }
        }
        let nowait = ops.iter().any(|op| op.flags & IPC_NOWAIT != 0);
        // Counted as waiting while it waits.
        let mut counted: Option<(usize, bool)> = None;
        let result = waited(&SEM_CHANGED, deadline, || {
            let mut sets = self.sems.lock();
            let Some(set) = sets.get_mut(&id) else {
                return Some(Err(Errno::EIDRM));
            };
            if set.removed {
                return Some(Err(Errno::EIDRM));
            }
            // Try them all on a copy; keep the copy only if every one went.
            let mut values: Vec<i32> = set.semaphores.iter().map(|s| s.value).collect();
            for op in ops {
                let value = &mut values[usize::from(op.number)];
                match op.op {
                    0 if *value != 0 => {
                        if nowait {
                            return Some(Err(Errno::EAGAIN));
                        }
                        if counted.is_none() {
                            set.waiting_zero[usize::from(op.number)] += 1;
                            counted = Some((usize::from(op.number), true));
                        }
                        return None;
                    }
                    0 => {}
                    more if more > 0 => {
                        if *value + i32::from(more) > SEMVMX {
                            return Some(Err(Errno::ERANGE));
                        }
                        *value += i32::from(more);
                    }
                    less => {
                        if *value + i32::from(less) < 0 {
                            if nowait {
                                return Some(Err(Errno::EAGAIN));
                            }
                            if counted.is_none() {
                                set.waiting_more[usize::from(op.number)] += 1;
                                counted = Some((usize::from(op.number), false));
                            }
                            return None;
                        }
                        *value += i32::from(less);
                    }
                }
            }
            let undoing = ops
                .iter()
                .filter(|op| op.flags & SEM_UNDO != 0 && op.op != 0);
            let mut adjust = None;
            for op in undoing {
                let sums = adjust.get_or_insert_with(|| {
                    set.undo
                        .get(&pid)
                        .cloned()
                        .unwrap_or_else(|| alloc::vec![0; set.semaphores.len()])
                });
                let sum = &mut sums[usize::from(op.number)];
                *sum -= i32::from(op.op);
                if !SEMADJ.contains(sum) {
                    return Some(Err(Errno::ERANGE));
                }
            }
            match adjust {
                Some(sums) if sums.iter().all(|&sum| sum == 0) => {
                    set.undo.remove(&pid);
                }
                Some(sums) => {
                    set.undo.insert(pid, sums);
                }
                None => {}
            }
            for op in ops {
                set.semaphores[usize::from(op.number)].pid = pid;
            }
            for (semaphore, value) in set.semaphores.iter_mut().zip(values) {
                semaphore.value = value;
            }
            set.op_time = now;
            Some(Ok(()))
        });
        if let Some((number, zero)) = counted
            && let Some(set) = self.sems.lock().get_mut(&id)
        {
            let list = if zero {
                &mut set.waiting_zero
            } else {
                &mut set.waiting_more
            };
            list[number] = list[number].saturating_sub(1);
        }
        result?;
        SEM_CHANGED.wake_all();
        Ok(())
    }

    /// Process `pid` ended: take back what its `SEM_UNDO` operations on set
    /// `id` changed, each value at once and as far as it allows (Linux's
    /// `exit_sem`). Nothing if the set is gone or the sums are zero.
    pub fn undo(&self, id: i32, pid: u32) {
        {
            let mut sets = self.sems.lock();
            let Some(set) = sets.get_mut(&id) else {
                return;
            };
            let Some(sums) = set.undo.remove(&pid) else {
                return;
            };
            for (semaphore, sum) in set.semaphores.iter_mut().zip(sums) {
                if sum != 0 {
                    semaphore.value = (semaphore.value + sum).clamp(0, SEMVMX);
                    semaphore.pid = pid;
                }
            }
        }
        SEM_CHANGED.wake_all();
    }

    /// `semctl` on set `id`.
    pub fn semctl(
        &self,
        id: i32,
        control: SemControl,
        ids: &Ids,
        pid: u32,
        now: u64,
    ) -> Result<SemAnswer> {
        let answer = {
            let mut sets = self.sems.lock();
            let set = sets.get_mut(&id).ok_or(Errno::EINVAL)?;
            let check = |set: &SemSet, number: usize| {
                if number < set.semaphores.len() {
                    Ok(number)
                } else {
                    Err(Errno::EINVAL)
                }
            };
            let read = |set: &SemSet| {
                if set.perm.allows(ids, 4) {
                    Ok(())
                } else {
                    Err(Errno::EACCES)
                }
            };
            match control {
                SemControl::Stat { any } => {
                    if !any {
                        read(set)?;
                    }
                    SemAnswer::Stat(semid_ds(set))
                }
                SemControl::Set { uid, gid, mode } => {
                    if !set.perm.owned_by(ids) {
                        return Err(Errno::EPERM);
                    }
                    set.perm.uid = uid;
                    set.perm.gid = gid;
                    set.perm.mode = mode & 0o777;
                    set.change_time = now;
                    SemAnswer::Number(0)
                }
                SemControl::Remove => {
                    if !set.perm.owned_by(ids) {
                        return Err(Errno::EPERM);
                    }
                    sets.remove(&id);
                    SemAnswer::Number(0)
                }
                SemControl::GetValue(number) => {
                    read(set)?;
                    SemAnswer::Number(set.semaphores[check(set, number)?].value as u64)
                }
                SemControl::GetPid(number) => {
                    read(set)?;
                    SemAnswer::Number(u64::from(set.semaphores[check(set, number)?].pid))
                }
                SemControl::GetWaitingMore(number) => {
                    read(set)?;
                    SemAnswer::Number(u64::from(set.waiting_more[check(set, number)?]))
                }
                SemControl::GetWaitingZero(number) => {
                    read(set)?;
                    SemAnswer::Number(u64::from(set.waiting_zero[check(set, number)?]))
                }
                SemControl::GetAll => {
                    read(set)?;
                    SemAnswer::Values(set.semaphores.iter().map(|s| s.value as u16).collect())
                }
                SemControl::SetValue(number, value) => {
                    if !set.perm.allows(ids, 2) {
                        return Err(Errno::EACCES);
                    }
                    let number = check(set, number)?;
                    if !(0..=SEMVMX).contains(&value) {
                        return Err(Errno::ERANGE);
                    }
                    set.semaphores[number] = Semaphore { value, pid };
                    // A value set outright owes nothing to anyone's undo.
                    for sums in set.undo.values_mut() {
                        sums[number] = 0;
                    }
                    set.undo.retain(|_, sums| sums.iter().any(|&sum| sum != 0));
                    set.change_time = now;
                    SemAnswer::Number(0)
                }
                SemControl::SetAll(values) => {
                    if !set.perm.allows(ids, 2) {
                        return Err(Errno::EACCES);
                    }
                    if values.iter().any(|value| !(0..=SEMVMX).contains(value)) {
                        return Err(Errno::ERANGE);
                    }
                    for (semaphore, value) in set.semaphores.iter_mut().zip(values) {
                        *semaphore = Semaphore { value, pid };
                    }
                    set.undo.clear();
                    set.change_time = now;
                    SemAnswer::Number(0)
                }
            }
        };
        // Waiters see changed values, or a removed set (EIDRM).
        SEM_CHANGED.wake_all();
        Ok(answer)
    }

    /// How many semaphores set `id` has.
    pub fn sem_count(&self, id: i32) -> Result<usize> {
        self.sems
            .lock()
            .get(&id)
            .map(|set| set.semaphores.len())
            .ok_or(Errno::EINVAL)
    }

    /// `IPC_INFO` and `SEM_INFO`: `struct seminfo` (ten ints), and the
    /// highest ID in use. `SEM_INFO` puts the sets in use and the semaphores
    /// where `IPC_INFO` has two limits.
    pub fn sem_info(&self, usage: bool) -> ([u8; 40], i32) {
        let sets = self.sems.lock();
        let semaphores: usize = sets.values().map(|set| set.semaphores.len()).sum();
        let all = (SEMMNI * SEMMSL).min(i32::MAX as usize) as i32;
        // struct seminfo: semmap, semmni, semmns, semmnu, semmsl, semopm,
        // semume, semusz, semvmx, semaem. SEM_INFO puts what is in use in
        // semusz (sets) and semaem (semaphores); IPC_INFO the limits there.
        let (semusz, semaem) = if usage {
            (sets.len() as i32, semaphores as i32)
        } else {
            (20, SEMVMX)
        };
        let values: [i32; 10] = [
            all,
            SEMMNI as i32,
            all,
            all,
            SEMMSL as i32,
            SEMOPM as i32,
            SEMOPM as i32,
            semusz,
            SEMVMX,
            semaem,
        ];
        let mut out = [0u8; 40];
        for (index, value) in values.iter().enumerate() {
            out[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        (out, sets.keys().next_back().copied().unwrap_or(0))
    }

    /// `msgget`.
    pub fn msgget(&self, key: i32, flags: u64, ids: &Ids, now: u64) -> Result<i32> {
        let mode = (flags & 0o777) as u16;
        let mut queues = self.queues.lock();
        if key != IPC_PRIVATE
            && let Some((&id, queue)) = queues.iter().find(|(_, queue)| queue.perm.key == key)
        {
            if flags & IPC_CREAT != 0 && flags & IPC_EXCL != 0 {
                return Err(Errno::EEXIST);
            }
            if !queue.perm.allows(ids, (mode >> 6) & 6) {
                return Err(Errno::EACCES);
            }
            return Ok(id);
        }
        if key != IPC_PRIVATE && flags & IPC_CREAT == 0 {
            return Err(Errno::ENOENT);
        }
        let msgmni = crate::procfs::sys_number("kernel", "msgmni").map_or(MSGMNI, |n| n as usize);
        if queues.len() >= msgmni {
            return Err(Errno::ENOSPC);
        }
        let mut next = self.queue_next.lock();
        let id = *next;
        *next = next.checked_add(1).unwrap_or(1);
        drop(next);
        queues.insert(
            id,
            Queue {
                perm: Perm {
                    key,
                    uid: ids.euid,
                    gid: ids.egid,
                    cuid: ids.euid,
                    cgid: ids.egid,
                    mode,
                    seq: 0,
                },
                messages: alloc::collections::VecDeque::new(),
                bytes: 0,
                limit: MSGMNB,
                send_time: 0,
                receive_time: 0,
                change_time: now,
                send_pid: 0,
                receive_pid: 0,
            },
        );
        Ok(id)
    }

    /// `msgsnd`: queue a message of type `kind`, waiting for room unless
    /// `nowait` (`EAGAIN`).
    #[allow(clippy::too_many_arguments)]
    pub fn msgsnd(
        &self,
        id: i32,
        kind: i64,
        text: Vec<u8>,
        nowait: bool,
        ids: &Ids,
        pid: u32,
        now: u64,
    ) -> Result<()> {
        if kind < 1 || text.len() > MSGMAX || !self.queues.lock().contains_key(&id) {
            return Err(Errno::EINVAL);
        }
        let mut text = Some(text);
        waited(&QUEUES_CHANGED, None, || {
            let mut queues = self.queues.lock();
            let Some(queue) = queues.get_mut(&id) else {
                return Some(Err(Errno::EIDRM));
            };
            if !queue.perm.allows(ids, 2) {
                return Some(Err(Errno::EACCES));
            }
            let len = text.as_ref().map_or(0, Vec::len);
            if queue.bytes + len > queue.limit {
                return nowait.then_some(Err(Errno::EAGAIN));
            }
            queue.bytes += len;
            queue
                .messages
                .push_back((kind, text.take().unwrap_or_default()));
            queue.send_time = now;
            queue.send_pid = pid;
            Some(Ok(()))
        })?;
        QUEUES_CHANGED.wake_all();
        Ok(())
    }

    /// `msgrcv`: take a message as `kind` picks it (0: the first; above 0:
    /// the first of that type, or with `MSG_EXCEPT` the first of another;
    /// below 0: the lowest type up to `-kind`), waiting unless `IPC_NOWAIT`
    /// (`ENOMSG`). One longer than `size` is `E2BIG`, or cut with
    /// `MSG_NOERROR`.
    #[allow(clippy::too_many_arguments)]
    pub fn msgrcv(
        &self,
        id: i32,
        size: usize,
        kind: i64,
        flags: u64,
        ids: &Ids,
        pid: u32,
        now: u64,
    ) -> Result<(i64, Vec<u8>)> {
        let nowait = flags & IPC_NOWAIT as u64 != 0;
        // No such queue is EINVAL; one removed during the wait, EIDRM.
        if !self.queues.lock().contains_key(&id) {
            return Err(Errno::EINVAL);
        }
        let taken = waited(&QUEUES_CHANGED, None, || {
            let mut queues = self.queues.lock();
            let Some(queue) = queues.get_mut(&id) else {
                return Some(Err(Errno::EIDRM));
            };
            if !queue.perm.allows(ids, 4) {
                return Some(Err(Errno::EACCES));
            }
            let at = match kind {
                0 => (!queue.messages.is_empty()).then_some(0),
                above if above > 0 => queue.messages.iter().position(|(kind, _)| {
                    if flags & MSG_EXCEPT != 0 {
                        *kind != above
                    } else {
                        *kind == above
                    }
                }),
                below => {
                    let limit = below.unsigned_abs() as i64;
                    queue
                        .messages
                        .iter()
                        .enumerate()
                        .filter(|(_, (kind, _))| *kind <= limit)
                        .min_by_key(|(index, (kind, _))| (*kind, *index))
                        .map(|(index, _)| index)
                }
            };
            let Some(at) = at else {
                return nowait.then_some(Err(Errno::ENOMSG));
            };
            if queue.messages[at].1.len() > size && flags & MSG_NOERROR == 0 {
                return Some(Err(Errno::E2BIG));
            }
            let (kind, mut text) = queue.messages.remove(at).expect("found");
            queue.bytes -= text.len();
            text.truncate(size);
            queue.receive_time = now;
            queue.receive_pid = pid;
            Some(Ok((kind, text)))
        })?;
        QUEUES_CHANGED.wake_all();
        Ok(taken)
    }

    /// `/proc/sysvipc/msg`: a header, then a line a queue.
    pub fn msg_table(&self) -> String {
        let mut out = String::from(
            "       key      msqid perms      cbytes       qnum lspid lrpid   uid   gid  cuid  cgid      stime      rtime      ctime\n",
        );
        for (id, queue) in self.queues.lock().iter() {
            let perm = &queue.perm;
            let _ = writeln!(
                out,
                "{:10} {:10}  {:4o}  {:10} {:10} {:5} {:5} {:5} {:5} {:5} {:5} {:10} {:10} {:10}",
                perm.key,
                id,
                perm.mode,
                queue.bytes,
                queue.messages.len(),
                queue.send_pid,
                queue.receive_pid,
                perm.uid,
                perm.gid,
                perm.cuid,
                perm.cgid,
                queue.send_time,
                queue.receive_time,
                queue.change_time
            );
        }
        out
    }

    /// `msgctl` on queue `id`: a `struct msqid64_ds` for `Stat`.
    pub fn msgctl(
        &self,
        id: i32,
        control: MsgControl,
        ids: &Ids,
        now: u64,
    ) -> Result<Option<[u8; 120]>> {
        let answer = {
            let mut queues = self.queues.lock();
            let queue = queues.get_mut(&id).ok_or(Errno::EINVAL)?;
            match control {
                MsgControl::Stat { any } => {
                    if !any && !queue.perm.allows(ids, 4) {
                        return Err(Errno::EACCES);
                    }
                    let mut out = [0u8; 120];
                    out[..48].copy_from_slice(&queue.perm.to_bytes());
                    let longs = [
                        queue.send_time,
                        queue.receive_time,
                        queue.change_time,
                        queue.bytes as u64,
                        queue.messages.len() as u64,
                        queue.limit as u64,
                    ];
                    for (index, value) in longs.iter().enumerate() {
                        out[48 + index * 8..56 + index * 8].copy_from_slice(&value.to_le_bytes());
                    }
                    out[96..100].copy_from_slice(&queue.send_pid.to_le_bytes());
                    out[100..104].copy_from_slice(&queue.receive_pid.to_le_bytes());
                    Some(out)
                }
                MsgControl::Set {
                    uid,
                    gid,
                    mode,
                    limit,
                } => {
                    if !queue.perm.owned_by(ids) {
                        return Err(Errno::EPERM);
                    }
                    // Past MSGMNB only with privilege.
                    if limit > MSGMNB && ids.euid != 0 {
                        return Err(Errno::EPERM);
                    }
                    queue.perm.uid = uid;
                    queue.perm.gid = gid;
                    queue.perm.mode = mode & 0o777;
                    queue.limit = limit;
                    queue.change_time = now;
                    None
                }
                MsgControl::Remove => {
                    if !queue.perm.owned_by(ids) {
                        return Err(Errno::EPERM);
                    }
                    queues.remove(&id);
                    None
                }
            }
        };
        QUEUES_CHANGED.wake_all();
        Ok(answer)
    }

    /// `IPC_INFO` and `MSG_INFO`: `struct msginfo` (eight ints), and the
    /// highest ID in use. `MSG_INFO` puts queues, messages and bytes in use
    /// where `IPC_INFO` has limits.
    pub fn msg_info(&self, usage: bool) -> ([u8; 32], i32) {
        let queues = self.queues.lock();
        let messages: usize = queues.values().map(|queue| queue.messages.len()).sum();
        let bytes: usize = queues.values().map(|queue| queue.bytes).sum();
        // msgpool, msgmap, msgmax, msgmnb, msgmni, msgssz, msgtql, msgseg.
        let values: [i32; 8] = [
            if usage {
                queues.len() as i32
            } else {
                (MSGMNI * MSGMNB / 1024) as i32
            },
            if usage {
                messages as i32
            } else {
                MSGMNB as i32
            },
            MSGMAX as i32,
            MSGMNB as i32,
            MSGMNI as i32,
            16,
            if usage { bytes as i32 } else { MSGMNB as i32 },
            0xFFFF,
        ];
        let mut out = [0u8; 32];
        for (index, value) in values.iter().enumerate() {
            out[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
        }
        (out, queues.keys().next_back().copied().unwrap_or(0))
    }
}
