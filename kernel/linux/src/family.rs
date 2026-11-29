// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The process table: parents and children, exit statuses, process
//! groups and sessions, and signals sent from one process to another.
//!
//! Each process has a [`Shared`] part that others may touch. A process
//! that exits stays as a zombie until its parent collects it with `wait4`;
//! one whose parent is gone is collected at once. Locks are taken parent
//! first, then child.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use kestrel_core::sync::SpinLock;
use kestrel_core::task::Task;
use kestrel_sync::WaitQueue;
use kestrel_vfs::{Errno, Result};

use crate::credentials::Ids;
use crate::signal::{self, SigInfo, UNBLOCKABLE};

/// How a process ended, as `wait` reports it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Exit {
    /// `exit` with this code.
    Code(u8),
    /// Killed by this signal.
    Signal(u8),
    /// Killed by this signal, leaving a core file.
    Core(u8),
}

impl Exit {
    /// The status `wait4` reports.
    pub fn status(self) -> u32 {
        match self {
            Exit::Code(code) => signal::wait_status(Some(code), None),
            Exit::Signal(number) => signal::wait_status(None, Some(number)),
            Exit::Core(number) => signal::wait_status(None, Some(number)) | 0x80,
        }
    }

    /// `SIGCHLD`'s and `waitid`'s code and status for it.
    fn code_and_status(self) -> (i32, i32) {
        match self {
            Exit::Code(code) => (signal::CLD_EXITED, i32::from(code)),
            Exit::Signal(number) => (signal::CLD_KILLED, i32::from(number)),
            Exit::Core(number) => (signal::CLD_DUMPED, i32::from(number)),
        }
    }
}

/// What `wait4` and `waitid` found a child to have done.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event {
    Exited(Exit),
    /// Stopped by this signal.
    Stopped(u8),
    /// Stopped for its tracer as this signal came (`ptrace`): reported
    /// to the tracer's wait without `WUNTRACED`.
    Traced(u8),
    Continued,
}

impl Event {
    /// `wait4`'s status word.
    pub fn status(self) -> u32 {
        match self {
            Event::Exited(exit) => exit.status(),
            Event::Stopped(number) | Event::Traced(number) => u32::from(number) << 8 | 0x7F,
            Event::Continued => 0xFFFF,
        }
    }

    /// `waitid`'s `si_code` and `si_status`.
    pub fn code_and_status(self) -> (i32, i32) {
        match self {
            Event::Exited(exit) => exit.code_and_status(),
            Event::Stopped(number) => (signal::CLD_STOPPED, i32::from(number)),
            Event::Traced(number) => (signal::CLD_TRAPPED, i32::from(number)),
            Event::Continued => (signal::CLD_CONTINUED, i32::from(signal::SIGCONT)),
        }
    }
}

/// `wait4`'s and `waitid`'s options.
pub const WNOHANG: u32 = 1;
pub const WSTOPPED: u32 = 2;
pub const WEXITED: u32 = 4;
pub const WCONTINUED: u32 = 8;
pub const WNOWAIT: u32 = 0x0100_0000;

/// What a parent's `SIGCHLD` action asks for (`Shared::child_flags`).
const NO_STOP_REPORTS: u32 = 1;
const REAP_CHILDREN: u32 = 2;

struct State {
    parent: Option<Weak<Shared>>,
    children: Vec<Arc<Shared>>,
    group: u32,
    session: u32,
    exit: Option<Exit>,
    /// Stopped by a signal, until `SIGCONT`.
    stopped: bool,
    /// The last stop or continue, until the parent's `wait` hears of it.
    report: Option<Event>,
}

/// What `/proc` shows of a process that the process table does not hold:
/// its open files, working directory and memory. The process's threads
/// share one; the table keeps only a weak reference.
pub trait Inspect: Send + Sync {
    /// Each descriptor and what it refers to (a path, `pipe:[N]`...).
    fn files(&self) -> Vec<(usize, String)>;
    /// `/proc/<pid>/fdinfo/<fd>`: its position, flags, mount and inode.
    fn fd_info(&self, fd: usize) -> Option<String>;
    /// A word of its memory, for its tracer (`PTRACE_PEEKDATA`), or one
    /// put there (`PTRACE_POKEDATA`).
    fn peek(&self, address: u64) -> kestrel_vfs::Result<u64>;
    fn poke(&self, address: u64, value: u64) -> kestrel_vfs::Result<()>;
    fn cwd(&self) -> String;
    /// Its memory regions: start, end, and `rwxp` permissions.
    fn maps(&self) -> Vec<(u64, u64, [u8; 4])>;
    /// Its resource limit `resource` (`EINVAL` past the last).
    fn limit(&self, resource: usize) -> kestrel_vfs::Result<crate::limits::Limit>;
    /// Change it, as everybody may (all run as root so far).
    fn set_limit(&self, resource: usize, new: crate::limits::Limit) -> kestrel_vfs::Result<()>;
    /// The bytes its memory regions cover, and those of them locked.
    fn memory_use(&self) -> (u64, u64);
    /// For each region, by start: its bytes in memory, and whether it is
    /// locked.
    fn region_use(&self) -> alloc::collections::BTreeMap<u64, (u64, bool)>;
    /// The file its descriptor `fd` refers to (`pidfd_getfd`).
    fn file(&self, fd: u64) -> Option<Arc<dyn crate::file::File>>;
}

/// What `prctl` sets on a process.
#[derive(Clone, Debug)]
pub struct Controls {
    /// `PR_SET_NAME`: its name (`comm`), instead of its program's.
    pub name: Option<String>,
    /// `PR_SET_PDEATHSIG`: the signal it gets when its parent ends.
    pub death_signal: u8,
    /// `PR_SET_DUMPABLE`.
    pub dumpable: bool,
    /// `PR_SET_KEEPCAPS`.
    pub keep_capabilities: bool,
    /// `PR_SET_NO_NEW_PRIVS`: `execve` grants no privilege (set-ID bits
    /// are ignored). Once set, for good, and inherited.
    pub no_new_privileges: bool,
    /// `PR_SET_CHILD_SUBREAPER`: orphaned descendants become its children.
    pub subreaper: bool,
    /// The scheduling policy a program asked for (`sched_setscheduler`,
    /// `sched_setattr`), kept and reported: the scheduler's own policy
    /// decides.
    pub scheduling: Scheduling,
    /// `PR_SET_TIMERSLACK`, in nanoseconds, and what 0 resets it to.
    pub timer_slack: u64,
    pub default_timer_slack: u64,
}

/// What `sched_setattr` sets: the policy, its priority and flags, and a
/// deadline task's runtime, deadline and period (nanoseconds).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Scheduling {
    pub policy: u32,
    pub priority: u32,
    pub flags: u64,
    pub runtime: u64,
    pub deadline: u64,
    pub period: u64,
}

/// `SCHED_FLAG_RESET_ON_FORK`: children start with the normal policy.
pub const SCHED_RESET_ON_FORK: u64 = 1;

impl Default for Controls {
    fn default() -> Controls {
        Controls {
            scheduling: Scheduling::default(),
            name: None,
            death_signal: 0,
            dumpable: true,
            keep_capabilities: false,
            no_new_privileges: false,
            subreaper: false,
            timer_slack: 50_000,
            default_timer_slack: 50_000,
        }
    }
}

impl Controls {
    /// What a child of a process with these gets, as on Linux: no death
    /// signal, not a subreaper, the parent's slack as its default.
    fn inherited(&self) -> Controls {
        let scheduling = if self.scheduling.flags & SCHED_RESET_ON_FORK != 0 {
            Scheduling::default()
        } else {
            self.scheduling
        };
        Controls {
            scheduling,
            death_signal: 0,
            subreaper: false,
            default_timer_slack: self.timer_slack,
            ..self.clone()
        }
    }
}

/// What a process runs: the program's path and its arguments.
#[derive(Clone, Default)]
pub struct Command {
    pub path: String,
    pub arguments: Vec<Vec<u8>>,
}

/// What other processes and the kernel see of a process.
pub struct Shared {
    inspect: SpinLock<Option<Weak<dyn Inspect>>>,
    command: SpinLock<Command>,
    pub pid: u32,
    state: SpinLock<State>,
    /// Signals sent to the process and not yet delivered: any of its
    /// threads that does not block them takes them.
    pending: Pending,
    /// Signals the process ignores, by its actions: dropped when sent, as
    /// Linux does, so that they never interrupt a wait.
    ignored: AtomicU64,
    /// Its threads that have not ended.
    threads: SpinLock<Vec<Arc<Thread>>>,
    /// Set by `exit_group` or a fatal signal: every thread ends, and the
    /// process ends so.
    group_exit: SpinLock<Option<Exit>>,
    /// `group_exit` is set, or the process is stopped (`state.stopped`):
    /// mirrors, read without a lock by [`Thread::has_work`] on every return
    /// to the program.
    exiting: AtomicBool,
    stopped_now: AtomicBool,
    /// Woken when a child exits: what `wait4` waits on.
    children_changed: WaitQueue,
    /// Who it is: user and group IDs.
    ids: SpinLock<Ids>,
    /// Its namespaces.
    namespaces: SpinLock<crate::namespace::Set>,
    /// Its nice value (`setpriority`), -20 to 19. Kept and reported; the
    /// scheduling policy does not weigh it yet.
    pub nice: core::sync::atomic::AtomicI32,
    /// The signal its parent gets when it ends (`clone`'s low byte;
    /// `SIGCHLD` for `fork`), 0 for none.
    pub exit_signal: core::sync::atomic::AtomicU8,
    /// Woken when a stopped process continues (or is killed).
    resumed: WaitQueue,
    /// What its `SIGCHLD` action asks: `NO_STOP_REPORTS`,
    /// `REAP_CHILDREN`.
    child_flags: AtomicU32,
    /// What `prctl` set.
    controls: SpinLock<Controls>,
    /// It called `execve` (its parent may no longer move it to another
    /// process group: `EACCES`).
    pub executed: AtomicBool,
    /// The process that traces it (`ptrace`), and, while it is stopped
    /// for it, the signal it stopped on (`PTRACE_GETSIGINFO`) and how its
    /// tracer let it go on: `Some(signal)` to deliver, `Some(None)` none.
    tracer: SpinLock<Option<u32>>,
    trace_stop: SpinLock<Option<SigInfo>>,
    trace_resume: SpinLock<Option<Option<u8>>>,
    /// It has CPU-time timers armed: the watcher brings its threads into
    /// the kernel now and then, so that the timers go off on time.
    pub cpu_timers_armed: AtomicBool,
    accounts: SpinLock<Accounts>,
}

/// Signals waiting in one pool, a thread's or a process's: which ones (the
/// bits, read without a lock by the checks that run often), and what came
/// with each. A standard signal already pending is not queued again, as on
/// Linux; a real-time one is, every time, up to [`QUEUE_MAX`].
pub struct Pending {
    bits: AtomicU64,
    /// Changed together with `bits`, under this lock, which is taken last.
    queue: SpinLock<Vec<SigInfo>>,
}

/// The most signals one pool queues (Linux's `RLIMIT_SIGPENDING` is
/// larger, and per user).
pub const QUEUE_MAX: usize = 1024;

impl Pending {
    const fn new() -> Pending {
        Pending {
            bits: AtomicU64::new(0),
            queue: SpinLock::new(Vec::new()),
        }
    }

    fn load(&self) -> u64 {
        self.bits.load(Ordering::Acquire)
    }

    /// Add `info`. False if a real-time signal did not fit.
    fn add(&self, info: SigInfo) -> bool {
        let bit = signal::bit(info.number);
        let mut queue = self.queue.lock();
        if info.number < signal::SIGRTMIN && self.load() & bit != 0 {
            return true;
        }
        if queue.len() >= QUEUE_MAX {
            return false;
        }
        queue.push(info);
        self.bits.fetch_or(bit, Ordering::AcqRel);
        true
    }

    /// Take the lowest signal in `wanted`, the first sent of that number.
    fn take(&self, wanted: u64) -> Option<SigInfo> {
        if self.load() & wanted == 0 {
            return None;
        }
        let mut queue = self.queue.lock();
        let ready = self.load() & wanted;
        if ready == 0 {
            return None;
        }
        let number = ready.trailing_zeros() as u8 + 1;
        let at = queue.iter().position(|info| info.number == number)?;
        let info = queue.remove(at);
        if !queue.iter().any(|other| other.number == number) {
            self.bits.fetch_and(!signal::bit(number), Ordering::AcqRel);
        }
        Some(info)
    }

    /// Drop every pending signal in `mask`.
    fn remove(&self, mask: u64) {
        let mut queue = self.queue.lock();
        queue.retain(|info| signal::bit(info.number) & mask == 0);
        self.bits.fetch_and(!mask, Ordering::AcqRel);
    }
}

/// One thread of a process.
pub struct Thread {
    pub tid: u32,
    process: Weak<Shared>,
    /// Signals sent to this thread alone (`tgkill`), and those it blocks.
    pending: Pending,
    blocked: AtomicU64,
    /// Another thread called `execve`: this one has to end.
    doomed: AtomicBool,
    /// The system call it is in, plus one; 0 while it runs its program.
    /// For `/proc`, to see where a thread waits.
    pub in_call: AtomicU64,
    /// The task that runs it, to wake for a signal.
    task: SpinLock<Option<Arc<Task>>>,
    /// Time it spent running its program, in nanoseconds; the rest of
    /// its task's CPU time was in the kernel.
    user_time: AtomicU64,
    /// Its nice value: per thread, as on Linux.
    nice: core::sync::atomic::AtomicI32,
    /// Where its robust futex list is (`set_robust_list`), or 0.
    pub robust_list: AtomicU64,
}

/// CPU time: in user mode, and in all (user plus system).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CpuTimes {
    pub user: core::time::Duration,
    pub total: core::time::Duration,
}

impl CpuTimes {
    pub fn system(&self) -> core::time::Duration {
        self.total.saturating_sub(self.user)
    }

    fn add(&mut self, other: CpuTimes) {
        self.user += other.user;
        self.total += other.total;
    }
}

/// A process's CPU-time accounts: its ended threads', and its reaped
/// children's (with theirs), and the largest resident size of each.
#[derive(Clone, Copy, Debug, Default)]
struct Accounts {
    ended: CpuTimes,
    children: CpuTimes,
    max_resident: u64,
    children_max_resident: u64,
}

/// Process and thread identifiers come from one counter, as on Linux: a
/// process's first thread has the process's identifier.
static PIDS: AtomicU32 = AtomicU32::new(1);
static TABLE: SpinLock<BTreeMap<u32, Weak<Shared>>> = SpinLock::new(BTreeMap::new());
static THREADS: SpinLock<BTreeMap<u32, Weak<Thread>>> = SpinLock::new(BTreeMap::new());
/// The thread each running task runs, by task identifier.
static RUNNING: SpinLock<BTreeMap<u64, Weak<Thread>>> = SpinLock::new(BTreeMap::new());

/// A new thread identifier.
pub fn new_tid() -> u32 {
    PIDS.fetch_add(1, Ordering::Relaxed)
}

/// The scheduling weight of a nice value: an ordinary task's at 0, a
/// quarter more for each step down and a fifth less for each step up, so
/// that one step apart is about a tenth of the CPU, as on Linux.
pub fn weight(nice: i32) -> u32 {
    let mut weight = u64::from(kestrel_sched::DEFAULT_WEIGHT);
    for _ in 0..nice.clamp(-20, 19).unsigned_abs() {
        weight = if nice < 0 {
            weight * 5 / 4
        } else {
            weight * 4 / 5
        };
    }
    weight as u32
}

impl Thread {
    /// The calling task runs this thread from now on.
    pub fn attach(self: &Arc<Self>) {
        let task = Task::current();
        RUNNING.lock().insert(task.id(), Arc::downgrade(self));
        kestrel_sched::set_weight(&task, weight(self.nice()));
        *self.task.lock() = Some(task);
    }

    /// Its nice value.
    pub fn nice(&self) -> i32 {
        self.nice.load(Ordering::Relaxed)
    }

    /// Set its nice value, which weighs its task. The process's first
    /// thread's is the process's, as `/proc` and `sched_getattr` show it.
    pub fn set_nice(&self, nice: i32) {
        let nice = nice.clamp(-20, 19);
        self.nice.store(nice, Ordering::Relaxed);
        if let Some(process) = self.process()
            && process.pid == self.tid
        {
            process.nice.store(nice, Ordering::Relaxed);
        }
        if let Some(task) = self.task() {
            kestrel_sched::set_weight(&task, weight(nice));
        }
    }

    /// The task that runs the thread, while one does.
    pub fn task(&self) -> Option<Arc<Task>> {
        self.task.lock().clone()
    }

    fn detach(&self) {
        if let Some(task) = self.task.lock().take() {
            RUNNING.lock().remove(&task.id());
        }
    }

    pub fn process(&self) -> Option<Arc<Shared>> {
        self.process.upgrade()
    }

    /// Wake it for a signal: out of a wait, and, if it runs a program on
    /// another CPU, back into the kernel, as Linux's signal wake-up does.
    fn wake(&self) {
        if let Some(task) = self.task.lock().as_ref() {
            task.unpark();
            task.kick();
        }
    }

    /// Bring it back into the kernel if it runs its program, so that its
    /// CPU time is looked at.
    pub fn kick(&self) {
        if let Some(task) = self.task.lock().as_ref() {
            task.kick();
        }
    }

    /// Send `number` to this thread alone, from the kernel.
    pub fn send(&self, number: u8) {
        self.send_info(SigInfo::kernel(number));
    }

    /// Send a signal with what comes with it to this thread alone. False
    /// if a real-time signal's queue was full (`EAGAIN`).
    pub fn send_info(&self, info: SigInfo) -> bool {
        if info.number == 0 || info.number > signal::NSIG {
            return true;
        }
        let bit = signal::bit(info.number);
        if let Some(process) = self.process() {
            process.job_control(info.number);
        }
        // Ignored signals are dropped, unless blocked: those wait, for
        // `sigtimedwait` or a later handler, as on Linux.
        let ignored = self
            .process()
            .is_some_and(|process| process.ignored.load(Ordering::Acquire) & bit != 0);
        let traced = self
            .process()
            .is_some_and(|process| process.tracer().is_some());
        if ignored && self.blocked() & bit == 0 && !traced {
            return true;
        }
        if self
            .process()
            .is_some_and(|process| !process.may_queue(&info))
        {
            return false;
        }
        let queued = self.pending.add(info);
        self.wake();
        // A signalfd may be waiting for it.
        crate::poll::notify();
        queued
    }

    /// Time spent in its program: what the caller measured around a
    /// return to it.
    pub fn add_user_time(&self, ran: core::time::Duration) {
        self.user_time
            .fetch_add(ran.as_nanos() as u64, Ordering::Relaxed);
    }

    /// Its CPU time so far.
    pub fn times(&self) -> CpuTimes {
        let total = self
            .task
            .lock()
            .as_ref()
            .map_or(core::time::Duration::ZERO, |task| task.cpu_time());
        let user = core::time::Duration::from_nanos(self.user_time.load(Ordering::Relaxed));
        CpuTimes {
            user: user.min(total),
            total,
        }
    }

    /// The signals this thread blocks.
    pub fn blocked(&self) -> u64 {
        self.blocked.load(Ordering::Acquire)
    }

    /// Whether going back to the program needs signal work first: a
    /// signal it does not block, for it or for `process`, the process
    /// ending or stopped, or the thread doomed. Takes no lock; anything
    /// that sets one of these wakes the thread or kicks its CPU after.
    pub fn has_work(&self, process: &Shared) -> bool {
        let pending = self.pending.load() | process.pending.load();
        pending & !self.blocked() != 0
            || self.doomed()
            || process.exiting.load(Ordering::Acquire)
            || process.stopped_now.load(Ordering::Acquire)
    }

    pub fn set_blocked(&self, mask: u64) {
        self.blocked.store(mask & !UNBLOCKABLE, Ordering::Release);
    }

    /// Take the lowest pending signal this thread does not block: its own
    /// first, then the process's.
    pub fn take_signal(&self) -> Option<SigInfo> {
        self.take_signal_in(!self.blocked())
    }

    /// Take the lowest pending signal in `wanted`, blocked or not
    /// (`sigtimedwait`): the thread's own first, then the process's.
    pub fn take_signal_in(&self, wanted: u64) -> Option<SigInfo> {
        let process = self.process()?;
        let info = self
            .pending
            .take(wanted)
            .or_else(|| process.pending.take(wanted))?;
        // A POSIX timer's signal taken: the timer goes on.
        if info.code == crate::posixtimer::SI_TIMER {
            crate::posixtimer::delivered(process.pid, info.pid as i32);
        }
        Some(info)
    }

    /// The signals waiting for this thread: its own and its process's
    /// (`rt_sigpending`). Those it does not block are delivered before it
    /// could ask, so in practice these are blocked ones.
    pub fn pending(&self) -> u64 {
        let shared = self.process().map_or(0, |process| process.pending.load());
        self.pending.load() | shared
    }

    /// Whether a wait of this thread should end: a signal it can take, the
    /// process ending, or the thread doomed.
    pub fn interrupted(&self) -> bool {
        let process = self.process();
        let shared = process.as_ref().map_or(0, |process| process.pending.load());
        (self.pending.load() | shared) & !self.blocked() != 0
            || self.doomed.load(Ordering::Acquire)
            || process.is_some_and(|process| process.group_exit.lock().is_some())
    }

    /// Whether another thread's `execve` ends this one.
    pub fn doomed(&self) -> bool {
        self.doomed.load(Ordering::Acquire)
    }
}

impl Shared {
    fn make(parent: Option<&Arc<Shared>>) -> Arc<Shared> {
        Self::make_with_id(parent, PIDS.fetch_add(1, Ordering::Relaxed))
    }

    fn make_with_id(parent: Option<&Arc<Shared>>, pid: u32) -> Arc<Shared> {
        let (group, session) = match parent {
            Some(parent) => {
                let state = parent.state.lock();
                (state.group, state.session)
            }
            None => (pid, pid),
        };
        // Bound first: both locks are of one class.
        let ids = parent.map_or_else(Ids::root, |parent| parent.ids());
        let shared = Arc::new(Shared {
            pid,
            state: SpinLock::new(State {
                parent: parent.map(Arc::downgrade),
                children: Vec::new(),
                group,
                session,
                exit: None,
                stopped: false,
                report: None,
            }),
            pending: Pending::new(),
            ignored: AtomicU64::new(signal::DEFAULT_IGNORED),
            threads: SpinLock::new(Vec::new()),
            group_exit: SpinLock::new(None),
            exiting: AtomicBool::new(false),
            stopped_now: AtomicBool::new(false),
            children_changed: WaitQueue::new(),
            inspect: SpinLock::new(None),
            command: SpinLock::new(Command::default()),
            ids: SpinLock::new(ids),
            namespaces: SpinLock::new(
                parent.map_or_else(crate::namespace::Set::initial, |parent| {
                    parent.namespaces().for_child()
                }),
            ),
            nice: core::sync::atomic::AtomicI32::new(
                parent.map_or(0, |parent| parent.nice.load(Ordering::Relaxed)),
            ),
            exit_signal: core::sync::atomic::AtomicU8::new(signal::SIGCHLD),
            resumed: WaitQueue::new(),
            // The actions are inherited with the memory.
            child_flags: AtomicU32::new(
                parent.map_or(0, |parent| parent.child_flags.load(Ordering::Relaxed)),
            ),
            controls: SpinLock::new(
                parent.map_or_else(Controls::default, |parent| parent.controls().inherited()),
            ),
            executed: AtomicBool::new(false),
            cpu_timers_armed: AtomicBool::new(false),
            tracer: SpinLock::new(None),
            trace_stop: SpinLock::new(None),
            trace_resume: SpinLock::new(None),
            accounts: SpinLock::new(Accounts::default()),
        });
        if let Some(parent) = parent {
            parent.state.lock().children.push(shared.clone());
        }
        TABLE.lock().insert(pid, Arc::downgrade(&shared));
        shared
    }

    /// Who traces it.
    pub fn tracer(&self) -> Option<u32> {
        *self.tracer.lock()
    }

    pub fn set_tracer(&self, tracer: Option<u32>) {
        *self.tracer.lock() = tracer;
    }

    /// The signal it stopped on for its tracer, while it is stopped so.
    pub fn trace_stopped(&self) -> Option<SigInfo> {
        *self.trace_stop.lock()
    }

    /// Signal-delivery stop: `info` came to a traced process. It stops,
    /// its tracer hears of it (wait, SIGCHLD with CLD_TRAPPED), and it
    /// waits until the tracer lets it go on: with the signal to deliver
    /// then (`Some`), or none. `None` too if it has to end meanwhile.
    pub fn ptrace_stop(&self, thread: &Thread, info: SigInfo) -> Option<u8> {
        *self.trace_resume.lock() = None;
        *self.trace_stop.lock() = Some(info);
        {
            let mut state = self.state.lock();
            state.stopped = true;
            self.stopped_now.store(true, Ordering::Release);
            state.report = Some(Event::Traced(info.number));
        }
        self.tell_parent(signal::CLD_TRAPPED, i32::from(info.number));
        // A tracer that is not the parent hears of it too.
        let tracer = self.tracer().filter(|&tracer| tracer != self.parent_pid());
        if let Some(tracer) = tracer.and_then(find) {
            tracer.send_info(SigInfo::child(
                signal::CLD_TRAPPED,
                self.pid,
                self.ids().ruid,
                i32::from(info.number),
            ));
            tracer.children_changed.wake_all();
        }
        let kill = signal::bit(signal::SIGKILL);
        let resumed = self.resumed.wait_until(|| {
            if let Some(resume) = self.trace_resume.lock().take() {
                return Some(resume);
            }
            let ending = self.group_exit.lock().is_some()
                || thread.doomed()
                || (thread.pending.load() | self.pending.load()) & kill != 0;
            ending.then_some(None)
        });
        *self.trace_stop.lock() = None;
        let mut state = self.state.lock();
        state.stopped = false;
        self.stopped_now.store(false, Ordering::Release);
        if state.report == Some(Event::Traced(info.number)) {
            state.report = None;
        }
        resumed
    }

    /// The tracer lets a process stopped for it go on, delivering
    /// `signal` (or none). `ESRCH` if it is not stopped for it.
    pub fn ptrace_resume(&self, signal: Option<u8>) -> Result<()> {
        if self.trace_stop.lock().is_none() {
            return Err(Errno::ESRCH);
        }
        *self.trace_resume.lock() = Some(signal);
        self.resumed.wake_all();
        Ok(())
    }

    /// Bring every thread running its program back into the kernel.
    /// Set the nice value of every thread of the process.
    pub fn set_nice(&self, nice: i32) {
        self.nice.store(nice.clamp(-20, 19), Ordering::Relaxed);
        let threads = self.threads.lock().clone();
        for thread in threads {
            thread.set_nice(nice);
        }
    }

    pub fn kick_threads(&self) {
        let threads = self.threads.lock().clone();
        for thread in threads {
            thread.kick();
        }
    }

    /// The process's CPU time: its threads', those that ended included.
    pub fn times(&self) -> CpuTimes {
        let mut times = self.accounts.lock().ended;
        let threads = self.threads.lock().clone();
        for thread in threads {
            times.add(thread.times());
        }
        times
    }

    /// Its reaped children's CPU time, theirs included
    /// (`RUSAGE_CHILDREN`, `times`' `cutime` and `cstime`).
    pub fn children_times(&self) -> CpuTimes {
        self.accounts.lock().children
    }

    /// The largest resident size seen, of the process and of its reaped
    /// children (`ru_maxrss`), in bytes.
    pub fn max_resident(&self) -> (u64, u64) {
        let accounts = self.accounts.lock();
        (accounts.max_resident, accounts.children_max_resident)
    }

    /// The process is this large now (in memory): kept if the largest.
    pub fn note_resident(&self, bytes: u64) {
        let mut accounts = self.accounts.lock();
        accounts.max_resident = accounts.max_resident.max(bytes);
    }

    /// What `prctl` set.
    pub fn controls(&self) -> Controls {
        self.controls.lock().clone()
    }

    /// Change what `prctl` sets.
    pub fn with_controls<R>(&self, change: impl FnOnce(&mut Controls) -> R) -> R {
        change(&mut self.controls.lock())
    }

    /// Its user and group IDs.
    pub fn ids(&self) -> Ids {
        self.ids.lock().clone()
    }

    /// Change its IDs.
    pub fn with_ids<R>(&self, change: impl FnOnce(&mut Ids) -> R) -> R {
        change(&mut self.ids.lock())
    }

    /// A process with no parent, a group and a session of its own.
    pub fn new_root() -> Arc<Shared> {
        Self::make(None)
    }

    /// A child of `parent`, in its group and session.
    pub fn new_child(parent: &Arc<Shared>) -> Arc<Shared> {
        Self::make(Some(parent))
    }

    /// A child of `parent` with the identifier `pid` (from [`new_tid`]).
    pub fn new_child_with_id(parent: &Arc<Shared>, pid: u32) -> Arc<Shared> {
        Self::make_with_id(Some(parent), pid)
    }

    /// A new thread with the identifier `tid` (from [`new_tid`]); the
    /// first has the process's.
    pub fn new_thread_with_id(self: &Arc<Self>, blocked: u64, tid: u32) -> Arc<Thread> {
        self.add_thread(blocked, Some(tid))
    }

    /// A new thread of this process; the first has the process's
    /// identifier.
    pub fn new_thread(self: &Arc<Self>, blocked: u64) -> Arc<Thread> {
        self.add_thread(blocked, None)
    }

    fn add_thread(self: &Arc<Self>, blocked: u64, tid: Option<u32>) -> Arc<Thread> {
        let mut threads = self.threads.lock();
        let tid = if threads.is_empty() {
            self.pid
        } else {
            tid.unwrap_or_else(new_tid)
        };
        let thread = Arc::new(Thread {
            tid,
            process: Arc::downgrade(self),
            pending: Pending::new(),
            blocked: AtomicU64::new(blocked & !UNBLOCKABLE),
            doomed: AtomicBool::new(false),
            in_call: AtomicU64::new(0),
            task: SpinLock::new(None),
            user_time: AtomicU64::new(0),
            nice: core::sync::atomic::AtomicI32::new(self.nice.load(Ordering::Relaxed)),
            robust_list: AtomicU64::new(0),
        });
        threads.push(thread.clone());
        THREADS.lock().insert(tid, Arc::downgrade(&thread));
        thread
    }

    /// `thread` ended. Returns how many threads are left.
    pub fn thread_exited(&self, thread: &Arc<Thread>) -> usize {
        // Its time stays with the process.
        let times = thread.times();
        self.accounts.lock().ended.add(times);
        thread.detach();
        THREADS.lock().remove(&thread.tid);
        let mut threads = self.threads.lock();
        threads.retain(|other| !Arc::ptr_eq(other, thread));
        threads.len()
    }

    pub fn set_inspect(&self, inspect: Weak<dyn Inspect>) {
        *self.inspect.lock() = Some(inspect);
    }

    pub fn inspect(&self) -> Option<Arc<dyn Inspect>> {
        self.inspect.lock().as_ref().and_then(Weak::upgrade)
    }

    pub fn set_command(&self, command: Command) {
        *self.command.lock() = command;
    }

    pub fn command(&self) -> Command {
        self.command.lock().clone()
    }

    /// Whether it has ended and waits to be collected.
    pub fn is_zombie(&self) -> bool {
        self.state.lock().exit.is_some()
    }

    /// The identifiers of its threads.
    pub fn thread_ids(&self) -> Vec<u32> {
        self.threads
            .lock()
            .iter()
            .map(|thread| thread.tid)
            .collect()
    }

    /// Each thread, and the system call it is in (`None`: running).
    pub fn thread_calls(&self) -> Vec<(u32, Option<u64>)> {
        self.threads
            .lock()
            .iter()
            .map(|thread| {
                (
                    thread.tid,
                    thread.in_call.load(Ordering::Relaxed).checked_sub(1),
                )
            })
            .collect()
    }

    /// How many threads it has.
    pub fn thread_count(&self) -> usize {
        self.threads.lock().len()
    }

    /// `exit_group`, or a fatal signal: every thread ends. The first one
    /// to ask decides how the process ends.
    pub fn exit_group(&self, exit: Exit) {
        {
            let mut group_exit = self.group_exit.lock();
            if group_exit.is_none() {
                *group_exit = Some(exit);
                self.exiting.store(true, Ordering::Release);
            }
        }
        let threads = self.threads.lock().clone();
        for thread in threads {
            thread.wake();
        }
    }

    /// Its namespaces.
    pub fn namespaces(&self) -> crate::namespace::Set {
        self.namespaces.lock().clone()
    }

    pub fn set_namespaces(&self, set: crate::namespace::Set) {
        *self.namespaces.lock() = set;
    }

    /// How the process ends, once `exit_group` was called.
    pub fn group_exit(&self) -> Option<Exit> {
        *self.group_exit.lock()
    }

    /// `execve`: every thread but `keep` ends.
    pub fn doom_others(&self, keep: &Arc<Thread>) {
        let threads = self.threads.lock().clone();
        for thread in threads.iter().filter(|thread| !Arc::ptr_eq(thread, keep)) {
            thread.doomed.store(true, Ordering::Release);
            thread.wake();
        }
    }

    pub fn parent_pid(&self) -> u32 {
        let state = self.state.lock();
        state
            .parent
            .as_ref()
            .and_then(Weak::upgrade)
            .map_or(0, |parent| parent.pid)
    }

    pub fn group(&self) -> u32 {
        self.state.lock().group
    }

    pub fn session(&self) -> u32 {
        self.state.lock().session
    }

    /// Send `number`: it is delivered the next time the process returns to
    /// user mode, and interrupts what it waits for.
    pub fn send(&self, number: u8) {
        self.send_info(SigInfo::kernel(number));
    }

    /// Send a signal with what comes with it to the process. False if a
    /// real-time signal's queue was full (`EAGAIN`).
    pub fn send_info(&self, info: SigInfo) -> bool {
        if info.number == 0 || info.number > signal::NSIG {
            return true;
        }
        self.job_control(info.number);
        let bit = signal::bit(info.number);
        // A traced process's tracer sees even the signals it ignores.
        if self.ignored.load(Ordering::Acquire) & bit != 0
            && self.tracer().is_none()
            && !self
                .threads
                .lock()
                .iter()
                .any(|thread| thread.blocked() & bit != 0)
        {
            return true;
        }
        if !self.may_queue(&info) {
            return false;
        }
        let queued = self.pending.add(info);
        // Any thread may take it: wake them all, and they look.
        let threads = self.threads.lock().clone();
        for thread in threads {
            thread.wake();
        }
        // A signalfd may be waiting for it.
        crate::poll::notify();
        queued
    }

    /// Whether `info` may be queued for the process: a real-time signal
    /// that a process sent counts against its `RLIMIT_SIGPENDING` (on
    /// Linux, against its user's; here, against the process's own
    /// queues). Others always may, as Linux lets them past the limit.
    fn may_queue(&self, info: &SigInfo) -> bool {
        if info.number < signal::SIGRTMIN || info.code == signal::SI_KERNEL {
            return true;
        }
        let Some(limit) = self
            .inspect()
            .and_then(|inspect| inspect.limit(crate::limits::RLIMIT_SIGPENDING).ok())
        else {
            return true;
        };
        // One queue lock at a time: they are of one class.
        let own = self.pending.queue.lock().len();
        let threads = self.threads.lock().clone();
        let queued = own
            + threads
                .iter()
                .map(|thread| thread.pending.queue.lock().len())
                .sum::<usize>();
        (queued as u64) < limit.soft
    }

    /// What sending `number` does at once, whatever the process's actions
    /// and masks, as on Linux: `SIGCONT` continues a stopped process and
    /// cancels pending stops; a stop signal cancels a pending `SIGCONT`.
    fn job_control(&self, number: u8) {
        if number == signal::SIGCONT {
            self.drop_pending(signal::STOPS);
            self.resume();
        } else if signal::bit(number) & signal::STOPS != 0 {
            self.drop_pending(signal::bit(signal::SIGCONT));
        }
    }

    /// Drop pending signals in `mask`, the process's and its threads'.
    fn drop_pending(&self, mask: u64) {
        self.pending.remove(mask);
        let threads = self.threads.lock().clone();
        for thread in threads {
            thread.pending.remove(mask);
        }
    }

    /// A stop signal's default action: the process stops, and its parent
    /// hears of it. Each thread waits in [`wait_while_stopped`] the next
    /// time it would run its program.
    ///
    /// [`wait_while_stopped`]: Shared::wait_while_stopped
    pub fn stop(&self, number: u8) {
        {
            let mut state = self.state.lock();
            if state.stopped || state.exit.is_some() {
                return;
            }
            state.stopped = true;
            self.stopped_now.store(true, Ordering::Release);
            state.report = Some(Event::Stopped(number));
        }
        self.tell_parent(signal::CLD_STOPPED, i32::from(number));
        let threads = self.threads.lock().clone();
        for thread in threads {
            thread.wake();
        }
    }

    /// `SIGCONT` was sent: a stopped process goes on.
    fn resume(&self) {
        let was_stopped = {
            let mut state = self.state.lock();
            let was = state.stopped;
            if was {
                state.stopped = false;
                self.stopped_now.store(false, Ordering::Release);
                state.report = Some(Event::Continued);
            }
            was
        };
        if was_stopped {
            self.tell_parent(signal::CLD_CONTINUED, i32::from(signal::SIGCONT));
            self.resumed.wake_all();
        }
    }

    /// Whether it is stopped.
    pub fn is_stopped(&self) -> bool {
        self.state.lock().stopped
    }

    /// Wait until the process is no longer stopped, or `thread` has to
    /// end: `SIGKILL`, the process exiting, or `thread` doomed.
    pub fn wait_while_stopped(&self, thread: &Thread) {
        let kill = signal::bit(signal::SIGKILL);
        self.resumed.wait_until(|| {
            let go = !self.state.lock().stopped
                || self.group_exit.lock().is_some()
                || thread.doomed()
                || (thread.pending.load() | self.pending.load()) & kill != 0;
            go.then_some(())
        });
    }

    /// Stopped or continued: `SIGCHLD` to the parent unless its action
    /// says `SA_NOCLDSTOP`, and its `wait` looks again.
    fn tell_parent(&self, code: i32, status: i32) {
        let parent = self.state.lock().parent.as_ref().and_then(Weak::upgrade);
        if let Some(parent) = parent {
            if parent.child_flags.load(Ordering::Acquire) & NO_STOP_REPORTS == 0 {
                parent.send_info(SigInfo::child(code, self.pid, self.ids().ruid, status));
            }
            parent.children_changed.wake_all();
        }
    }

    /// What its `SIGCHLD` action says of children: whether stops and
    /// continues are reported (not with `SA_NOCLDSTOP`), and whether
    /// children that end are collected at once (with `SIG_IGN` or
    /// `SA_NOCLDWAIT`).
    pub fn set_child_action(&self, stop_reports: bool, reap: bool) {
        let flags =
            if stop_reports { 0 } else { NO_STOP_REPORTS } | if reap { REAP_CHILDREN } else { 0 };
        self.child_flags.store(flags, Ordering::Release);
    }

    /// The signals the process's actions ignore. Pending ones go.
    pub fn set_ignored(&self, mask: u64) {
        let mask = mask & !UNBLOCKABLE;
        self.ignored.store(mask, Ordering::Release);
        self.pending.remove(mask);
    }

    /// The process ended: it becomes a zombie for its parent to collect
    /// (or goes at once without one); its children are orphaned.
    pub fn exit(self: &Arc<Self>, exit: Exit) {
        let (parent, children) = {
            let mut state = self.state.lock();
            state.exit = Some(exit);
            state.stopped = false;
            self.stopped_now.store(false, Ordering::Release);
            state.report = None;
            (
                state.parent.as_ref().and_then(Weak::upgrade),
                core::mem::take(&mut state.children),
            )
        };
        // A pidfd of it may be polled.
        crate::poll::notify();
        // Orphans go to the nearest living subreaper above, if any.
        let mut reaper = None;
        let mut above = parent.clone();
        while let Some(process) = above {
            if process.controls().subreaper && !process.is_zombie() {
                reaper = Some(process);
                break;
            }
            above = process.state.lock().parent.as_ref().and_then(Weak::upgrade);
        }
        for child in children {
            // A tracer that ends lets its tracees go, as they were.
            if child.tracer() == Some(self.pid) {
                child.set_tracer(None);
                let _ = child.ptrace_resume(None);
            }
            let death_signal = child.controls().death_signal;
            if death_signal != 0 {
                child.send(death_signal);
            }
            let zombie = {
                let mut state = child.state.lock();
                state.parent = reaper.as_ref().map(Arc::downgrade);
                state.exit.is_some()
            };
            match &reaper {
                Some(reaper) => {
                    reaper.state.lock().children.push(child.clone());
                    if zombie {
                        reaper.send(signal::SIGCHLD);
                    }
                    reaper.children_changed.wake_all();
                }
                None if zombie => {
                    TABLE.lock().remove(&child.pid);
                }
                None => {}
            }
        }
        match parent {
            Some(parent) => {
                // A parent that ignores SIGCHLD (or asked with
                // SA_NOCLDWAIT) has no zombies: the child goes now.
                if parent.child_flags.load(Ordering::Acquire) & REAP_CHILDREN != 0 {
                    parent
                        .state
                        .lock()
                        .children
                        .retain(|child| child.pid != self.pid);
                    TABLE.lock().remove(&self.pid);
                }
                let (code, status) = exit.code_and_status();
                let number = self.exit_signal.load(Ordering::Relaxed);
                if number != 0 {
                    let info = SigInfo::child(code, self.pid, self.ids().ruid, status);
                    parent.send_info(SigInfo { number, ..info });
                }
                parent.children_changed.wake_all();
            }
            None => {
                TABLE.lock().remove(&self.pid);
            }
        }
    }

    /// `wait4` and `waitid`: a child that has exited (collected, unless
    /// `WNOWAIT`), or, as `options` ask, stopped or continued. `which` is
    /// a pid, -1 for any child, 0 for any in the caller's group, below -1
    /// for any in group `-which`. `Ok(None)` with `WNOHANG` when none has
    /// anything to report yet. Gives the child's pid and real user ID.
    pub fn wait(self: &Arc<Self>, which: i64, options: u32) -> Result<Option<(u32, u32, Event)>> {
        let own_group = self.group();
        // Never two process locks at once, and never the table after one:
        // the children are looked at one by one, unlocked.
        self.children_changed.wait_until(|| {
            let children = self.state.lock().children.clone();
            let matches = |child: &Arc<Shared>| match which {
                -1 => true,
                0 => child.group() == own_group,
                which if which > 0 => i64::from(child.pid) == which,
                which => i64::from(child.group()) == -which,
            };
            let candidates: Vec<&Arc<Shared>> =
                children.iter().filter(|child| matches(child)).collect();
            // Processes this one traces and is not the parent of: their
            // ptrace stops are its to see, nothing else.
            let tracees: Vec<Arc<Shared>> = all()
                .into_iter()
                .filter(|process| {
                    process.tracer() == Some(self.pid)
                        && !children.iter().any(|child| Arc::ptr_eq(child, process))
                        && matches(process)
                })
                .collect();
            for tracee in &tracees {
                let report = tracee.state.lock().report;
                if let Some(Event::Traced(number)) = report {
                    if options & WNOWAIT == 0 {
                        tracee.state.lock().report = None;
                    }
                    let uid = tracee.ids().ruid;
                    return Some(Ok(Some((tracee.pid, uid, Event::Traced(number)))));
                }
            }
            if candidates.is_empty() && tracees.is_empty() {
                return Some(Err(Errno::ECHILD));
            }
            for child in candidates {
                let (exit, report) = {
                    let state = child.state.lock();
                    (state.exit, state.report)
                };
                let Some(exit) = exit else {
                    let wanted = match report {
                        Some(Event::Traced(_)) => true,
                        Some(Event::Stopped(_)) => options & WSTOPPED != 0,
                        Some(Event::Continued) => options & WCONTINUED != 0,
                        _ => false,
                    };
                    if let Some(event) = report.filter(|_| wanted) {
                        if options & WNOWAIT == 0 {
                            child.state.lock().report = None;
                        }
                        return Some(Ok(Some((child.pid, child.ids().ruid, event))));
                    }
                    continue;
                };
                if options & WEXITED == 0 {
                    continue;
                }
                let uid = child.ids().ruid;
                if options & WNOWAIT != 0 {
                    return Some(Ok(Some((child.pid, uid, Event::Exited(exit)))));
                }
                let removed = {
                    let mut state = self.state.lock();
                    let before = state.children.len();
                    state.children.retain(|other| !Arc::ptr_eq(other, child));
                    state.children.len() != before
                };
                if removed {
                    TABLE.lock().remove(&child.pid);
                    // The child's time, and its children's, become this
                    // process's children's.
                    let (times, children) = (child.times(), child.children_times());
                    let (resident, children_resident) = child.max_resident();
                    {
                        let mut accounts = self.accounts.lock();
                        accounts.children.add(times);
                        accounts.children.add(children);
                        accounts.children_max_resident = accounts
                            .children_max_resident
                            .max(resident)
                            .max(children_resident);
                    }
                    return Some(Ok(Some((child.pid, uid, Event::Exited(exit)))));
                }
            }
            if options & WNOHANG != 0 {
                return Some(Ok(None));
            }
            if interrupted() {
                return Some(Err(Errno::EINTR));
            }
            None
        })
    }

    /// `setpgid` on this process (itself, or a child of the caller).
    pub fn set_group(&self, group: u32) -> Result<()> {
        let mut state = self.state.lock();
        if state.session == self.pid {
            // A session leader keeps its group.
            return Err(Errno::EPERM);
        }
        state.group = if group == 0 { self.pid } else { group };
        Ok(())
    }

    /// `setsid`: a new session and group, led by this process.
    pub fn new_session(&self) -> Result<u32> {
        let taken = TABLE
            .lock()
            .values()
            .filter_map(Weak::upgrade)
            .any(|other| other.pid != self.pid && other.group() == self.pid);
        let mut state = self.state.lock();
        if state.group == self.pid || taken {
            return Err(Errno::EPERM);
        }
        state.group = self.pid;
        state.session = self.pid;
        Ok(self.pid)
    }

    /// Whether `other` is a child of this process.
    pub fn is_parent_of(&self, other: &Shared) -> bool {
        self.state
            .lock()
            .children
            .iter()
            .any(|child| child.pid == other.pid)
    }
}

/// The process with `pid`, if it exists.
pub fn find(pid: u32) -> Option<Arc<Shared>> {
    TABLE.lock().get(&pid).and_then(Weak::upgrade)
}

/// The thread the calling task runs, if it runs one.
pub fn current_thread() -> Option<Arc<Thread>> {
    let task = Task::current();
    RUNNING.lock().get(&task.id()).and_then(Weak::upgrade)
}

/// The process the calling task runs, if it runs one.
pub fn current() -> Option<Arc<Shared>> {
    current_thread().and_then(|thread| thread.process())
}

/// Every process, by identifier.
pub fn processes() -> Vec<Arc<Shared>> {
    TABLE.lock().values().filter_map(Weak::upgrade).collect()
}

/// The thread with identifier `tid`, if it exists.
pub fn find_thread(tid: u32) -> Option<Arc<Thread>> {
    THREADS.lock().get(&tid).and_then(Weak::upgrade)
}

/// Whether the calling thread has a signal to take, or has to end: waits
/// it makes for a program end with `EINTR`.
pub fn interrupted() -> bool {
    current_thread().is_some_and(|thread| thread.interrupted())
}

/// Send `number` to every process of group `group`. Returns whether there
/// was one.
pub fn signal_group(group: u32, number: u8) -> bool {
    signal_group_info(group, SigInfo::kernel(number), None)
}

/// [`signal_group`] with what comes with the signal, from `sender`'s IDs
/// (only to processes it may signal) or, with `None`, from the kernel.
fn signal_group_info(group: u32, info: SigInfo, sender: Option<&Ids>) -> bool {
    let members: Vec<Arc<Shared>> = TABLE
        .lock()
        .values()
        .filter_map(Weak::upgrade)
        .filter(|process| process.state.lock().exit.is_none() && process.group() == group)
        .collect();
    let mut sent = false;
    for member in &members {
        if sender.is_none_or(|ids| ids.may_signal(&member.ids())) {
            member.send_info(info);
            sent = true;
        }
    }
    sent
}

/// Every live process.
pub fn all() -> Vec<Arc<Shared>> {
    TABLE
        .lock()
        .values()
        .filter_map(Weak::upgrade)
        .filter(|process| process.state.lock().exit.is_none())
        .collect()
}

/// Whether any live process is in `group`.
fn group_exists(group: u32) -> bool {
    TABLE
        .lock()
        .values()
        .filter_map(Weak::upgrade)
        .any(|process| process.state.lock().exit.is_none() && process.group() == group)
}

/// `kill`: `pid` above 0 is one process, 0 the sender's group, -1 every
/// process but the sender, below -1 group `-pid`; numbers as the sender's
/// PID namespace has them, and only processes it shows. Signal 0 only
/// checks.
/// The receivers get the sender's pid and real user ID (`SI_USER`).
/// `EPERM` when there were processes but the sender may signal none.
pub fn kill(sender: &Shared, pid: i64, number: u8) -> Result<()> {
    if number > signal::NSIG {
        return Err(Errno::EINVAL);
    }
    let me = sender.ids();
    let info = SigInfo::from_process(number, signal::SI_USER, sender.pid, me.ruid);
    let namespace = sender.namespaces().pid;
    let global = |local: u32| namespace.global_pid(local).ok_or(Errno::ESRCH);
    let group = |group: u32| {
        if signal_group_info(group, info, Some(&me)) {
            Ok(())
        } else if group_exists(group) {
            Err(Errno::EPERM)
        } else {
            Err(Errno::ESRCH)
        }
    };
    match pid {
        pid if pid > 0 => {
            let local = u32::try_from(pid).map_err(|_| Errno::ESRCH)?;
            let target = find(global(local)?).ok_or(Errno::ESRCH)?;
            if !me.may_signal(&target.ids()) {
                return Err(Errno::EPERM);
            }
            target.send_info(info);
            Ok(())
        }
        0 => group(sender.group()),
        -1 => {
            let everyone: Vec<Arc<Shared>> =
                TABLE.lock().values().filter_map(Weak::upgrade).collect();
            let mut sent = false;
            for process in everyone.iter().filter(|process| {
                process.pid != sender.pid && namespace.local_pid(process.pid).is_some()
            }) {
                if me.may_signal(&process.ids()) {
                    process.send_info(info);
                    sent = true;
                }
            }
            if sent { Ok(()) } else { Err(Errno::ESRCH) }
        }
        pid => group(global(u32::try_from(-pid).map_err(|_| Errno::EINVAL)?)?),
    }
}
