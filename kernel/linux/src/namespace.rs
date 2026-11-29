// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Namespaces: which instance of a shared thing a process sees.
//!
//! Every process has a [`Set`], one namespace of each [`Kind`], inherited
//! by its children (the PID and time namespaces through their "for
//! children" members, as on Linux), changed by `unshare`, `clone`'s
//! `CLONE_NEW*` flags and `setns`. `/proc/<pid>/ns/<name>` shows them as
//! links (`uts:[4026531838]`); opening one gives an [`NsFile`], which
//! `setns` takes and the `NS_GET_*` `ioctl`s ask about.
//!
//! A kind is offered (`unshare` and `clone` accept it) only once a new
//! namespace of it really separates something; [`Kind::separates`] says
//! which. Saying yes to a namespace that still shares everything would
//! mislead the program.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use core::sync::atomic::{AtomicU64, Ordering};

use kestrel_core::sync::{Once, SpinLock};
use kestrel_vfs::{Errno, FileType, Metadata, Result, Vfs};

use crate::file::File;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Cgroup,
    Ipc,
    Mount,
    Net,
    Pid,
    Time,
    User,
    Uts,
}

impl Kind {
    pub const ALL: [Kind; 8] = [
        Kind::Cgroup,
        Kind::Ipc,
        Kind::Mount,
        Kind::Net,
        Kind::Pid,
        Kind::Time,
        Kind::User,
        Kind::Uts,
    ];

    /// Its name in `/proc/<pid>/ns`.
    pub fn name(self) -> &'static str {
        match self {
            Kind::Cgroup => "cgroup",
            Kind::Ipc => "ipc",
            Kind::Mount => "mnt",
            Kind::Net => "net",
            Kind::Pid => "pid",
            Kind::Time => "time",
            Kind::User => "user",
            Kind::Uts => "uts",
        }
    }

    /// Its `CLONE_NEW*` flag, which is also its type for `setns` and
    /// `NS_GET_NSTYPE`.
    pub fn flag(self) -> u64 {
        match self {
            Kind::Time => 0x80,
            Kind::Mount => 0x2_0000,
            Kind::Cgroup => 0x200_0000,
            Kind::Uts => 0x400_0000,
            Kind::Ipc => 0x800_0000,
            Kind::User => 0x1000_0000,
            Kind::Pid => 0x2000_0000,
            Kind::Net => 0x4000_0000,
        }
    }

    pub fn from_flag(flag: u64) -> Option<Kind> {
        Kind::ALL.into_iter().find(|kind| kind.flag() == flag)
    }

    /// Whether a new namespace of this kind separates something here, so
    /// that `unshare` and `clone` may make one: UTS (the names), IPC (the
    /// System V objects and POSIX message queues, which start empty), mount
    /// (a copy of the mounts, private: no propagation), PID (process and
    /// thread IDs of their own, from 1), user (how user and group IDs look,
    /// through maps; it grants no privilege), network (a stack of its own,
    /// loopback down at first), time
    /// (offsets of the boot-based clocks), and cgroup, which hides nothing because Kestrel has no control groups
    /// to hide.
    pub fn separates(self) -> bool {
        matches!(
            self,
            Kind::Uts
                | Kind::Cgroup
                | Kind::Ipc
                | Kind::Time
                | Kind::Mount
                | Kind::Pid
                | Kind::User
                | Kind::Net
        )
    }

    /// The number Linux gives the first namespace of the kind.
    fn initial_number(self) -> u64 {
        match self {
            Kind::Time => 4026531834,
            Kind::Cgroup => 4026531835,
            Kind::Pid => 4026531836,
            Kind::User => 4026531837,
            Kind::Uts => 4026531838,
            Kind::Ipc => 4026531839,
            Kind::Net => 4026531840,
            Kind::Mount => 4026531841,
        }
    }
}

/// All the `CLONE_NEW*` flags.
pub fn all_flags() -> u64 {
    Kind::ALL.iter().fold(0, |flags, kind| flags | kind.flag())
}

/// The host and domain names; `None`: never set ("kestrel", "(none)").
#[derive(Clone, Default)]
pub struct Names {
    pub host: Option<String>,
    pub domain: Option<String>,
}

/// What a namespace keeps apart, by kind.
/// A time namespace's clocks: how far its `CLOCK_MONOTONIC` and
/// `CLOCK_BOOTTIME` (and their variants) are ahead of the kernel's, in
/// nanoseconds, and whether a process has entered it, after which they
/// are fixed.
#[derive(Clone, Copy, Default)]
pub struct Offsets {
    pub monotonic: i64,
    pub boottime: i64,
    entered: bool,
}

/// A mount namespace's tree: the one the kernel booted with, or a copy
/// with mounts of its own ([`Vfs::copy`]).
#[derive(Clone)]
pub enum VfsRef {
    Static(&'static Vfs),
    Shared(Arc<Vfs>),
}

impl core::ops::Deref for VfsRef {
    type Target = Vfs;

    fn deref(&self) -> &Vfs {
        match self {
            VfsRef::Static(vfs) => vfs,
            VfsRef::Shared(vfs) => vfs,
        }
    }
}

/// The tree the first mount namespace is, as the first process started
/// was given it.
static INITIAL_VFS: Once<&'static Vfs> = Once::new();

/// The tree the kernel booted with, where devices publish themselves
/// (`/sys`, `/proc` are the same file systems in every mount namespace).
pub fn initial_vfs() -> &'static Vfs {
    INITIAL_VFS
        .get()
        .expect("a process started before its tree is asked for")
}

/// Note the tree processes start in; whether it is the first one's (a
/// process started on another gets a mount namespace of its own).
pub fn started_in(vfs: &'static Vfs) -> bool {
    core::ptr::eq(*INITIAL_VFS.call_once(|| vfs), vfs)
}

/// A PID namespace's numbers: the process and thread IDs it shows, for
/// the kernel's (global) ones, and the next to give out. The first PID
/// namespace has none: its numbers are the kernel's.
#[derive(Default)]
struct Pids {
    to_global: BTreeMap<u32, u32>,
    to_local: BTreeMap<u32, u32>,
    next: u32,
}

/// A user namespace's uid or gid map: ranges of IDs inside, the IDs of
/// the parent namespace they are, and how many.
#[derive(Clone, Default)]
pub struct IdMap(alloc::vec::Vec<(u32, u32, u32)>);

impl IdMap {
    fn outside(&self, inside: u32) -> Option<u32> {
        self.0.iter().find_map(|&(first, outside, count)| {
            (inside.wrapping_sub(first) < count).then(|| outside + (inside - first))
        })
    }

    fn inside(&self, outside: u32) -> Option<u32> {
        self.0.iter().find_map(|&(first, start, count)| {
            (outside.wrapping_sub(start) < count).then(|| first + (outside - start))
        })
    }

    /// Lines of `inside outside count`, as `/proc/<pid>/uid_map` takes
    /// them: at most 340, none empty, none overlapping inside or out.
    fn parse(text: &str) -> Result<IdMap> {
        let mut ranges = alloc::vec::Vec::new();
        for line in text.lines().filter(|line| !line.trim().is_empty()) {
            let numbers: alloc::vec::Vec<u32> = line
                .split_whitespace()
                .map(|word| word.parse().map_err(|_| Errno::EINVAL))
                .collect::<Result<_>>()?;
            let [inside, outside, count] = numbers[..] else {
                return Err(Errno::EINVAL);
            };
            if count == 0
                || inside.checked_add(count - 1).is_none()
                || outside.checked_add(count - 1).is_none()
            {
                return Err(Errno::EINVAL);
            }
            ranges.push((inside, outside, count));
        }
        let overlap = |a: (u32, u32), b: (u32, u32)| {
            u64::from(a.0) < u64::from(b.0) + u64::from(b.1)
                && u64::from(b.0) < u64::from(a.0) + u64::from(a.1)
        };
        for (index, &(i1, o1, c1)) in ranges.iter().enumerate() {
            for &(i2, o2, c2) in &ranges[index + 1..] {
                if overlap((i1, c1), (i2, c2)) || overlap((o1, c1), (o2, c2)) {
                    return Err(Errno::EINVAL);
                }
            }
        }
        if ranges.is_empty() || ranges.len() > 340 {
            return Err(Errno::EINVAL);
        }
        Ok(IdMap(ranges))
    }
}

/// A user namespace's maps, each written once, and whether `setgroups`
/// is allowed in it.
struct Maps {
    uid: Option<IdMap>,
    gid: Option<IdMap>,
    setgroups: bool,
}

/// The ID Linux shows for one a namespace has no number for.
pub const OVERFLOW_ID: u32 = 65534;

enum Data {
    Nothing,
    /// A network namespace's stack.
    Net(Arc<kestrel_net::Stack>),
    /// `None`: the first user namespace, whose IDs are the kernel's.
    User(Option<SpinLock<Maps>>),
    /// `None`: the first PID namespace, whose numbers are the kernel's.
    Pid(Option<SpinLock<Pids>>),
    /// `None`: the first tree.
    Mount(Option<VfsRef>),
    Uts(SpinLock<Names>),
    Ipc(Arc<crate::ipc::Space>),
    Time(SpinLock<Offsets>),
}

pub struct Namespace {
    pub kind: Kind,
    /// Its inode number in `/proc/<pid>/ns`, unique among namespaces.
    pub number: u64,
    /// For the nested kinds (PID and user namespaces): the one it was made
    /// in; `None` for the first.
    pub parent: Option<Arc<Namespace>>,
    /// The user namespace that owns it; `None` for the first user
    /// namespace and for the others while user namespaces are not made.
    pub owner: Option<Arc<Namespace>>,
    /// The effective user that made it (`NS_GET_OWNER_UID` of a user
    /// namespace).
    pub creator: u32,
    data: Data,
}

/// Every namespace alive, by number, for `/proc` and `setns`.
static REGISTRY: SpinLock<BTreeMap<u64, Weak<Namespace>>> = SpinLock::new(BTreeMap::new());
/// Numbers for namespaces after the first of each kind.
static NUMBERS: AtomicU64 = AtomicU64::new(4026532096);

impl Namespace {
    fn make(
        kind: Kind,
        number: u64,
        parent: Option<Arc<Namespace>>,
        owner: Option<Arc<Namespace>>,
        creator: u32,
        data: Data,
    ) -> Arc<Namespace> {
        let namespace = Arc::new(Namespace {
            kind,
            number,
            parent,
            owner,
            creator,
            data,
        });
        let mut registry = REGISTRY.lock();
        registry.retain(|_, weak| weak.strong_count() > 0);
        registry.insert(number, Arc::downgrade(&namespace));
        namespace
    }

    /// A new namespace of `from`'s kind, made by user `creator`, starting
    /// as a copy of `from` where a copy is what Linux gives (the names of
    /// a UTS namespace).
    pub fn new_from(
        from: &Arc<Namespace>,
        creator: u32,
        owner: Option<Arc<Namespace>>,
    ) -> Arc<Namespace> {
        let data = match &from.data {
            Data::Uts(names) => Data::Uts(SpinLock::new(names.lock().clone())),
            // A new IPC namespace starts with no objects.
            Data::Ipc(_) => Data::Ipc(Arc::new(crate::ipc::Space::new())),
            // A new network namespace has a stack of its own, loopback down.
            Data::Net(_) => Data::Net(crate::socket::new_stack()),
            // A new user namespace maps nothing until its maps are written.
            Data::User(_) => Data::User(Some(SpinLock::new(Maps {
                uid: None,
                gid: None,
                setgroups: true,
            }))),
            // A new PID namespace starts numbering at 1.
            Data::Pid(_) => Data::Pid(Some(SpinLock::new(Pids {
                next: 1,
                ..Pids::default()
            }))),
            // A new mount namespace starts with a copy of the mounts.
            Data::Mount(_) => Data::Mount(Some(VfsRef::Shared(Arc::new(from.vfs().copy())))),
            // A new time namespace starts with its parent's offsets, which
            // can change until a process enters it.
            Data::Time(offsets) => Data::Time(SpinLock::new(Offsets {
                entered: false,
                ..*offsets.lock()
            })),
            Data::Nothing => Data::Nothing,
        };
        let parent = matches!(from.kind, Kind::Pid | Kind::User).then(|| from.clone());
        Namespace::make(
            from.kind,
            NUMBERS.fetch_add(1, Ordering::Relaxed),
            parent,
            owner.or_else(|| from.owner.clone()),
            creator,
            data,
        )
    }

    /// The kernel's user (`gid` false) or group ID as this user namespace
    /// shows it: through every map from the first namespace down, or
    /// [`OVERFLOW_ID`] where one has none for it.
    pub fn shown_id(&self, global: u32, gid: bool) -> u32 {
        self.inside_id(global, gid).unwrap_or(OVERFLOW_ID)
    }

    fn inside_id(&self, global: u32, gid: bool) -> Option<u32> {
        let Data::User(Some(maps)) = &self.data else {
            return Some(global);
        };
        let above = self.parent.as_ref()?.inside_id(global, gid)?;
        let maps = maps.lock();
        let map = if gid { &maps.gid } else { &maps.uid };
        map.as_ref()?.inside(above)
    }

    /// The kernel's ID for what this user namespace calls `inside`; `None`
    /// where it maps none.
    pub fn global_id(&self, inside: u32, gid: bool) -> Option<u32> {
        let Data::User(Some(maps)) = &self.data else {
            return Some(inside);
        };
        let above = {
            let maps = maps.lock();
            let map = if gid { &maps.gid } else { &maps.uid };
            map.as_ref()?.outside(inside)?
        };
        self.parent.as_ref()?.global_id(above, gid)
    }

    /// A user namespace's map, as `/proc/<pid>/uid_map` shows it.
    pub fn map_text(&self, gid: bool) -> String {
        let ranges = match &self.data {
            Data::User(Some(maps)) => {
                let maps = maps.lock();
                let map = if gid { &maps.gid } else { &maps.uid };
                map.clone().unwrap_or_default().0
            }
            _ => alloc::vec![(0, 0, u32::MAX)],
        };
        let mut out = String::new();
        for (inside, outside, count) in ranges {
            out.push_str(&alloc::format!("{inside:>10} {outside:>10} {count:>10}\n"));
        }
        out
    }

    /// Write a user namespace's uid or gid map, once (`EPERM` after). A
    /// writer without privilege (`privileged` false) may only map its own
    /// effective ID `own`, one of it, and a gid only once `setgroups` is
    /// denied.
    pub fn write_map(&self, gid: bool, text: &str, privileged: bool, own: u32) -> Result<()> {
        let Data::User(Some(maps)) = &self.data else {
            return Err(Errno::EPERM);
        };
        let map = IdMap::parse(text)?;
        let mut maps = maps.lock();
        if !privileged
            && (map.0.len() != 1 || map.0[0].1 != own || map.0[0].2 != 1 || (gid && maps.setgroups))
        {
            return Err(Errno::EPERM);
        }
        let slot = if gid { &mut maps.gid } else { &mut maps.uid };
        if slot.is_some() {
            return Err(Errno::EPERM);
        }
        *slot = Some(map);
        Ok(())
    }

    /// Whether `setgroups` may be called in this user namespace (and above).
    pub fn setgroups_allowed(&self) -> bool {
        let here = match &self.data {
            Data::User(Some(maps)) => maps.lock().setgroups,
            _ => true,
        };
        here && self
            .parent
            .as_ref()
            .is_none_or(|parent| parent.setgroups_allowed())
    }

    /// What `/proc/<pid>/setgroups` shows.
    pub fn setgroups_text(&self) -> &'static str {
        if self.setgroups_allowed() {
            "allow\n"
        } else {
            "deny\n"
        }
    }

    /// `/proc/<pid>/setgroups` written: only before the gid map is.
    pub fn set_setgroups(&self, allow: bool) -> Result<()> {
        let Data::User(Some(maps)) = &self.data else {
            return Err(Errno::EPERM);
        };
        let mut maps = maps.lock();
        if maps.gid.is_some() {
            return Err(Errno::EPERM);
        }
        maps.setgroups = allow;
        Ok(())
    }

    /// Whether `inner` is this namespace or nested in it.
    pub fn contains(&self, inner: &Namespace) -> bool {
        let mut at = Some(inner);
        while let Some(namespace) = at {
            if core::ptr::eq(namespace, self) {
                return true;
            }
            at = namespace.parent.as_deref();
        }
        false
    }

    /// How deep it is nested: 0 for the first.
    pub fn level(&self) -> usize {
        let mut level = 0;
        let mut at = self.parent.as_ref();
        while let Some(parent) = at {
            level += 1;
            at = parent.parent.as_ref();
        }
        level
    }

    /// The host and domain names, of a UTS namespace.
    pub fn names(&self) -> Names {
        match &self.data {
            Data::Uts(names) => names.lock().clone(),
            _ => Names::default(),
        }
    }

    pub fn set_names(&self, change: impl FnOnce(&mut Names)) {
        if let Data::Uts(names) = &self.data {
            change(&mut names.lock());
        }
    }

    /// The System V objects and message queues, of an IPC namespace.
    pub fn ipc_space(&self) -> Arc<crate::ipc::Space> {
        match &self.data {
            Data::Ipc(space) => space.clone(),
            _ => unreachable!("only an IPC namespace has IPC objects"),
        }
    }

    /// A mount namespace for a process started on `vfs`, which is not
    /// the first tree.
    pub fn new_mount(vfs: &'static Vfs) -> Arc<Namespace> {
        Namespace::make(
            Kind::Mount,
            NUMBERS.fetch_add(1, Ordering::Relaxed),
            None,
            None,
            0,
            Data::Mount(Some(VfsRef::Static(vfs))),
        )
    }

    /// The number the kernel's process or thread ID `global` has in this
    /// PID namespace; `None` if the process is not in it or below it.
    pub fn local_pid(&self, global: u32) -> Option<u32> {
        match &self.data {
            Data::Pid(None) => Some(global),
            Data::Pid(Some(pids)) => pids.lock().to_local.get(&global).copied(),
            _ => None,
        }
    }

    /// The kernel's ID for what this PID namespace calls `local`.
    pub fn global_pid(&self, local: u32) -> Option<u32> {
        match &self.data {
            Data::Pid(None) => Some(local),
            Data::Pid(Some(pids)) => pids.lock().to_global.get(&local).copied(),
            _ => None,
        }
    }

    /// A process or thread with the kernel's ID `global` is made in this
    /// PID namespace: it gets a number here and in every namespace above.
    /// Numbers are not taken back: the kernel's are never reused either.
    pub fn add_pid(&self, global: u32) {
        let mut at = Some(self);
        while let Some(namespace) = at {
            if let Data::Pid(Some(pids)) = &namespace.data {
                let mut pids = pids.lock();
                let local = pids.next;
                pids.next += 1;
                pids.to_global.insert(local, global);
                pids.to_local.insert(global, local);
            }
            at = namespace.parent.as_deref();
        }
    }

    /// The network stack, of a network namespace.
    pub fn stack(&self) -> Arc<kestrel_net::Stack> {
        match &self.data {
            Data::Net(stack) => stack.clone(),
            _ => unreachable!("only a network namespace has a stack"),
        }
    }

    /// The tree, of a mount namespace.
    pub fn vfs(&self) -> VfsRef {
        match &self.data {
            Data::Mount(Some(vfs)) => vfs.clone(),
            Data::Mount(None) => VfsRef::Static(
                INITIAL_VFS
                    .get()
                    .expect("a process started before its mount namespace is used"),
            ),
            _ => unreachable!("only a mount namespace has a tree"),
        }
    }

    /// The clock offsets, of a time namespace (zero for any other).
    pub fn offsets(&self) -> Offsets {
        match &self.data {
            Data::Time(offsets) => *offsets.lock(),
            _ => Offsets::default(),
        }
    }

    /// A process enters the time namespace: its offsets are fixed.
    pub fn enter_time(&self) {
        if let Data::Time(offsets) = &self.data {
            offsets.lock().entered = true;
        }
    }

    /// Set the offset of `clock` (`CLOCK_MONOTONIC` 1 or `CLOCK_BOOTTIME`
    /// 7) to `nanos`: `EACCES` once a process has entered the namespace,
    /// `EINVAL` for another clock.
    pub fn set_offset(&self, clock: u64, nanos: i64) -> Result<()> {
        let Data::Time(offsets) = &self.data else {
            return Err(Errno::EINVAL);
        };
        let mut offsets = offsets.lock();
        if offsets.entered {
            return Err(Errno::EACCES);
        }
        match clock {
            1 => offsets.monotonic = nanos,
            7 => offsets.boottime = nanos,
            _ => return Err(Errno::EINVAL),
        }
        Ok(())
    }

    /// How `/proc/<pid>/ns/<name>` shows it.
    pub fn link_text(&self) -> String {
        alloc::format!("{}:[{}]", self.kind.name(), self.number)
    }
}

/// A process's namespaces.
#[derive(Clone)]
pub struct Set {
    pub cgroup: Arc<Namespace>,
    pub ipc: Arc<Namespace>,
    pub mount: Arc<Namespace>,
    pub net: Arc<Namespace>,
    pub pid: Arc<Namespace>,
    /// Where its children go (`unshare(CLONE_NEWPID)` changes only this).
    pub pid_for_children: Arc<Namespace>,
    pub time: Arc<Namespace>,
    pub time_for_children: Arc<Namespace>,
    pub user: Arc<Namespace>,
    pub uts: Arc<Namespace>,
}

impl Set {
    /// The namespaces of the first process, and of every one that never
    /// asked for others.
    pub fn initial() -> Set {
        static INITIAL: Once<Set> = Once::new();
        INITIAL
            .call_once(|| {
                let make = |kind: Kind| {
                    let data = match kind {
                        Kind::Uts => Data::Uts(SpinLock::new(Names::default())),
                        Kind::Ipc => Data::Ipc(Arc::new(crate::ipc::Space::new())),
                        Kind::Mount => Data::Mount(None),
                        Kind::Pid => Data::Pid(None),
                        Kind::User => Data::User(None),
                        Kind::Net => Data::Net(crate::socket::stack().clone()),
                        Kind::Time => Data::Time(SpinLock::new(Offsets {
                            entered: true,
                            ..Offsets::default()
                        })),
                        _ => Data::Nothing,
                    };
                    Namespace::make(kind, kind.initial_number(), None, None, 0, data)
                };
                let pid = make(Kind::Pid);
                let time = make(Kind::Time);
                Set {
                    cgroup: make(Kind::Cgroup),
                    ipc: make(Kind::Ipc),
                    mount: make(Kind::Mount),
                    net: make(Kind::Net),
                    pid_for_children: pid.clone(),
                    pid,
                    time_for_children: time.clone(),
                    time,
                    user: make(Kind::User),
                    uts: make(Kind::Uts),
                }
            })
            .clone()
    }

    /// The namespace of `kind` the process is in.
    pub fn get(&self, kind: Kind) -> &Arc<Namespace> {
        match kind {
            Kind::Cgroup => &self.cgroup,
            Kind::Ipc => &self.ipc,
            Kind::Mount => &self.mount,
            Kind::Net => &self.net,
            Kind::Pid => &self.pid,
            Kind::Time => &self.time,
            Kind::User => &self.user,
            Kind::Uts => &self.uts,
        }
    }

    /// Put the process into `namespace`. For the PID and time kinds that
    /// is where its children go; it stays where it is, as on Linux.
    pub fn enter(&mut self, namespace: Arc<Namespace>) {
        match namespace.kind {
            Kind::Cgroup => self.cgroup = namespace,
            Kind::Ipc => self.ipc = namespace,
            Kind::Mount => self.mount = namespace,
            Kind::Net => self.net = namespace,
            Kind::Pid => self.pid_for_children = namespace,
            Kind::Time => self.time_for_children = namespace,
            Kind::User => self.user = namespace,
            Kind::Uts => self.uts = namespace,
        }
    }

    /// Join `namespace` with `setns`: like [`Set::enter`], but a time
    /// namespace applies to the caller itself at once, as on Linux.
    pub fn join(&mut self, namespace: Arc<Namespace>) {
        if namespace.kind == Kind::Time {
            namespace.enter_time();
            self.time = namespace.clone();
        }
        self.enter(namespace);
    }

    /// What a child starts with: this, in the "for children" PID and time
    /// namespaces (whose offsets are then fixed).
    pub fn for_child(&self) -> Set {
        self.time_for_children.enter_time();
        Set {
            pid: self.pid_for_children.clone(),
            time: self.time_for_children.clone(),
            ..self.clone()
        }
    }

    /// `unshare` or `clone` with `flags`: new namespaces of the kinds
    /// asked for, made by user `creator`. `EINVAL` for a kind that cannot
    /// be kept apart yet (see [`Kind::separates`]).
    pub fn unshare(&mut self, flags: u64, creator: u32) -> Result<()> {
        let kinds = Kind::ALL
            .into_iter()
            .filter(|kind| flags & kind.flag() != 0);
        if kinds.clone().any(|kind| !kind.separates()) {
            return Err(Errno::EINVAL);
        }
        // A new user namespace first: the others made with it are its.
        let user = (flags & Kind::User.flag() != 0)
            .then(|| Namespace::new_from(&self.user, creator, None));
        if let Some(user) = &user {
            self.user = user.clone();
        }
        for kind in kinds.filter(|&kind| kind != Kind::User) {
            let from = match kind {
                Kind::Pid => self.pid_for_children.clone(),
                Kind::Time => self.time_for_children.clone(),
                _ => self.get(kind).clone(),
            };
            self.enter(Namespace::new_from(&from, creator, user.clone()));
        }
        Ok(())
    }

    /// The links of `/proc/<pid>/ns`, in order: name and namespace.
    pub fn links(&self) -> [(&'static str, &Arc<Namespace>); 10] {
        [
            ("cgroup", &self.cgroup),
            ("ipc", &self.ipc),
            ("mnt", &self.mount),
            ("net", &self.net),
            ("pid", &self.pid),
            ("pid_for_children", &self.pid_for_children),
            ("time", &self.time),
            ("time_for_children", &self.time_for_children),
            ("user", &self.user),
            ("uts", &self.uts),
        ]
    }
}

/// `info` as a process in PID namespace `namespace` receives it: the
/// sender's (or child's) number there, 0 for one outside. Only the codes
/// whose `si_pid` is a process carry one (a POSIX timer's holds its ID).
pub fn info_seen_in(mut info: crate::signal::SigInfo, set: &Set) -> crate::signal::SigInfo {
    let namespace = &set.pid;
    use crate::signal::{SI_QUEUE, SI_TKILL, SI_USER, SIGCHLD};
    const SI_MESGQ: i32 = -3;
    let carries =
        matches!(info.code, SI_USER | SI_QUEUE | SI_TKILL | SI_MESGQ) || info.number == SIGCHLD;
    if carries && info.pid != 0 {
        info.pid = namespace.local_pid(info.pid).unwrap_or(0);
    }
    if carries {
        info.uid = set.user.shown_id(info.uid, false);
    }
    info
}

/// The names of the links in `/proc/<pid>/ns`, as [`Set::links`] orders
/// them.
pub const LINKS: [&str; 10] = [
    "cgroup",
    "ipc",
    "mnt",
    "net",
    "pid",
    "pid_for_children",
    "time",
    "time_for_children",
    "user",
    "uts",
];

/// The device number of the namespace file system (`nsfs`).
pub const DEVICE: u64 = 4;

/// An open namespace: what opening `/proc/<pid>/ns/<name>` gives.
pub struct NsFile(pub Arc<Namespace>);

/// The `ioctl`s on a namespace file.
pub const NS_GET_USERNS: u32 = 0xb701;
pub const NS_GET_PARENT: u32 = 0xb702;
pub const NS_GET_NSTYPE: u32 = 0xb703;
pub const NS_GET_OWNER_UID: u32 = 0xb704;

impl NsFile {
    /// What `NS_GET_USERNS` and `NS_GET_PARENT` answer, for a caller in
    /// namespaces `caller`: the namespace to open, or `EPERM` where there
    /// is none to show (the first ones) or it is not within the caller's
    /// own namespace of that kind, `EINVAL` for a kind that does not nest.
    pub fn related(&self, request: u32, caller: &Set) -> Result<Arc<Namespace>> {
        let related = self.related_any(request)?;
        let own = match related.kind {
            Kind::Pid => &caller.pid,
            Kind::User => &caller.user,
            _ => return Ok(related),
        };
        // Only what is within the caller's own namespace of the kind.
        if own.contains(&related) {
            Ok(related)
        } else {
            Err(Errno::EPERM)
        }
    }

    fn related_any(&self, request: u32) -> Result<Arc<Namespace>> {
        match request {
            // A user namespace's owner is its parent, which the first one
            // does not have.
            NS_GET_USERNS if self.0.kind == Kind::User => self.0.parent.clone().ok_or(Errno::EPERM),
            NS_GET_USERNS => Ok(self
                .0
                .owner
                .clone()
                .unwrap_or_else(|| Set::initial().user.clone())),
            NS_GET_PARENT if !matches!(self.0.kind, Kind::Pid | Kind::User) => Err(Errno::EINVAL),
            NS_GET_PARENT => self.0.parent.clone().ok_or(Errno::EPERM),
            _ => Err(Errno::ENOTTY),
        }
    }
}

impl File for NsFile {
    fn read(&self, _buffer: &mut [u8]) -> Result<usize> {
        Err(Errno::EINVAL)
    }

    fn write(&self, _data: &[u8]) -> Result<usize> {
        Err(Errno::EINVAL)
    }

    fn metadata(&self) -> Metadata {
        Metadata {
            device: DEVICE,
            inode: self.0.number,
            kind: FileType::Regular,
            permissions: 0o444,
            links: 1,
            uid: 0,
            gid: 0,
            size: 0,
            rdev: (0, 0),
            times: kestrel_vfs::Times::default(),
        }
    }

    fn namespace(&self) -> Option<&Arc<Namespace>> {
        Some(&self.0)
    }
}
