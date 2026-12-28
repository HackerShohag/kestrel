// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Scheduling policy for Kestrel.
//!
//! The trusted core provides the mechanism: tasks, context switching, a
//! per-CPU timer. This crate decides which task runs on which CPU and for
//! how long, and when each CPU's timer fires. It is safe Rust: a bug here
//! can starve or lose a task but cannot corrupt memory.
//!
//! # Classes
//!
//! Every CPU has its own queues, in three classes ([`Class`]):
//!
//! - **Real-time** tasks run before anything else, highest priority first.
//!   Within a priority they run first in, first out; with `round_robin`
//!   they also take turns. Nothing limits a real-time task that never
//!   blocks, so the class is for code that is trusted to.
//! - **Fair** tasks share what is left in proportion to their weights,
//!   using earliest eligible virtual deadline first (EEVDF): a task is
//!   eligible while it has received no more than its share, and among the
//!   eligible ones the earliest virtual deadline runs.
//! - **Idle** tasks run only when a CPU has nothing else.
//!
//! # Placement
//!
//! A task is pinned to a CPU or free. A free task that becomes runnable
//! goes back to the CPU it last ran on if that CPU is idle, and to the
//! least loaded CPU otherwise. A CPU that runs out of work takes a fair
//! task from a CPU that has some waiting; that is the only time tasks are
//! pulled across CPUs.
//!
//! # Core groups
//!
//! Tasks can be put into a [`CoreGroup`], which owns a set of CPUs that no
//! other group uses. A control task ([`start_core_allocator`]) moves CPUs
//! between groups as their load changes: a group whose tasks have to wait
//! gets another CPU, a group that leaves CPUs unused gives them back, and a
//! group below its guaranteed number takes CPUs from one above its own.
//! This is the skeleton of a core allocator in the style of Caladan; the
//! signals and the reaction time are deliberately simple.
//!
//! # Timer
//!
//! Tickless: a CPU's timer is armed only for the earliest sleeper it holds
//! and for the moment its running task has to give way to a waiting one.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod watchdog;

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use core::task::Waker;
use core::time::Duration;

use kestrel_core::cpu::{self, MAX_CPUS};
use kestrel_core::mm::{current_heap_id, in_kernel_heap};
use kestrel_core::sync::{IrqGuard, SpinLock};
use kestrel_core::task::{self, Runnable, Scheduler, Task};
use kestrel_core::time::{self, TimerHandler};

/// How long a task may run while another task of its class waits.
pub const SLICE: Duration = Duration::from_millis(3);

/// Weight of an ordinary fair task.
pub const DEFAULT_WEIGHT: u32 = 1024;
const MIN_WEIGHT: u32 = 16;
const MAX_WEIGHT: u32 = 1 << 20;

/// Highest real-time priority.
pub const MAX_PRIORITY: u8 = 99;

/// Scheduling class of a task.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Class {
    /// Runs before all fair and idle tasks.
    RealTime {
        /// 1 to [`MAX_PRIORITY`]; a higher value runs first.
        priority: u8,
        /// Whether tasks of equal priority take turns.
        round_robin: bool,
    },
    /// Shares the CPU with the other fair tasks in proportion to `weight`.
    Fair {
        /// Relative share; [`DEFAULT_WEIGHT`] for an ordinary task.
        weight: u32,
    },
    /// Runs only when nothing else wants the CPU.
    Idle,
}

impl Class {
    /// An ordinary fair task.
    pub const NORMAL: Class = Class::Fair {
        weight: DEFAULT_WEIGHT,
    };

    fn weight(self) -> i64 {
        match self {
            Class::Fair { weight } => weight.clamp(MIN_WEIGHT, MAX_WEIGHT) as i64,
            _ => DEFAULT_WEIGHT as i64,
        }
    }
}

/// What this policy keeps for each task, as the task's policy data.
pub struct SchedAttr {
    class: Class,
    pinned: Option<usize>,
    /// The core group the task belongs to, if any.
    group: Option<Arc<CoreGroup>>,
    /// How far the task was behind (positive) or ahead of (negative) its
    /// fair share when it last left a CPU, in virtual nanoseconds.
    lag: AtomicI64,
    /// Total time on a CPU, in nanoseconds.
    runtime: AtomicU64,
    /// CPU the task last ran on, or `usize::MAX`.
    last_cpu: AtomicUsize,
    /// The CPUs the task may run on, one bit per CPU index; 0 for all.
    affinity: AtomicU64,
    /// The weight of a fair task, which can change ([`set_weight`]).
    weight: AtomicU32,
    /// The timer of the task's latest sleep inside a domain. If the domain
    /// was stopped in it, nobody else stops the timer.
    asleep: SpinLock<Option<TimerId>>,
}

impl SchedAttr {
    fn new(class: Class, pinned: Option<usize>, group: Option<Arc<CoreGroup>>) -> Self {
        Self {
            class,
            pinned,
            group,
            lag: AtomicI64::new(0),
            runtime: AtomicU64::new(0),
            last_cpu: AtomicUsize::new(usize::MAX),
            affinity: AtomicU64::new(0),
            weight: AtomicU32::new(match class {
                Class::Fair { weight } => weight,
                _ => DEFAULT_WEIGHT,
            }),
            asleep: SpinLock::new(None),
        }
    }
}

/// `entry`, and then nothing of the task's left behind: a timer refers to
/// the task it wakes, and would keep it, stack and all, until the deadline.
fn ending(entry: impl FnOnce() + Send + 'static) -> impl FnOnce() + Send + 'static {
    move || {
        entry();
        falls_asleep(None);
    }
}

/// The calling task sleeps with `timer` now, or not at all: whichever it
/// slept with before inside a domain is over.
fn falls_asleep(timer: Option<TimerId>) {
    let task = Task::current();
    let Some(attr) = attr(&task) else { return };
    let before = core::mem::replace(&mut *attr.asleep.lock(), timer);
    if let Some(before) = before {
        stop_timer(before);
    }
}

/// Take a timer out of its CPU's queue, if it is still there. The hardware
/// timer stays as it is: at worst it finds nothing to do.
fn stop_timer(timer: TimerId) {
    // Dropped after the lock is released.
    let _stopped = {
        let mut cpu = POLICY.cpus[timer.cpu].lock();
        cpu.timers.remove(&timer.key)
    };
}

fn attr(task: &Task) -> Option<&SchedAttr> {
    task.data().downcast_ref::<SchedAttr>()
}

/// The core group of `task`, unless the task is pinned: pinning wins.
fn group_of(task: &Task) -> Option<&Arc<CoreGroup>> {
    attr(task)
        .filter(|attr| attr.pinned.is_none())?
        .group
        .as_ref()
}

/// CPUs set aside for a dedicated control task. Nothing that is free to
/// move runs there.
static RESERVED: AtomicU64 = AtomicU64::new(0);

/// Whether `task` may run on CPU `index`. A pinned task may run where it
/// is pinned, whatever else says. A free task stays off reserved CPUs and,
/// if it belongs to a core group, on the group's CPUs; a group that owns no
/// CPU at the moment runs wherever there is room.
fn allowed(task: &Task, index: usize) -> bool {
    if attr(task).is_some_and(|attr| attr.pinned.is_some()) {
        return true;
    }
    let affinity = attr(task).map_or(0, |attr| attr.affinity.load(Ordering::Relaxed));
    if affinity != 0 && affinity & (1 << index) == 0 {
        return false;
    }
    if RESERVED.load(Ordering::Relaxed) & (1 << index) != 0 {
        return false;
    }
    group_of(task).is_none_or(|group| {
        let cpus = group.cpus.load(Ordering::Relaxed);
        cpus == 0 || cpus & (1 << index) != 0
    })
}

/// A set of tasks with CPUs of their own.
pub struct CoreGroup {
    id: usize,
    /// CPUs the group can claim from groups that have more than theirs.
    guaranteed: usize,
    /// Most CPUs the group may hold.
    limit: usize,
    /// The CPUs the group owns, one bit per CPU index.
    cpus: AtomicU64,
    /// Tasks of the group waiting in run queues.
    queued: AtomicUsize,
    /// Tasks of the group running on a CPU.
    running: AtomicUsize,
    /// Consecutive control rounds in which tasks had to wait.
    congested_rounds: AtomicUsize,
    /// Consecutive control rounds in which owned CPUs went unused.
    idle_rounds: AtomicUsize,
}

impl CoreGroup {
    /// The CPUs the group owns right now, one bit per CPU index.
    pub fn cpus(&self) -> u64 {
        self.cpus.load(Ordering::Relaxed)
    }

    /// Number of CPUs the group owns right now.
    pub fn core_count(&self) -> usize {
        self.cpus().count_ones() as usize
    }
}

/// Class of `task`; tasks that were not started through this crate are
/// ordinary fair tasks.
fn class_of(task: &Task) -> Class {
    attr(task).map_or(Class::NORMAL, |attr| match attr.class {
        Class::Fair { .. } => Class::Fair {
            weight: attr.weight.load(Ordering::Relaxed),
        },
        class => class,
    })
}

/// Real nanoseconds as virtual nanoseconds of a task with `weight`: heavier
/// tasks age more slowly.
fn to_virtual(nanos: i64, weight: i64) -> i64 {
    nanos.saturating_mul(DEFAULT_WEIGHT as i64) / weight
}

/// A slice in virtual nanoseconds for a task with `weight`.
fn virtual_slice(weight: i64) -> i64 {
    to_virtual(SLICE.as_nanos() as i64, weight)
}

/// A timer in a CPU's queue.
struct Sleeper {
    target: Target,
    /// Set when the deadline passed. Shared with the sleeper's [`Armed`],
    /// and all that is: one in a domain that is stopped is never dropped,
    /// and would keep whatever it refers to for good.
    expired: Arc<AtomicBool>,
}

/// What a timer wakes when it expires.
enum Target {
    /// A task blocked in `park`.
    Task(Arc<Task>),
    /// A future, through its waker.
    Waker(Waker),
}

/// A CPU's timers, the earliest first: by deadline, and by a number that
/// has equal deadlines fire in insertion order.
type Timers = BTreeMap<(Duration, u64), Sleeper>;

/// A timer that is running. Dropping this stops it: a sleeper that is woken
/// early must not leave its timer behind until the deadline, because some
/// wait with a timeout for every packet and are woken early every time.
struct Armed {
    timer: TimerId,
    expired: Arc<AtomicBool>,
}

/// Names a timer, once and for all.
#[derive(Clone, Copy)]
struct TimerId {
    /// The CPU whose timer it is.
    cpu: usize,
    key: (Duration, u64),
}

impl Drop for Armed {
    fn drop(&mut self) {
        if self.expired.load(Ordering::Acquire) {
            return;
        }
        stop_timer(self.timer);
    }
}

/// A fair task waiting for a CPU.
struct FairEntry {
    task: Arc<Task>,
    weight: i64,
    /// Service received so far, in this CPU's virtual time.
    vruntime: i64,
    /// Virtual time by which the task should have had its next slice.
    deadline: i64,
}

/// The task a CPU is running, as far as the policy knows.
struct Running {
    task: Arc<Task>,
    class: Class,
    /// Virtual runtime when it was picked (fair tasks).
    vruntime: i64,
    started: Duration,
}

impl Running {
    fn ran(&self, now: Duration) -> i64 {
        now.saturating_sub(self.started).as_nanos() as i64
    }

    /// Virtual runtime including the time since it was picked.
    fn vruntime_at(&self, now: Duration) -> i64 {
        self.vruntime + to_virtual(self.ran(now), self.class.weight())
    }
}

/// What the policy keeps per CPU.
struct PerCpu {
    /// Real-time tasks by priority.
    realtime: BTreeMap<u8, VecDeque<Arc<Task>>>,
    fair: Vec<FairEntry>,
    idle: VecDeque<Arc<Task>>,
    /// Sleepers this CPU wakes.
    timers: Timers,
    running: Option<Running>,
    /// Virtual time of the fair class when it was last computed. A queue
    /// that runs empty keeps its clock, so that tasks arriving later are
    /// placed sensibly.
    clock: i64,
}

impl PerCpu {
    const fn new() -> Self {
        Self {
            realtime: BTreeMap::new(),
            fair: Vec::new(),
            idle: VecDeque::new(),
            timers: BTreeMap::new(),
            running: None,
            clock: 0,
        }
    }

    fn waiting(&self) -> usize {
        self.realtime.values().map(VecDeque::len).sum::<usize>() + self.fair.len() + self.idle.len()
    }

    fn top_realtime(&self) -> Option<u8> {
        self.realtime.keys().next_back().copied()
    }

    /// Virtual time of the fair class: the weighted average of the virtual
    /// runtimes of all fair tasks on this CPU, running one included. A task
    /// below it has had less than its share.
    fn virtual_time(&mut self, now: Duration) -> i64 {
        let mut weights = 0i128;
        let mut sum = 0i128;
        for entry in &self.fair {
            weights += entry.weight as i128;
            sum += entry.weight as i128 * entry.vruntime as i128;
        }
        if let Some(running) = &self.running
            && matches!(running.class, Class::Fair { .. })
        {
            let weight = running.class.weight() as i128;
            weights += weight;
            sum += weight * running.vruntime_at(now) as i128;
        }
        if weights > 0 {
            self.clock = self.clock.max((sum / weights) as i64);
        }
        self.clock
    }

    /// Charge the running task for the time it had and forget it. Called
    /// when the CPU is about to run something else.
    fn account(&mut self, now: Duration) {
        let clock = self.virtual_time(now);
        let Some(running) = self.running.take() else {
            return;
        };
        if let Some(group) = group_of(&running.task) {
            group.running.fetch_sub(1, Ordering::Relaxed);
        }
        let Some(attr) = attr(&running.task) else {
            return;
        };
        attr.runtime
            .fetch_add(running.ran(now) as u64, Ordering::Relaxed);
        if matches!(running.class, Class::Fair { .. }) {
            let slice = virtual_slice(running.class.weight());
            // Unused credit is capped at one slice so that a long sleep
            // does not buy a long burst; debt is capped likewise.
            let lag = (clock - running.vruntime_at(now)).clamp(-slice, slice);
            attr.lag.store(lag, Ordering::Relaxed);
        }
    }

    /// Queue `task`, which became runnable for the reason `why`.
    fn queue(&mut self, task: Arc<Task>, why: Runnable, now: Duration) {
        match class_of(&task) {
            Class::RealTime { priority, .. } => {
                let queue = self
                    .realtime
                    .entry(priority.clamp(1, MAX_PRIORITY))
                    .or_default();
                // A preempted task keeps its place at the head of its
                // priority; everything else joins at the back.
                if why == Runnable::Preempted {
                    queue.push_front(task);
                } else {
                    queue.push_back(task);
                }
            }
            class @ Class::Fair { .. } => {
                if let Some(group) = group_of(&task) {
                    group.queued.fetch_add(1, Ordering::Relaxed);
                }
                let weight = class.weight();
                let slice = virtual_slice(weight);
                let clock = self.virtual_time(now);
                let lag = match why {
                    // Giving up the CPU counts as having used the slice.
                    Runnable::Yielded => -slice,
                    _ => attr(&task).map_or(0, |attr| attr.lag.load(Ordering::Relaxed)),
                };
                let vruntime = clock - lag;
                self.fair.push(FairEntry {
                    task,
                    weight,
                    vruntime,
                    deadline: vruntime + slice,
                });
            }
            Class::Idle => self.idle.push_back(task),
        }
    }

    /// Take the task that should run next off the queues.
    fn take_next(&mut self, now: Duration) -> Option<Running> {
        if let Some(priority) = self.top_realtime() {
            let queue = self.realtime.get_mut(&priority)?;
            let task = queue.pop_front()?;
            if queue.is_empty() {
                self.realtime.remove(&priority);
            }
            let class = class_of(&task);
            return Some(Running {
                task,
                class,
                vruntime: 0,
                started: now,
            });
        }
        if !self.fair.is_empty() {
            let clock = self.virtual_time(now);
            // Earliest deadline among the tasks that are not ahead of their
            // share; if rounding leaves none eligible, the one furthest
            // behind.
            let best = self
                .fair
                .iter()
                .enumerate()
                .filter(|(_, entry)| entry.vruntime <= clock)
                .min_by_key(|(_, entry)| (entry.deadline, entry.vruntime))
                .or_else(|| {
                    self.fair
                        .iter()
                        .enumerate()
                        .min_by_key(|(_, entry)| entry.vruntime)
                })
                .map(|(index, _)| index)?;
            let entry = self.fair.swap_remove(best);
            left_queue(&entry.task);
            let class = class_of(&entry.task);
            return Some(Running {
                task: entry.task,
                class,
                vruntime: entry.vruntime,
                started: now,
            });
        }
        let task = self.idle.pop_front()?;
        Some(Running {
            task,
            class: Class::Idle,
            vruntime: 0,
            started: now,
        })
    }

    /// A fair task whose slice ran out competes with the waiting ones, as
    /// if it had been queued again: it carries on, with a new slice, if it
    /// has not had more than its share (it is eligible) and its next
    /// deadline comes before every eligible waiting task's. Without this,
    /// two fair tasks would take strict turns whatever their weights.
    /// Returns whether it carries on.
    fn renew_running(&mut self, now: Duration) -> bool {
        if !self.realtime.is_empty() {
            return false;
        }
        let clock = self.virtual_time(now);
        let Some(running) = self.running.as_mut() else {
            return false;
        };
        let Class::Fair { .. } = running.class else {
            return false;
        };
        let vruntime = running.vruntime_at(now);
        let deadline = vruntime + virtual_slice(running.class.weight());
        let rival = self
            .fair
            .iter()
            .filter(|entry| entry.vruntime <= clock)
            .map(|entry| entry.deadline)
            .min();
        if vruntime > clock || rival.is_some_and(|rival| rival < deadline) {
            return false;
        }
        if let Some(attr) = attr(&running.task) {
            attr.runtime
                .fetch_add(running.ran(now) as u64, Ordering::Relaxed);
        }
        running.vruntime = vruntime;
        running.started = now;
        true
    }

    /// Whether a task that could carry on should hand the CPU to a waiting
    /// one: only to its own class or a higher one. A real-time task that
    /// yields does not make room for lower priorities, and a fair task
    /// does not make room for idle-class tasks.
    fn worth_switching(&self) -> bool {
        match self.running.as_ref().map(|running| running.class) {
            Some(Class::RealTime { priority, .. }) => {
                self.top_realtime().is_some_and(|top| top >= priority)
            }
            Some(Class::Fair { .. }) => !self.realtime.is_empty() || !self.fair.is_empty(),
            Some(Class::Idle) | None => self.waiting() > 0,
        }
    }

    /// When the running task has to give way to a waiting one: a time that
    /// has passed means right away, `None` means not at all.
    fn preempt_at(&self) -> Option<Duration> {
        let Some(running) = self.running.as_ref() else {
            // Either the CPU is idle, and its idle task picks the waiting
            // task up by itself, or it runs a task this policy never
            // picked (the first task of the system), which then gives way.
            return (self.waiting() > 0).then_some(Duration::ZERO);
        };
        let slice_end = running.started + SLICE;
        match running.class {
            Class::RealTime {
                priority,
                round_robin,
            } => match self.top_realtime()? {
                top if top > priority => Some(Duration::ZERO),
                top if top == priority && round_robin => Some(slice_end),
                _ => None,
            },
            Class::Fair { .. } => {
                if !self.realtime.is_empty() {
                    Some(Duration::ZERO)
                } else {
                    (!self.fair.is_empty()).then_some(slice_end)
                }
            }
            Class::Idle => {
                if !self.realtime.is_empty() || !self.fair.is_empty() {
                    Some(Duration::ZERO)
                } else {
                    (!self.idle.is_empty()).then_some(slice_end)
                }
            }
        }
    }

    /// When this CPU's timer has to fire next, if at all. With
    /// `switching`, a preemption that is already due is assumed to happen
    /// right after this call, so the next one is a slice away.
    fn next_deadline(&self, now: Duration, switching: bool) -> Option<Duration> {
        let sleeper = self.timers.first_key_value().map(|(key, _)| key.0);
        let preempt = self.preempt_at().map(|at| {
            if at <= now && switching {
                now + SLICE
            } else {
                at.max(now)
            }
        });
        match (sleeper, preempt) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

/// The policy: per-CPU queues in three classes, with sleep timers.
pub struct Policy {
    cpus: [SpinLock<PerCpu>; MAX_CPUS],
    /// Tasks on each CPU, running one included; readable without its lock.
    load: [AtomicUsize; MAX_CPUS],
    /// Rotates the starting point when looking for the least loaded CPU.
    next_cpu: AtomicUsize,
    next_sequence: AtomicU64,
}

impl Policy {
    const fn new() -> Self {
        Self {
            cpus: [const { SpinLock::new(PerCpu::new()) }; MAX_CPUS],
            load: [const { AtomicUsize::new(0) }; MAX_CPUS],
            next_cpu: AtomicUsize::new(0),
            next_sequence: AtomicU64::new(0),
        }
    }

    fn update_load(&self, index: usize, cpu: &PerCpu) {
        let load = cpu.waiting() + usize::from(cpu.running.is_some());
        self.load[index].store(load, Ordering::Relaxed);
    }

    /// The CPU a newly runnable task should go to.
    fn cpu_for(&self, task: &Task) -> usize {
        let online = cpu::online_count().max(1);
        let attr = attr(task);
        if let Some(pinned) = attr.and_then(|attr| attr.pinned)
            && pinned < online
        {
            return pinned;
        }
        // Back to where its cache is warm, if nothing is in the way there.
        let last = attr.map_or(usize::MAX, |attr| attr.last_cpu.load(Ordering::Relaxed));
        if last < online && allowed(task, last) && self.load[last].load(Ordering::Relaxed) == 0 {
            return last;
        }
        let start = self.next_cpu.fetch_add(1, Ordering::Relaxed);
        let least_loaded = |candidates: &dyn Fn(usize) -> bool| {
            (0..online)
                .map(|offset| (start + offset) % online)
                .filter(|&index| candidates(index))
                .min_by_key(|&index| self.load[index].load(Ordering::Relaxed))
        };
        let reserved = RESERVED.load(Ordering::Relaxed);
        let affinity = attr.map_or(0, |attr| attr.affinity.load(Ordering::Relaxed));
        let within = |index: usize| affinity == 0 || affinity & (1 << index) != 0;
        least_loaded(&|index| allowed(task, index))
            .or_else(|| least_loaded(&|index| within(index) && reserved & (1 << index) == 0))
            .or_else(|| least_loaded(&|index| reserved & (1 << index) == 0))
            .unwrap_or(0)
    }

    /// Take a fair task that is free to move from the CPU with the most
    /// waiting tasks. Returns it with its lag recorded.
    fn steal(&self, thief: usize, now: Duration) -> Option<Arc<Task>> {
        let online = cpu::online_count();
        let victim = (0..online)
            .filter(|&index| index != thief)
            .max_by_key(|&index| self.load[index].load(Ordering::Relaxed))
            .filter(|&index| self.load[index].load(Ordering::Relaxed) >= 2)?;
        let mut cpu = self.cpus[victim].lock();
        let clock = cpu.virtual_time(now);
        // The task that would wait longest there gains most from moving.
        let index = cpu
            .fair
            .iter()
            .enumerate()
            .filter(|(_, entry)| attr(&entry.task).is_none_or(|attr| attr.pinned.is_none()))
            .filter(|(_, entry)| allowed(&entry.task, thief))
            .max_by_key(|(_, entry)| entry.deadline)
            .map(|(index, _)| index)?;
        let entry = cpu.fair.swap_remove(index);
        left_queue(&entry.task);
        if let Some(attr) = attr(&entry.task) {
            let slice = virtual_slice(entry.weight);
            attr.lag.store(
                (clock - entry.vruntime).clamp(-slice, slice),
                Ordering::Relaxed,
            );
        }
        self.update_load(victim, &cpu);
        Some(entry.task)
    }

    /// Take the waiting fair and idle-class tasks that `leaving` selects
    /// off CPU `index` and queue them again, so that placement finds them
    /// a CPU they are allowed on.
    fn move_away(&self, index: usize, leaving: &dyn Fn(&Task) -> bool) {
        let now = time::now();
        let mut moved = Vec::new();
        {
            let mut cpu = self.cpus[index].lock();
            let clock = cpu.virtual_time(now);
            let mut position = 0;
            while position < cpu.fair.len() {
                if !leaving(&cpu.fair[position].task) {
                    position += 1;
                    continue;
                }
                let entry = cpu.fair.swap_remove(position);
                left_queue(&entry.task);
                if let Some(attr) = attr(&entry.task) {
                    let slice = virtual_slice(entry.weight);
                    attr.lag.store(
                        (clock - entry.vruntime).clamp(-slice, slice),
                        Ordering::Relaxed,
                    );
                }
                moved.push(entry.task);
            }
            let mut staying = VecDeque::new();
            while let Some(task) = cpu.idle.pop_front() {
                if leaving(&task) {
                    moved.push(task);
                } else {
                    staying.push_back(task);
                }
            }
            cpu.idle = staying;
            self.update_load(index, &cpu);
        }
        for task in moved {
            self.enqueue(task, Runnable::Woken);
        }
    }

    /// Put a sleeper on the calling CPU's timer queue.
    fn add_timer(&self, deadline: Duration, target: Target) -> Armed {
        // From the kernel's heap, whoever sleeps: a domain that is stopped
        // in its sleep takes its heap with it but leaves the timer, which
        // the interrupt still marks as expired.
        let expired = in_kernel_heap(|| Arc::new(AtomicBool::new(false)));
        let sleeper = Sleeper {
            target,
            expired: expired.clone(),
        };
        let key = (deadline, self.next_sequence.fetch_add(1, Ordering::Relaxed));
        // Queueing and arming must happen on one CPU.
        let _irq = IrqGuard::new();
        let index = cpu::current_id();
        let next = {
            let mut cpu = self.cpus[index].lock();
            cpu.timers.insert(key, sleeper);
            cpu.next_deadline(time::now(), false)
        };
        time::arm(next);
        Armed {
            timer: TimerId { cpu: index, key },
            expired,
        }
    }
}

impl Scheduler for Policy {
    fn enqueue(&self, task: Arc<Task>, why: Runnable) {
        let target = self.cpu_for(&task);
        let _irq = IrqGuard::new();
        let now = time::now();
        let (next, crowded) = {
            let mut cpu = self.cpus[target].lock();
            cpu.queue(task, why, now);
            self.update_load(target, &cpu);
            (cpu.next_deadline(now, false), cpu.running.is_some())
        };
        if target == cpu::current_id() {
            // The running task may now have to give way: at once if the
            // deadline has passed, which the timer turns into an interrupt.
            time::arm(next);
        } else {
            // The target may be halted, or running with its timer off.
            // The interrupt makes it ask `fired` for a new deadline.
            cpu::kick(target);
        }
        if crowded {
            // The task has to wait there. A CPU with nothing to do can
            // come and take it.
            let idle = (0..cpu::online_count())
                .find(|&index| index != target && self.load[index].load(Ordering::Relaxed) == 0);
            if let Some(idle) = idle {
                cpu::kick(idle);
            }
        }
    }

    fn pick_next(&self, index: usize, current_continues: bool) -> Option<Arc<Task>> {
        let now = time::now();
        let slot = self.cpus.get(index)?;
        {
            let mut cpu = slot.lock();
            if current_continues
                && cpu
                    .running
                    .as_ref()
                    .is_some_and(|running| allowed(&running.task, index))
                && cpu.renew_running(now)
            {
                // Its new slice ends later than the timer was set for.
                time::arm(cpu.next_deadline(now, false));
                return None;
            }
            if current_continues && !cpu.worth_switching() {
                // The running task carries on, unless its core group has
                // lost this CPU: then it is charged now and the core is
                // told (through `must_leave`) to take it off.
                if cpu
                    .running
                    .as_ref()
                    .is_some_and(|running| !allowed(&running.task, index))
                {
                    cpu.account(now);
                    self.update_load(index, &cpu);
                }
                return None;
            }
            cpu.account(now);
            if let Some(running) = cpu.take_next(now) {
                let task = running.task.clone();
                started(&task);
                cpu.running = Some(running);
                self.update_load(index, &cpu);
                if let Some(attr) = attr(&task) {
                    attr.last_cpu.store(index, Ordering::Relaxed);
                }
                return Some(task);
            }
            self.update_load(index, &cpu);
        }
        // The CPU is about to go idle. Look elsewhere, holding one CPU's
        // lock at a time.
        let task = self.steal(index, now)?;
        let mut cpu = slot.lock();
        let class = class_of(&task);
        let lag = attr(&task).map_or(0, |attr| attr.lag.load(Ordering::Relaxed));
        let vruntime = cpu.virtual_time(now) - lag;
        started(&task);
        cpu.running = Some(Running {
            task: task.clone(),
            class,
            vruntime,
            started: now,
        });
        self.update_load(index, &cpu);
        if let Some(attr) = attr(&task) {
            attr.last_cpu.store(index, Ordering::Relaxed);
        }
        Some(task)
    }

    fn tick(&self, index: usize, current: &Arc<Task>) -> bool {
        let Some(cpu) = self.cpus.get(index) else {
            return false;
        };
        // A task whose core group no longer owns this CPU has to go.
        if !allowed(current, index) {
            return true;
        }
        let cpu = cpu.lock();
        cpu.preempt_at().is_some_and(|at| at <= time::now())
    }

    fn must_leave(&self, index: usize, current: &Arc<Task>) -> bool {
        !allowed(current, index)
    }
}

impl TimerHandler for Policy {
    fn fired(&self, index: usize, now: Duration) -> Option<Duration> {
        let cpu = self.cpus.get(index)?;
        // Waking a sleeper queues it, possibly on this CPU, which takes
        // this lock again: collect first, wake after releasing it.
        let mut due = Vec::new();
        {
            let mut cpu = cpu.lock();
            while let Some(first) = cpu.timers.first_entry()
                && first.key().0 <= now
            {
                due.push(first.remove());
            }
        }
        for sleeper in due {
            sleeper.expired.store(true, Ordering::Release);
            match &sleeper.target {
                Target::Task(task) => task.unpark(),
                Target::Waker(waker) => waker.wake_by_ref(),
            }
        }
        // The core asks `tick` right after this and switches if a
        // preemption is due.
        cpu.lock().next_deadline(now, true)
    }
}

/// A fair task of a core group left a run queue.
fn left_queue(task: &Task) {
    if let Some(group) = group_of(task) {
        group.queued.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A task of a core group was given a CPU.
fn started(task: &Task) {
    if let Some(group) = group_of(task) {
        group.running.fetch_add(1, Ordering::Relaxed);
    }
}

static POLICY: Policy = Policy::new();

/// Register this policy with the core. Call once, early in kernel main.
/// Returns `false` if another policy was registered first.
pub fn init() -> bool {
    task::set_scheduler(&POLICY) && time::set_timer_handler(&POLICY)
}

/// Let `task` run only on the CPUs in `cpus`, one bit per CPU index (0:
/// on any). If it is on a CPU outside them it moves: at once if it is the
/// calling task, otherwise at the interrupt this sends to its CPU. False
/// for a task this policy did not start, which is left alone.
pub fn set_affinity(task: &Arc<Task>, cpus: u64) -> bool {
    let Some(attr) = attr(task) else {
        return false;
    };
    attr.affinity.store(cpus, Ordering::Relaxed);
    if Arc::ptr_eq(&Task::current(), task) {
        if !allowed(task, cpu::current_id()) {
            task::yield_now();
        }
    } else {
        // Running: its CPU's interrupt has the policy look at it. Waiting
        // in a queue it may no longer use: taken out and queued again.
        task.kick();
        for index in 0..cpu::online_count() {
            if !allowed(task, index) {
                POLICY.move_away(index, &|queued| core::ptr::eq(queued, &**task));
            }
        }
    }
    true
}

/// Start an ordinary task with the scheduling of `parent` (its class,
/// weight and CPU affinity, not its pinning or core group), as a new
/// thread or process of a program starts with its parent's. Returns
/// `None` if out of memory.
pub fn spawn_like(
    name: &str,
    parent: &Task,
    entry: impl FnOnce() + Send + 'static,
) -> Option<Arc<Task>> {
    let attr = SchedAttr::new(class_of(parent), None, None);
    attr.affinity.store(affinity(parent), Ordering::Relaxed);
    Task::spawn(name, Box::new(attr), ending(entry))
}

/// The CPUs `task` may run on, as [`set_affinity`] set them (0: any).
pub fn affinity(task: &Task) -> u64 {
    attr(task).map_or(0, |attr| attr.affinity.load(Ordering::Relaxed))
}

/// Give a fair task a new weight ([`DEFAULT_WEIGHT`] is an ordinary
/// task's), which counts from its next turn on a CPU. False for a task of
/// another class or one this policy did not start.
pub fn set_weight(task: &Task, weight: u32) -> bool {
    match attr(task) {
        Some(attr) if matches!(attr.class, Class::Fair { .. }) => {
            attr.weight
                .store(weight.clamp(MIN_WEIGHT, MAX_WEIGHT), Ordering::Relaxed);
            true
        }
        _ => false,
    }
}

/// Start a task of `class`, pinned to `cpu` or free to run anywhere.
/// Returns `None` if out of memory.
pub fn spawn_with(
    name: &str,
    class: Class,
    cpu: Option<usize>,
    entry: impl FnOnce() + Send + 'static,
) -> Option<Arc<Task>> {
    Task::spawn(
        name,
        Box::new(SchedAttr::new(class, cpu, None)),
        ending(entry),
    )
}

/// Start an ordinary task as a member of `group`. It runs only on CPUs the
/// group owns. Returns `None` if out of memory.
pub fn spawn_in(
    group: &Arc<CoreGroup>,
    name: &str,
    entry: impl FnOnce() + Send + 'static,
) -> Option<Arc<Task>> {
    let attr = SchedAttr::new(Class::NORMAL, None, Some(group.clone()));
    Task::spawn(name, Box::new(attr), ending(entry))
}

/// Start an ordinary task that may run on any CPU. Returns `None` if out
/// of memory.
pub fn spawn(name: &str, entry: impl FnOnce() + Send + 'static) -> Option<Arc<Task>> {
    spawn_with(name, Class::NORMAL, None, entry)
}

/// Start an ordinary task that runs only on CPU `cpu`. Returns `None` if
/// out of memory.
pub fn spawn_on(
    cpu: usize,
    name: &str,
    entry: impl FnOnce() + Send + 'static,
) -> Option<Arc<Task>> {
    spawn_with(name, Class::NORMAL, Some(cpu), entry)
}

/// Time `task` has spent on a CPU, up to the last time it was switched
/// out. Zero for tasks that were not started through this crate.
pub fn runtime(task: &Task) -> Duration {
    attr(task).map_or(Duration::ZERO, |attr| {
        Duration::from_nanos(attr.runtime.load(Ordering::Relaxed))
    })
}

/// A timer that wakes the calling task.
fn wake_me_at(deadline: Duration) -> Armed {
    let timer = POLICY.add_timer(deadline, Target::Task(Task::current()));
    // Only code in a domain is stopped in its sleep.
    if current_heap_id().is_some() {
        falls_asleep(Some(timer.timer));
    }
    timer
}

/// Block the calling task until `deadline`, a point in time as
/// [`time::now`] counts it.
pub fn sleep_until(deadline: Duration) {
    if time::now() >= deadline {
        return;
    }
    let timer = wake_me_at(deadline);
    while !timer.expired.load(Ordering::Acquire) {
        task::park();
    }
}

/// Block the calling task for at least `duration`.
pub fn sleep(duration: Duration) {
    sleep_until(time::now().saturating_add(duration));
}

/// Block the calling task until it is unparked or `timeout` has passed.
/// Returns `true` if it was unparked and `false` if the time ran out.
///
/// Like [`task::park`] this can return `true` without a matching unpark;
/// callers re-check their condition.
pub fn park_timeout(timeout: Duration) -> bool {
    let timer = wake_me_at(time::now().saturating_add(timeout));
    task::park();
    // Dropping the timer stops it if the task was woken early.
    !timer.expired.load(Ordering::Acquire)
}

/// A timer that will wake a future's waker. Dropping it stops it.
pub struct Alarm {
    _timer: Armed,
}

/// Wake `waker` at `deadline`, a point in time as [`time::now`] counts it.
/// This is the timer for futures; the waker is called from interrupt
/// context and must not block.
#[must_use = "dropping the alarm stops it"]
pub fn wake_at(deadline: Duration, waker: Waker) -> Alarm {
    Alarm {
        _timer: POLICY.add_timer(deadline, Target::Waker(waker)),
    }
}

/// How many timers are running, over all CPUs.
pub fn timers() -> usize {
    POLICY.cpus.iter().map(|cpu| cpu.lock().timers.len()).sum()
}

/// Control rounds a group must be short of CPUs before it gets another.
const CONGESTED_ROUNDS: usize = 2;
/// Control rounds a group must leave CPUs unused before it loses one.
const IDLE_ROUNDS: usize = 5;

/// Which group owns which CPU, and the control task's state.
struct CoreAllocator {
    groups: SpinLock<Vec<Arc<CoreGroup>>>,
    /// Identifier of the group that owns each CPU, 0 for none, or
    /// `CONTROL_CORE` for the dedicated control CPU.
    owners: [AtomicUsize; MAX_CPUS],
    next_id: AtomicUsize,
    running: AtomicBool,
    /// Counts starts, so that a control task that was told to stop does
    /// not carry on when another one is started right after.
    epoch: AtomicU64,
    /// Control rounds completed since boot.
    rounds: AtomicU64,
}

/// Owner mark of a CPU that runs nothing but the control task.
const CONTROL_CORE: usize = usize::MAX;

static ALLOCATOR: CoreAllocator = CoreAllocator {
    groups: SpinLock::new(Vec::new()),
    owners: [const { AtomicUsize::new(0) }; MAX_CPUS],
    next_id: AtomicUsize::new(1),
    running: AtomicBool::new(false),
    epoch: AtomicU64::new(0),
    rounds: AtomicU64::new(0),
};

impl CoreAllocator {
    /// A CPU nobody owns. The highest index first: CPU 0 takes the device
    /// interrupts and, without a dedicated control CPU, runs the control
    /// task, so it is handed out last.
    fn free_cpu(&self) -> Option<usize> {
        (0..cpu::online_count())
            .rev()
            .find(|&index| self.owners[index].load(Ordering::Relaxed) == 0)
    }

    fn grant(&self, group: &CoreGroup, index: usize) {
        self.owners[index].store(group.id, Ordering::Relaxed);
        group.cpus.fetch_or(1 << index, Ordering::Relaxed);
        // The CPU may be idle: have it look for the group's waiting tasks.
        cpu::kick(index);
    }

    fn revoke(&self, group: &CoreGroup, index: usize) {
        group.cpus.fetch_and(!(1 << index), Ordering::Relaxed);
        self.owners[index].store(0, Ordering::Relaxed);
        // The group's tasks waiting on that CPU go back through placement,
        // which now sends them elsewhere.
        POLICY.move_away(index, &|task| {
            group_of(task).is_some_and(|other| other.id == group.id)
        });
        // A task of the group that is running there is taken off by the
        // interrupt: `tick` asks for its preemption and `must_leave`
        // keeps it from carrying on.
        cpu::kick(index);
    }

    /// A CPU of `group` that is not running one of its tasks.
    fn unused_cpu(&self, group: &CoreGroup) -> Option<usize> {
        let cpus = group.cpus();
        (0..cpu::online_count())
            .rev()
            .filter(|index| cpus & (1 << index) != 0)
            .find(|&index| {
                let cpu = POLICY.cpus[index].lock();
                !cpu.running.as_ref().is_some_and(|running| {
                    group_of(&running.task).is_some_and(|other| other.id == group.id)
                })
            })
    }

    /// One control round: look at every group and move at most one CPU
    /// per group.
    fn rebalance(&self) {
        let groups = self.groups.lock().clone();
        let online = cpu::online_count();
        for group in &groups {
            let have = group.core_count();
            let queued = group.queued.load(Ordering::Relaxed);
            let running = group.running.load(Ordering::Relaxed);
            // Waiting tasks, or work but no CPU of its own: short of CPUs.
            if queued > 0 || (have == 0 && running > 0) {
                group.idle_rounds.store(0, Ordering::Relaxed);
                if group.congested_rounds.fetch_add(1, Ordering::Relaxed) + 1 < CONGESTED_ROUNDS {
                    continue;
                }
                group.congested_rounds.store(0, Ordering::Relaxed);
                if have >= group.limit.min(online) {
                    continue;
                }
                if let Some(index) = self.free_cpu() {
                    self.grant(group, index);
                } else if have < group.guaranteed {
                    // Nothing is free, but this group is owed a CPU: take
                    // one from the group furthest above its own guarantee.
                    let donor = groups
                        .iter()
                        .filter(|other| other.core_count() > other.guaranteed.max(1))
                        .max_by_key(|other| other.core_count() - other.guaranteed);
                    if let Some(donor) = donor
                        && let Some(index) = self.unused_cpu(donor).or_else(|| {
                            let cpus = donor.cpus();
                            (0..online).rev().find(|index| cpus & (1 << index) != 0)
                        })
                    {
                        self.revoke(donor, index);
                        self.grant(group, index);
                    }
                }
            } else if running < have {
                group.congested_rounds.store(0, Ordering::Relaxed);
                if group.idle_rounds.fetch_add(1, Ordering::Relaxed) + 1 < IDLE_ROUNDS {
                    continue;
                }
                group.idle_rounds.store(0, Ordering::Relaxed);
                // A group keeps one CPU so that its next task has a home.
                if have > 1
                    && let Some(index) = self.unused_cpu(group)
                {
                    self.revoke(group, index);
                }
            } else {
                group.congested_rounds.store(0, Ordering::Relaxed);
                group.idle_rounds.store(0, Ordering::Relaxed);
            }
        }
    }
}

/// Create a core group. It can always get `guaranteed` CPUs when it has
/// work for them, taking them from groups above their own guarantee if
/// need be, and never holds more than `limit`. It starts with one CPU if
/// one is free.
pub fn create_group(guaranteed: usize, limit: usize) -> Arc<CoreGroup> {
    let group = Arc::new(CoreGroup {
        id: ALLOCATOR.next_id.fetch_add(1, Ordering::Relaxed),
        guaranteed,
        limit: limit.max(1),
        cpus: AtomicU64::new(0),
        queued: AtomicUsize::new(0),
        running: AtomicUsize::new(0),
        congested_rounds: AtomicUsize::new(0),
        idle_rounds: AtomicUsize::new(0),
    });
    let mut groups = ALLOCATOR.groups.lock();
    if let Some(index) = ALLOCATOR.free_cpu() {
        ALLOCATOR.owners[index].store(group.id, Ordering::Relaxed);
        group.cpus.fetch_or(1 << index, Ordering::Relaxed);
    }
    groups.push(group.clone());
    group
}

/// Dissolve a core group: its CPUs become free. Tasks still in the group
/// then run wherever there is room.
pub fn remove_group(group: &Arc<CoreGroup>) {
    ALLOCATOR.groups.lock().retain(|other| other.id != group.id);
    let cpus = group.cpus.swap(0, Ordering::Relaxed);
    for index in (0..MAX_CPUS).filter(|index| cpus & (1 << index) != 0) {
        ALLOCATOR.owners[index].store(0, Ordering::Relaxed);
    }
}

/// Start the control task that moves CPUs between core groups, running a
/// round every `interval`. It is a real-time task on CPU 0 that sleeps
/// between rounds, so it shares that CPU with other work and cannot react
/// faster than about a millisecond. Returns `false` if a control task is
/// already running or this one could not be started.
pub fn start_core_allocator(interval: Duration) -> bool {
    if ALLOCATOR.running.swap(true, Ordering::AcqRel) {
        return false;
    }
    let epoch = ALLOCATOR.epoch.fetch_add(1, Ordering::AcqRel) + 1;
    let class = Class::RealTime {
        priority: MAX_PRIORITY,
        round_robin: false,
    };
    let control = spawn_with("core allocator", class, Some(0), move || {
        while ALLOCATOR.in_charge(epoch) {
            sleep(interval);
            ALLOCATOR.rebalance();
            ALLOCATOR.rounds.fetch_add(1, Ordering::Relaxed);
        }
    });
    if control.is_none() {
        ALLOCATOR.running.store(false, Ordering::Release);
    }
    control.is_some()
}

/// Start the control task on a CPU of its own. It never sleeps: it polls
/// the clock and runs a round every `interval`, which can be as short as
/// some microseconds. That CPU does nothing else from then on: tasks that
/// are free to move are taken off it and kept off, and no core group can
/// own it. A task pinned to it would starve, so pick a CPU nothing is
/// pinned to.
///
/// Returns `false` if a control task is already running, if `control_cpu`
/// is not an online CPU, if it is the only one, or if the task could not
/// be started.
pub fn start_dedicated_core_allocator(control_cpu: usize, interval: Duration) -> bool {
    let online = cpu::online_count();
    if control_cpu >= online || online < 2 || ALLOCATOR.running.swap(true, Ordering::AcqRel) {
        return false;
    }
    let epoch = ALLOCATOR.epoch.fetch_add(1, Ordering::AcqRel) + 1;
    let class = Class::RealTime {
        priority: MAX_PRIORITY,
        round_robin: false,
    };
    let control = spawn_with("core allocator", class, Some(control_cpu), move || {
        let mut next = time::now() + interval;
        while ALLOCATOR.in_charge(epoch) {
            while time::now() < next {
                core::hint::spin_loop();
            }
            // If a round ran long, do not try to catch up.
            next = (next + interval).max(time::now());
            ALLOCATOR.rebalance();
            ALLOCATOR.rounds.fetch_add(1, Ordering::Relaxed);
        }
        RESERVED.fetch_and(!(1 << control_cpu), Ordering::Relaxed);
        ALLOCATOR.owners[control_cpu].store(0, Ordering::Relaxed);
    });
    if control.is_none() {
        ALLOCATOR.running.store(false, Ordering::Release);
        return false;
    }
    // Clear the CPU: take it from a group that owns it, keep free tasks
    // off it, and move away what is waiting or running there.
    let owner = ALLOCATOR.owners[control_cpu].swap(CONTROL_CORE, Ordering::Relaxed);
    if owner != 0 {
        let groups = ALLOCATOR.groups.lock().clone();
        if let Some(group) = groups.iter().find(|group| group.id == owner) {
            group.cpus.fetch_and(!(1 << control_cpu), Ordering::Relaxed);
        }
    }
    RESERVED.fetch_or(1 << control_cpu, Ordering::Relaxed);
    POLICY.move_away(control_cpu, &|task| !allowed(task, control_cpu));
    cpu::kick(control_cpu);
    true
}

/// Control rounds completed since boot, by any control task.
pub fn core_allocator_rounds() -> u64 {
    ALLOCATOR.rounds.load(Ordering::Relaxed)
}

/// Stop the control task after its current round. Groups keep the CPUs
/// they own at that moment.
pub fn stop_core_allocator() {
    ALLOCATOR.running.store(false, Ordering::Release);
}

impl CoreAllocator {
    /// Whether the control task started as number `epoch` should go on.
    fn in_charge(&self, epoch: u64) -> bool {
        self.running.load(Ordering::Acquire) && self.epoch.load(Ordering::Acquire) == epoch
    }
}
