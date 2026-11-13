//! Scheduling policy for Kestrel.
//!
//! The trusted core provides the mechanism: tasks, context switching, the
//! timer tick. This crate decides which task runs on which CPU and for how
//! long, through the core's [`Scheduler`] trait. It is safe Rust: a bug here
//! can starve or lose a task but cannot corrupt memory.
//!
//! The policy for now is round robin with one run queue per CPU. A task is
//! either pinned to a CPU or placed on the CPUs in turn every time it becomes
//! runnable. Real-time classes, fair-share scheduling and tickless operation
//! replace this later.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};

use kestrel_core::cpu::{self, MAX_CPUS};
use kestrel_core::sync::SpinLock;
use kestrel_core::task::{self, Scheduler, Task};

/// Where a task may run. Stored as the task's policy data.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Placement {
    /// On any CPU.
    Anywhere,
    /// Only on the CPU with this index.
    Pinned(usize),
}

/// Round robin over per-CPU run queues.
pub struct RoundRobin {
    queues: [SpinLock<VecDeque<Arc<Task>>>; MAX_CPUS],
    /// Where the next unpinned task goes.
    next_cpu: AtomicUsize,
}

impl RoundRobin {
    const fn new() -> Self {
        Self {
            queues: [const { SpinLock::new(VecDeque::new()) }; MAX_CPUS],
            next_cpu: AtomicUsize::new(0),
        }
    }

    fn cpu_for(&self, task: &Task) -> usize {
        let online = cpu::online_count().max(1);
        match task.data().downcast_ref::<Placement>() {
            Some(&Placement::Pinned(cpu)) if cpu < online => cpu,
            _ => self.next_cpu.fetch_add(1, Ordering::Relaxed) % online,
        }
    }
}

impl Scheduler for RoundRobin {
    fn enqueue(&self, task: Arc<Task>) {
        let cpu = self.cpu_for(&task);
        self.queues[cpu].lock().push_back(task);
        // The target may be halted in its idle task.
        cpu::kick(cpu);
    }

    fn pick_next(&self, cpu: usize) -> Option<Arc<Task>> {
        self.queues.get(cpu)?.lock().pop_front()
    }

    fn tick(&self, cpu: usize, _current: &Arc<Task>) -> bool {
        // One tick is the time slice: preempt whenever someone is waiting.
        self.queues
            .get(cpu)
            .is_some_and(|queue| !queue.lock().is_empty())
    }
}

static SCHEDULER: RoundRobin = RoundRobin::new();

/// Register this policy with the core. Call once, early in kernel main.
/// Returns `false` if another policy was registered first.
pub fn init() -> bool {
    task::set_scheduler(&SCHEDULER)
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
