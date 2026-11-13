//! Scheduling policy for Kestrel.
//!
//! The trusted core provides the mechanism: tasks, context switching, a
//! per-CPU timer. This crate decides which task runs on which CPU and for
//! how long, and when each CPU's timer fires. It is safe Rust: a bug here
//! can starve or lose a task but cannot corrupt memory.
//!
//! The policy for now:
//!
//! - Round robin with one run queue per CPU. A task is either pinned to a
//!   CPU or placed on the CPUs in turn every time it becomes runnable.
//! - A running task is preempted after [`SLICE`] if another task waits on
//!   the same CPU.
//! - Tickless: a CPU's timer is armed only for the end of a time slice
//!   that somebody is waiting for and for the earliest sleeper it holds.
//!   A CPU with neither takes no timer interrupts.
//!
//! Real-time classes and fair-share scheduling replace round robin later.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::boxed::Box;
use alloc::collections::{BinaryHeap, VecDeque};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cmp::Ordering as CmpOrdering;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;

use kestrel_core::cpu::{self, MAX_CPUS};
use kestrel_core::sync::{IrqGuard, SpinLock};
use kestrel_core::task::{self, Scheduler, Task};
use kestrel_core::time::{self, TimerHandler};

/// How long a task may run while another one waits on its CPU.
pub const SLICE: Duration = Duration::from_millis(4);

/// Where a task may run. Stored as the task's policy data.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Placement {
    /// On any CPU.
    Anywhere,
    /// Only on the CPU with this index.
    Pinned(usize),
}

/// A sleeping task and what became of its sleep.
struct Sleeper {
    task: Arc<Task>,
    /// Set when the deadline passed.
    expired: AtomicBool,
    /// Set by a sleeper that was woken early and no longer cares.
    cancelled: AtomicBool,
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

/// What the policy keeps per CPU.
struct PerCpu {
    /// Runnable tasks waiting for this CPU.
    queue: VecDeque<Arc<Task>>,
    /// Sleepers this CPU wakes.
    timers: BinaryHeap<Timer>,
    /// When the task now running on this CPU was picked.
    slice_start: Duration,
}

impl PerCpu {
    const fn new() -> Self {
        Self {
            queue: VecDeque::new(),
            timers: BinaryHeap::new(),
            slice_start: Duration::ZERO,
        }
    }

    /// When this CPU's timer has to fire next, if at all.
    fn next_deadline(&self, now: Duration) -> Option<Duration> {
        let sleeper = self.timers.peek().map(|timer| timer.deadline);
        // A slice only matters if somebody is waiting for the CPU. One that
        // is already used up ends in a switch right after this, which
        // starts a new slice.
        let slice = (!self.queue.is_empty()).then(|| {
            let end = self.slice_start + SLICE;
            if end > now { end } else { now + SLICE }
        });
        match (sleeper, slice) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }
}

/// Round robin over per-CPU run queues, with sleep timers.
pub struct RoundRobin {
    cpus: [SpinLock<PerCpu>; MAX_CPUS],
    /// Where the next unpinned task goes.
    next_cpu: AtomicUsize,
    next_sequence: AtomicU64,
}

impl RoundRobin {
    const fn new() -> Self {
        Self {
            cpus: [const { SpinLock::new(PerCpu::new()) }; MAX_CPUS],
            next_cpu: AtomicUsize::new(0),
            next_sequence: AtomicU64::new(0),
        }
    }

    fn cpu_for(&self, task: &Task) -> usize {
        let online = cpu::online_count().max(1);
        match task.data().downcast_ref::<Placement>() {
            Some(&Placement::Pinned(cpu)) if cpu < online => cpu,
            _ => self.next_cpu.fetch_add(1, Ordering::Relaxed) % online,
        }
    }

    /// Put a sleeper on the calling CPU's timer queue.
    fn add_timer(&self, deadline: Duration) -> Arc<Sleeper> {
        let sleeper = Arc::new(Sleeper {
            task: Task::current(),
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
            cpu.next_deadline(time::now())
        };
        time::arm(next);
        sleeper
    }
}

impl Scheduler for RoundRobin {
    fn enqueue(&self, task: Arc<Task>) {
        let target = self.cpu_for(&task);
        let _irq = IrqGuard::new();
        let next = {
            let mut cpu = self.cpus[target].lock();
            cpu.queue.push_back(task);
            cpu.next_deadline(time::now())
        };
        if target == cpu::current_id() {
            // Somebody now waits for this CPU: its slice needs an end.
            time::arm(next);
        } else {
            // The target may be halted, or running with its timer off.
            // The interrupt makes it ask `fired` for a new deadline.
            cpu::kick(target);
        }
    }

    fn pick_next(&self, cpu: usize) -> Option<Arc<Task>> {
        let mut cpu = self.cpus.get(cpu)?.lock();
        let task = cpu.queue.pop_front()?;
        cpu.slice_start = time::now();
        Some(task)
    }

    fn tick(&self, cpu: usize, _current: &Arc<Task>) -> bool {
        let Some(cpu) = self.cpus.get(cpu) else {
            return false;
        };
        let cpu = cpu.lock();
        !cpu.queue.is_empty() && time::now() >= cpu.slice_start + SLICE
    }
}

impl TimerHandler for RoundRobin {
    fn fired(&self, cpu: usize, now: Duration) -> Option<Duration> {
        let cpu = self.cpus.get(cpu)?;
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
                timer.sleeper.task.unpark();
            }
        }
        cpu.lock().next_deadline(now)
    }
}

static SCHEDULER: RoundRobin = RoundRobin::new();

/// Register this policy with the core. Call once, early in kernel main.
/// Returns `false` if another policy was registered first.
pub fn init() -> bool {
    task::set_scheduler(&SCHEDULER) && time::set_timer_handler(&SCHEDULER)
}

/// Start a task that may run on any CPU. Returns `None` if out of memory.
pub fn spawn(name: &str, entry: impl FnOnce() + Send + 'static) -> Option<Arc<Task>> {
    Task::spawn(name, Box::new(Placement::Anywhere), entry)
}

/// Start a task that runs only on CPU `cpu`. Returns `None` if out of memory.
pub fn spawn_on(
    cpu: usize,
    name: &str,
    entry: impl FnOnce() + Send + 'static,
) -> Option<Arc<Task>> {
    Task::spawn(name, Box::new(Placement::Pinned(cpu)), entry)
}

/// Block the calling task until `deadline`, a point in time as
/// [`time::now`] counts it.
pub fn sleep_until(deadline: Duration) {
    if time::now() >= deadline {
        return;
    }
    let sleeper = SCHEDULER.add_timer(deadline);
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
    let sleeper = SCHEDULER.add_timer(time::now() + timeout);
    task::park();
    if sleeper.expired.load(Ordering::Acquire) {
        return false;
    }
    // Woken early: the timer must not wake the task again later.
    sleeper.cancelled.store(true, Ordering::Release);
    true
}
