// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! System V IPC: shared memory segments.
//!
//! A segment is made (`shmget`) under a key, or privately, and named by an
//! ID; processes attach its frames to their memory (`shmat`, a shared
//! region that `fork` shares) and detach them (`shmdt`). A segment marked
//! for removal (`IPC_RMID`) goes when the last process detaches. Access is
//! checked against the segment's owner, group and mode bits as Linux's
//! `ipcperms` does; privilege (an effective user ID of 0) passes.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use kestrel_core::mm::vm::UFrame;
use kestrel_core::sync::SpinLock;
use kestrel_vfs::{Errno, Result};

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

static SHM: SpinLock<Table> = SpinLock::new(Table {
    segments: BTreeMap::new(),
    next: 1,
});

/// `shmget`: the segment under `key`, made with `size` bytes if
/// `IPC_CREAT` asks and there is none. `now` is the wall clock in seconds.
pub fn shmget(key: i32, size: u64, flags: u64, ids: &Ids, pid: u32, now: u64) -> Result<i32> {
    let mode = (flags & 0o777) as u16;
    let mut table = SHM.lock();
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
    if size == 0 || size > SHMMAX {
        return Err(Errno::EINVAL);
    }
    if table.segments.len() >= SHMMNI {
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
    id: i32,
    read_only: bool,
    ids: &Ids,
    pid: u32,
    now: u64,
) -> Result<(Vec<UFrame>, u64)> {
    let mut table = SHM.lock();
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
pub fn attached_again(id: i32) {
    if let Some(segment) = SHM.lock().segments.get_mut(&id) {
        segment.attached += 1;
    }
}

/// One attachment of segment `id` went; a removed segment goes with its
/// last.
pub fn detach(id: i32, pid: u32, now: u64) {
    let mut table = SHM.lock();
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
    /// `IPC_STAT`, `SHM_STAT`: the `struct shmid64_ds`.
    Stat,
    /// `IPC_SET`: owner, group and mode bits.
    Set {
        uid: u32,
        gid: u32,
        mode: u16,
    },
    Remove,
    /// `SHM_LOCK`, `SHM_UNLOCK`: nothing is ever swapped out here.
    Lock,
}

/// `shmctl` on segment `id`: the bytes to give back for `Stat`.
pub fn shmctl(id: i32, control: Control, ids: &Ids, now: u64) -> Result<Option<[u8; 112]>> {
    let mut table = SHM.lock();
    let segment = table.segments.get_mut(&id).ok_or(Errno::EINVAL)?;
    match control {
        Control::Stat => {
            if !segment.perm.allows(ids, 4) {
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
            segment.perm.mode = mode & 0o777;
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
        Control::Lock => {
            if ids.euid != 0 && !segment.perm.owned_by(ids) {
                return Err(Errno::EPERM);
            }
            Ok(None)
        }
    }
}

/// `IPC_INFO`: `struct shminfo64` (shmmax, shmmin, shmmni, shmseg,
/// shmall, then unused), and the highest index in use.
pub fn shm_info_limits() -> ([u8; 72], i32) {
    let mut out = [0u8; 72];
    let values = [SHMMAX, 1, SHMMNI as u64, SHMMNI as u64, SHMALL];
    for (index, value) in values.iter().enumerate() {
        out[index * 8..index * 8 + 8].copy_from_slice(&value.to_le_bytes());
    }
    (out, highest())
}

/// `SHM_INFO`: `struct shm_info` (used IDs, then pages in all, resident,
/// swapped, and two swap counters), and the highest index in use.
pub fn shm_info_usage() -> ([u8; 48], i32) {
    let table = SHM.lock();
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
    (out, highest())
}

/// The highest segment ID in use, or 0.
fn highest() -> i32 {
    SHM.lock().segments.keys().next_back().copied().unwrap_or(0)
}

/// `SHM_STAT`: the segment named by index, which here is its ID.
pub fn exists(id: i32) -> bool {
    SHM.lock().segments.contains_key(&id)
}
