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
//! # Timer
//!
//! Tickless: a CPU's timer is armed only for the earliest sleeper it holds
//! and for the moment its running task has to give way to a waiting one.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BinaryHeap, VecDeque};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cmp::Ordering as CmpOrdering;
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering};
use core::task::Waker;
use core::time::Duration;

use kestrel_core::cpu::{self, MAX_CPUS};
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
    /// How far the task was behind (positive) or ahead of (negative) its
    /// fair share when it last left a CPU, in virtual nanoseconds.
    lag: AtomicI64,
    /// Total time on a CPU, in nanoseconds.
    runtime: AtomicU64,
    /// CPU the task last ran on, or `usize::MAX`.
    last_cpu: AtomicUsize,
}

impl SchedAttr {
    fn new(class: Class, pinned: Option<usize>) -> Self {
        Self {
            class,
            pinned,
            lag: AtomicI64::new(0),
            runtime: AtomicU64::new(0),
            last_cpu: AtomicUsize::new(usize::MAX),
        }
    }
}

fn attr(task: &Task) -> Option<&SchedAttr> {
    task.data().downcast_ref::<SchedAttr>()
}

/// Class of `task`; tasks that were not started through this crate are
/// ordinary fair tasks.
fn class_of(task: &Task) -> Class {
    attr(task).map_or(Class::NORMAL, |attr| attr.class)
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

/// A sleeping task and what became of its sleep.
struct Sleeper {
    target: Target,
    /// Set when the deadline passed.
    expired: AtomicBool,
    /// Set by a sleeper that was woken early and no longer cares.
    cancelled: AtomicBool,
}

/// What a timer wakes when it expires.
enum Target {
    /// A task blocked in `park`.
    Task(Arc<Task>),
    /// A future, through its waker.
    Waker(Waker),
}

struct Timer {
    deadline: Duration,
    /// Breaks ties so that equal deadlines fire in insertion order.
    sequence: u64,
    sleeper: Arc<Sleeper>,
}

impl PartialEq for Timer {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == CmpOrdering::Equal
    }
}

impl Eq for Timer {}

impl PartialOrd for Timer {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for Timer {
    /// Reversed, so that the heap's maximum is the earliest deadline.
    fn cmp(&self, other: &Self) -> CmpOrdering {
        (other.deadline, other.sequence).cmp(&(self.deadline, self.sequence))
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
    timers: BinaryHeap<Timer>,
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
            timers: BinaryHeap::new(),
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
        let sleeper = self.timers.peek().map(|timer| timer.deadline);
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
        if last < online && self.load[last].load(Ordering::Relaxed) == 0 {
            return last;
        }
        let start = self.next_cpu.fetch_add(1, Ordering::Relaxed);
        (0..online)
            .map(|offset| (start + offset) % online)
            .min_by_key(|&index| self.load[index].load(Ordering::Relaxed))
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
            .max_by_key(|(_, entry)| entry.deadline)
            .map(|(index, _)| index)?;
        let entry = cpu.fair.swap_remove(index);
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

    /// Put a sleeper on the calling CPU's timer queue.
    fn add_timer(&self, deadline: Duration, target: Target) -> Arc<Sleeper> {
        let sleeper = Arc::new(Sleeper {
            target,
            expired: AtomicBool::new(false),
            cancelled: AtomicBool::new(false),
        });
        // Queueing and arming must happen on one CPU.
        let _irq = IrqGuard::new();
        let next = {
            let mut cpu = self.cpus[cpu::current_id()].lock();
            cpu.timers.push(Timer {
                deadline,
                sequence: self.next_sequence.fetch_add(1, Ordering::Relaxed),
                sleeper: sleeper.clone(),
            });
            cpu.next_deadline(time::now(), false)
        };
        time::arm(next);
        sleeper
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
            if current_continues && !cpu.worth_switching() {
                // The running task carries on; its slice keeps counting.
                return None;
            }
            cpu.account(now);
            if let Some(running) = cpu.take_next(now) {
                let task = running.task.clone();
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

    fn tick(&self, index: usize, _current: &Arc<Task>) -> bool {
        let Some(cpu) = self.cpus.get(index) else {
            return false;
        };
        let cpu = cpu.lock();
        cpu.preempt_at().is_some_and(|at| at <= time::now())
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
            while cpu.timers.peek().is_some_and(|timer| timer.deadline <= now) {
                due.extend(cpu.timers.pop());
            }
        }
        for timer in due {
            timer.sleeper.expired.store(true, Ordering::Release);
            if !timer.sleeper.cancelled.load(Ordering::Acquire) {
                match &timer.sleeper.target {
                    Target::Task(task) => task.unpark(),
                    Target::Waker(waker) => waker.wake_by_ref(),
                }
            }
        }
        // The core asks `tick` right after this and switches if a
        // preemption is due.
        cpu.lock().next_deadline(now, true)
    }
}

static POLICY: Policy = Policy::new();

/// Register this policy with the core. Call once, early in kernel main.
/// Returns `false` if another policy was registered first.
pub fn init() -> bool {
    task::set_scheduler(&POLICY) && time::set_timer_handler(&POLICY)
}

/// Start a task of `class`, pinned to `cpu` or free to run anywhere.
/// Returns `None` if out of memory.
pub fn spawn_with(
    name: &str,
    class: Class,
    cpu: Option<usize>,
    entry: impl FnOnce() + Send + 'static,
) -> Option<Arc<Task>> {
    Task::spawn(name, Box::new(SchedAttr::new(class, cpu)), entry)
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

/// Block the calling task until `deadline`, a point in time as
/// [`time::now`] counts it.
pub fn sleep_until(deadline: Duration) {
    if time::now() >= deadline {
        return;
    }
    let sleeper = POLICY.add_timer(deadline, Target::Task(Task::current()));
    while !sleeper.expired.load(Ordering::Acquire) {
        task::park();
    }
}

/// Block the calling task for at least `duration`.
pub fn sleep(duration: Duration) {
    sleep_until(time::now() + duration);
}

/// Block the calling task until it is unparked or `timeout` has passed.
/// Returns `true` if it was unparked and `false` if the time ran out.
///
/// Like [`task::park`] this can return `true` without a matching unpark;
/// callers re-check their condition.
pub fn park_timeout(timeout: Duration) -> bool {
    let sleeper = POLICY.add_timer(time::now() + timeout, Target::Task(Task::current()));
    task::park();
    if sleeper.expired.load(Ordering::Acquire) {
        return false;
    }
    // Woken early: the timer must not wake the task again later.
    sleeper.cancelled.store(true, Ordering::Release);
    true
}

/// Wake `waker` at `deadline`, a point in time as [`time::now`] counts it.
/// This is the timer for futures; the waker is called from interrupt
/// context and must not block.
pub fn wake_at(deadline: Duration, waker: Waker) {
    POLICY.add_timer(deadline, Target::Waker(waker));
}
