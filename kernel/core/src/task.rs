// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Tasks: kernel threads of control, and the mechanism for switching
//! between them.
//!
//! Which task runs next is policy and is decided by a [`Scheduler`] that a
//! safe crate registers. The core does not trust that policy with memory
//! safety: a task is only ever switched to after its state was atomically
//! moved from runnable to running, so no bug in a scheduler can put one task
//! on two CPUs. The worst a scheduler can do is lose or starve tasks.
//!
//! Switching is direct, task to task. The task being left cannot finish its
//! own bookkeeping (it is no longer running), so the switch records what has
//! to happen to it in the per-CPU area and the context that runs next does
//! it in [`finish_switch`], after the old context is safely saved.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::any::Any;
use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::mem::{self, ManuallyDrop};
use core::sync::atomic::{
    AtomicBool, AtomicPtr, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};
use core::time::Duration;

use crate::arch;
use crate::arch::context::{context_switch, initial_stack_pointer};
use crate::arch::fpu::{self, FpuState};
use crate::cpu::{self, CpuLocal};
use crate::exchange::PinFrame;
use crate::mm::domain_heap::Inner as DomainHeapInner;
use crate::mm::kspace::KStack;
use crate::recover::Gate;
use crate::sync::{IrqGuard, Once, SpinLock, irq};
use crate::time;

/// In a run queue (or about to be put into one), context saved.
const RUNNABLE: u8 = 0;
/// Executing on some CPU.
const RUNNING: u8 = 1;
/// Waiting for [`Task::unpark`], context saved.
const PARKED: u8 = 2;
/// Finished; will never run again.
const EXITED: u8 = 3;

type Entry = Box<dyn FnOnce() + Send>;

/// A kernel task.
pub struct Task {
    id: u64,
    name: String,
    /// Stack pointer of the suspended task. Written by the CPU that switches
    /// the task out and read by the CPU that switches it in.
    saved_sp: UnsafeCell<usize>,
    /// The stack, until the task has finished and the CPU has left it.
    /// References to a finished task can last for ever, like a waker in
    /// the heap of a domain that is gone; they keep no stack.
    stack: SpinLock<Option<KStack>>,
    state: AtomicU8,
    /// Wake-up token: set by `unpark`, consumed by `park`.
    notified: AtomicBool,
    entry: SpinLock<Option<Entry>>,
    /// Tasks waiting in `join`.
    joiners: SpinLock<Vec<Arc<Task>>>,
    data: Box<dyn Any + Send + Sync>,
    /// Idle tasks belong to one CPU and are never given to the scheduler.
    idle: bool,
    /// Saved floating-point and vector registers of the task's user
    /// program; allocated when the task first enters user mode.
    fpu: Once<Box<FpuState>>,
    /// Whether the CPU's floating-point registers hold this task's state.
    /// Only touched by the CPU the task is running on.
    fpu_loaded: AtomicBool,
    /// Time the task has spent on a CPU, in nanoseconds, up to when it last
    /// left one; and when (in `time::now`'s nanoseconds) it was last put on
    /// one, 0 while it is not running. Written by the CPU that runs it.
    cpu_time: AtomicU64,
    on_cpu_since: AtomicU64,
    /// The CPU it runs on, plus one; 0 while it is not running.
    running_on: AtomicUsize,
    /// Number of live [`PreemptGuard`]s. While it is not zero the task is
    /// neither preempted nor allowed to block, so it stays on its CPU.
    /// Written by the task itself, read by interrupt handlers on its CPU.
    no_preempt: AtomicUsize,
    /// How many of those are [`SectionGuard`]s: sections a call may be
    /// abandoned in. Only touched by the task itself.
    sections: AtomicUsize,
    /// The innermost `recover::catch` the task is inside, or null. Only
    /// touched by the task itself.
    gate: AtomicPtr<Gate>,
    /// The domain heap the task allocates from, or null for the kernel
    /// heap. Only touched by the task itself.
    heap: AtomicPtr<DomainHeapInner>,
    /// The task's rights to protection keys, in the architecture's
    /// format; 0 opens every key. Loaded into the CPU whenever the task
    /// runs. Only touched by the task itself.
    keys: AtomicU32,
    /// The innermost exchange value the task is looking at; the pins form
    /// a chain through the task's stack. Only touched by the task itself.
    pins: AtomicPtr<PinFrame>,
    /// The blocking locks the task holds, for the lock-order checker. Only
    /// touched by the task itself, with interrupts masked.
    #[cfg(debug_assertions)]
    lock_stack: crate::sync::lockdep::LockStack,
}

// SAFETY: two fields have no synchronisation of their own. The lock record
// of debug builds is only touched by the task itself (`with_lock_stack`).
// `saved_sp` is written by `context_switch` on the CPU that suspends the task and read
// by the CPU that resumes it. The state machine orders the two: a task
// becomes `RUNNABLE` (or `PARKED`, from which only `unpark` makes it
// runnable) in `finish_switch`, after its context was saved, and a CPU
// resumes it only after winning the `RUNNABLE -> RUNNING` exchange.
unsafe impl Sync for Task {}
// SAFETY: as above; every other field is `Send`.
unsafe impl Send for Task {}

/// What to do with the task that was switched away from.
#[derive(Clone, Copy)]
pub(crate) enum After {
    /// It gave up the CPU but is still runnable.
    Yield,
    /// It was preempted and is still runnable.
    Preempt,
    /// It waits for `unpark`.
    Park,
    /// It has finished.
    Exit,
    /// It is the CPU's idle task: nothing to do.
    Idle,
}

/// State of a task, as reported by [`Task::state`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TaskState {
    /// Waiting for a CPU.
    Runnable,
    /// Executing on a CPU.
    Running,
    /// Blocked until it is unparked.
    Parked,
    /// Finished.
    Exited,
}

/// Why a task is being handed to the scheduler.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Runnable {
    /// It was just created.
    New,
    /// It was blocked and has been woken.
    Woken,
    /// It gave up the CPU voluntarily.
    Yielded,
    /// The scheduler took the CPU away from it.
    Preempted,
}

/// Scheduling policy, provided by a safe crate.
///
/// Every method may be called with interrupts masked and from interrupt
/// context, so implementations must not block.
pub trait Scheduler: Sync {
    /// `task` became runnable for the reason `why`: remember it until some
    /// CPU asks for it.
    fn enqueue(&self, task: Arc<Task>, why: Runnable);
    /// The task CPU `cpu` should run next, if any. The task is removed from
    /// the scheduler's queues.
    ///
    /// `current_continues` says what `None` means: if true, the task now
    /// running on `cpu` yielded or was preempted and simply carries on; if
    /// false, it blocked or ended (or there was none) and the CPU goes
    /// idle.
    fn pick_next(&self, cpu: usize, current_continues: bool) -> Option<Arc<Task>>;
    /// A timer tick arrived on `cpu` while `current` was running. Return
    /// `true` to have `current` preempted.
    fn tick(&self, cpu: usize, current: &Arc<Task>) -> bool;
    /// `current` is being preempted on `cpu` and nothing else is waiting
    /// there. Return `true` if it must nevertheless stop running on this
    /// CPU: it is then queued again (as preempted) and the CPU goes idle.
    /// By default a preempted task with no competitor simply carries on.
    fn must_leave(&self, _cpu: usize, _current: &Arc<Task>) -> bool {
        false
    }
}

static SCHEDULER: Once<&'static dyn Scheduler> = Once::new();

/// Tasks that became runnable while no scheduler was registered. They run
/// first come, first served on whichever CPU asks.
static FALLBACK: SpinLock<VecDeque<Arc<Task>>> = SpinLock::new(VecDeque::new());

/// Register the scheduling policy. Only the first call has an effect;
/// returns whether this call was it.
pub fn set_scheduler(scheduler: &'static dyn Scheduler) -> bool {
    let mut first = false;
    SCHEDULER.call_once(|| {
        first = true;
        scheduler
    });
    if first {
        // Hand over whatever queued up before the policy existed.
        let waiting = mem::take(&mut *FALLBACK.lock());
        for task in waiting {
            scheduler.enqueue(task, Runnable::New);
        }
    }
    first
}

fn enqueue(task: Arc<Task>, why: Runnable) {
    match SCHEDULER.get() {
        Some(scheduler) => scheduler.enqueue(task, why),
        None => FALLBACK.lock().push_back(task),
    }
}

/// Ask the policy for the next task and claim it. A task the policy hands
/// out that is not actually runnable is dropped from consideration.
fn pick(cpu: usize, current_continues: bool) -> Option<Arc<Task>> {
    // Bounded, so that a policy returning stale tasks forever cannot hang
    // the CPU with interrupts masked.
    for _ in 0..16 {
        let task = match SCHEDULER.get() {
            Some(scheduler) => scheduler.pick_next(cpu, current_continues),
            None => FALLBACK.lock().pop_front(),
        }?;
        let claimed = task
            .state
            .compare_exchange(RUNNABLE, RUNNING, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok();
        if claimed && !task.idle {
            return Some(task);
        }
    }
    None
}

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

impl Task {
    fn create(
        name: &str,
        data: Box<dyn Any + Send + Sync>,
        entry: Option<Entry>,
        idle: bool,
        state: u8,
    ) -> Option<Arc<Task>> {
        let stack = KStack::new()?;
        // SAFETY: the stack was just created, so nothing else uses it, and
        // its top is page aligned.
        let saved_sp = unsafe { initial_stack_pointer(stack.top(), task_entry) };
        // The scheduler and other tasks hold on to a task: it is the
        // kernel's object even when a domain asked for it.
        crate::mm::in_kernel_heap(|| Self::build(name, data, entry, idle, state, stack, saved_sp))
    }

    fn build(
        name: &str,
        data: Box<dyn Any + Send + Sync>,
        entry: Option<Entry>,
        idle: bool,
        state: u8,
        stack: KStack,
        saved_sp: usize,
    ) -> Option<Arc<Task>> {
        Some(Arc::new(Task {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            name: String::from(name),
            saved_sp: UnsafeCell::new(saved_sp),
            stack: SpinLock::new(Some(stack)),
            state: AtomicU8::new(state),
            notified: AtomicBool::new(false),
            entry: SpinLock::new(entry),
            joiners: SpinLock::new(Vec::new()),
            data,
            idle,
            fpu: Once::new(),
            fpu_loaded: AtomicBool::new(false),
            cpu_time: AtomicU64::new(0),
            on_cpu_since: AtomicU64::new(0),
            running_on: AtomicUsize::new(0),
            no_preempt: AtomicUsize::new(0),
            sections: AtomicUsize::new(0),
            gate: AtomicPtr::new(core::ptr::null_mut()),
            heap: AtomicPtr::new(core::ptr::null_mut()),
            keys: AtomicU32::new(0),
            pins: AtomicPtr::new(core::ptr::null_mut()),
            #[cfg(debug_assertions)]
            lock_stack: crate::sync::lockdep::LockStack::new(),
        }))
    }

    /// Create a task that runs `entry` and make it runnable. `data` is
    /// opaque to the core; scheduling policies keep their per-task state in
    /// it. Returns `None` if there is no memory for the task.
    pub fn spawn(
        name: &str,
        data: Box<dyn Any + Send + Sync>,
        entry: impl FnOnce() + Send + 'static,
    ) -> Option<Arc<Task>> {
        let task = Task::create(name, data, Some(Box::new(entry)), false, RUNNABLE)?;
        enqueue(task.clone(), Runnable::New);
        Some(task)
    }

    /// The task that is calling.
    pub fn current() -> Arc<Task> {
        let irq = IrqGuard::new();
        let current = cpu::local(&irq).current.get();
        assert!(!current.is_null(), "no task is running yet");
        // SAFETY: the per-CPU slot holds a strong reference to the running
        // task, so the pointer is valid and the count can be raised to
        // create a second owner.
        unsafe {
            Arc::increment_strong_count(current);
            Arc::from_raw(current)
        }
    }

    /// Unique identifier of the task.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// Interrupt the CPU the task runs on, if it runs on another one: a
    /// task in a user program then comes back to the kernel (its
    /// `execute` returns), to take a signal or have its time looked at.
    /// A stale answer only interrupts a CPU for nothing.
    pub fn kick(&self) {
        let on = self.running_on.load(Ordering::Acquire);
        if on != 0 {
            cpu::kick(on - 1);
        }
    }

    /// How long the task has run on a CPU, for CPU-time clocks and
    /// accounting. Read while the task runs elsewhere, the part since it
    /// was last put on a CPU is added; a switch at that moment may make
    /// one reading a little off, never decreasing the next.
    pub fn cpu_time(&self) -> Duration {
        let since = self.on_cpu_since.load(Ordering::Acquire);
        let mut total = self.cpu_time.load(Ordering::Acquire);
        if since != 0 {
            total += (time::now().as_nanos() as u64).saturating_sub(since);
        }
        Duration::from_nanos(total)
    }

    /// Name given at creation.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The policy data given at creation.
    pub fn data(&self) -> &(dyn Any + Send + Sync) {
        &*self.data
    }

    /// What the task is doing right now. Meant for diagnostics: the answer
    /// can be out of date by the time the caller looks at it.
    pub fn state(&self) -> TaskState {
        match self.state.load(Ordering::Acquire) {
            RUNNABLE => TaskState::Runnable,
            RUNNING => TaskState::Running,
            PARKED => TaskState::Parked,
            _ => TaskState::Exited,
        }
    }

    /// Whether the task has finished.
    pub fn is_finished(&self) -> bool {
        self.state.load(Ordering::Acquire) == EXITED
    }

    /// Make the task runnable if it is parked, or make its next [`park`]
    /// return immediately.
    pub fn unpark(self: &Arc<Self>) {
        // The token is deliberately left set: clearing it here could erase
        // the token of a later `unpark` that raced with this one.
        self.notified.store(true, Ordering::SeqCst);
        if self
            .state
            .compare_exchange(PARKED, RUNNABLE, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            enqueue(self.clone(), Runnable::Woken);
        }
    }

    /// Block the calling task until this task has finished.
    pub fn join(self: &Arc<Self>) {
        loop {
            {
                // `finish_switch` marks the task exited under this lock, so
                // the check and the registration cannot miss the exit.
                let mut joiners = self.joiners.lock();
                if self.is_finished() {
                    return;
                }
                joiners.push(Task::current());
            }
            park();
        }
    }
}

/// The running task, borrowed from the per-CPU slot.
fn current_of(cpu: &CpuLocal) -> ManuallyDrop<Arc<Task>> {
    let current = cpu.current.get();
    assert!(!current.is_null(), "no task is running yet");
    // SAFETY: the slot owns a strong reference; wrapping the reconstructed
    // `Arc` in `ManuallyDrop` borrows that reference without releasing it.
    // The borrow ends before the slot can change: it is tied to `cpu`,
    // which is tied to an interrupt guard.
    ManuallyDrop::new(unsafe { Arc::from_raw(current) })
}

/// Leave the running task and run another one. Returns when the task is
/// resumed, possibly on another CPU. If nothing else can run and the task
/// may continue (it yielded or was preempted, or it is the idle task),
/// returns immediately.
fn switch(irq: &IrqGuard, after: After) {
    let cpu = cpu::local(irq);
    let current = cpu.current.get();
    assert!(!current.is_null(), "no task is running yet");
    // SAFETY: the per-CPU slot holds a strong reference to the running task.
    let is_idle = unsafe { (*current).idle };
    let after = if is_idle { After::Idle } else { after };

    // SAFETY: as above.
    if unsafe { (*current).no_preempt.load(Ordering::Relaxed) } != 0 {
        match after {
            // Postponed until the last guard is dropped.
            After::Preempt => {
                cpu.need_resched.set(true);
                return;
            }
            // Giving up the CPU is optional; inside a guard it is skipped.
            After::Yield => return,
            // Readers of RCU-protected data rely on a task inside a guard
            // staying on its CPU. Letting it block would break that
            // promise for memory safety, so it is a fatal error.
            After::Park | After::Exit | After::Idle => {
                panic!("a task tried to block while it held a preemption guard")
            }
        }
    }

    let continues = matches!(after, After::Yield | After::Preempt);
    let next = match pick(cpu.index(), continues) {
        Some(next) => next,
        None => match after {
            After::Idle => return,
            // A task that may carry on does, unless the policy no longer
            // lets it run on this CPU: then it leaves even with nothing
            // else to run here, and is queued where it may run.
            After::Yield | After::Preempt
                if !SCHEDULER.get().is_some_and(|scheduler| {
                    scheduler.must_leave(cpu.index(), &current_of(cpu))
                }) =>
            {
                return;
            }
            After::Yield | After::Preempt | After::Park | After::Exit => {
                let idle = cpu.idle.get();
                // SAFETY: the idle slot holds a strong reference that is
                // never released, so the pointer is valid and a second
                // owner can be created.
                unsafe {
                    Arc::increment_strong_count(idle);
                    Arc::from_raw(idle)
                }
            }
        },
    };

    // SAFETY: `current` is alive (see above). The task leaves the CPU: the
    // time since it came on counts towards its CPU time.
    unsafe {
        (*current).running_on.store(0, Ordering::Release);
        let since = (*current).on_cpu_since.swap(0, Ordering::AcqRel);
        if since != 0 {
            let ran = (time::now().as_nanos() as u64).saturating_sub(since);
            (*current).cpu_time.fetch_add(ran, Ordering::AcqRel);
        }
    }

    // SAFETY: `current` is alive (see above). Its floating-point state is
    // in this CPU's registers if the flag says so, and nothing else uses
    // its save area: the task is running here and nowhere else.
    unsafe {
        if (*current).fpu_loaded.swap(false, Ordering::Relaxed)
            && let Some(state) = (*current).fpu.get()
        {
            fpu::save(state);
        }
    }

    // SAFETY: both pointers are to live tasks: `current` is kept alive by
    // the reference that moves into `switch_prev` below, `next` by the
    // reference that moves into the `current` slot.
    let (save, load) = unsafe { ((*current).saved_sp.get(), next.saved_sp.get()) };
    // SAFETY: this takes over the strong reference the `current` slot held;
    // the slot is overwritten in the next statement.
    let previous = unsafe { Arc::from_raw(current) };
    cpu.current.set(Arc::into_raw(next));
    cpu.switch_prev.set(Some((previous, after)));
    // The task being left holds no preemption guard (checked above).
    cpu.quiescent.fetch_add(1, Ordering::SeqCst);

    // SAFETY: `next` was claimed by `pick` (its state went from runnable to
    // running under this CPU's hand) or is this CPU's own idle task, which
    // only this CPU ever resumes, so its saved context is valid and resumed
    // nowhere else. Interrupts are masked, as `irq` proves.
    unsafe { context_switch(save, load) };

    // Running again, maybe on another CPU: look the CPU up afresh.
    finish_switch(irq);
}

/// Complete the switch that brought the CPU to the calling context: carry
/// out what was recorded for the task that was left.
fn finish_switch(irq: &IrqGuard) {
    // The task now running brings its own rights to protection keys.
    let current = cpu::local(irq).current.get();
    // SAFETY: the slot holds a strong reference to the running task.
    arch::set_key_rights(unsafe { (*current).keys.load(Ordering::Relaxed) });
    // SAFETY: as above. Its CPU time runs from now; never 0, which means
    // "not running".
    unsafe {
        (*current)
            .on_cpu_since
            .store((time::now().as_nanos() as u64).max(1), Ordering::Release);
        (*current)
            .running_on
            .store(cpu::local(irq).index() + 1, Ordering::Release);
    }
    let Some((previous, after)) = cpu::local(irq).switch_prev.take() else {
        return;
    };
    match after {
        After::Idle => {}
        After::Yield => {
            previous.state.store(RUNNABLE, Ordering::Release);
            enqueue(previous, Runnable::Yielded);
        }
        After::Preempt => {
            previous.state.store(RUNNABLE, Ordering::Release);
            enqueue(previous, Runnable::Preempted);
        }
        After::Park => {
            previous.state.store(PARKED, Ordering::SeqCst);
            // An `unpark` that ran before the state was `PARKED` only left
            // its token. Exactly one side wins the exchange.
            if previous.notified.swap(false, Ordering::SeqCst)
                && previous
                    .state
                    .compare_exchange(PARKED, RUNNABLE, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
            {
                enqueue(previous, Runnable::Woken);
            }
        }
        After::Exit => {
            // This CPU runs on another stack by now, and the task never
            // runs again. Before anybody hears that it has finished, so
            // that who waited for it finds the memory free.
            let stack = previous.stack.lock().take();
            drop(stack);
            let joiners = {
                let mut joiners = previous.joiners.lock();
                previous.state.store(EXITED, Ordering::Release);
                mem::take(&mut *joiners)
            };
            for joiner in joiners {
                joiner.unpark();
            }
        }
    }
}

/// First code of every task, entered from `context_switch` with interrupts
/// masked.
extern "C" fn task_entry() -> ! {
    let entry = {
        let irq = IrqGuard::new();
        finish_switch(&irq);
        current_of(cpu::local(&irq)).entry.lock().take()
    };
    irq::enable();
    if let Some(entry) = entry {
        entry();
    }
    exit()
}

/// Let other runnable tasks run. Returns immediately if there are none.
pub fn yield_now() {
    let irq = IrqGuard::new();
    switch(&irq, After::Yield);
}

/// Block the calling task until [`Task::unpark`] is called on it. Returns
/// immediately if `unpark` was called since the last `park`.
///
/// May also return without an `unpark`; callers re-check their condition.
pub fn park() {
    let irq = IrqGuard::new();
    let cpu = cpu::local(&irq);
    if current_of(cpu).notified.swap(false, Ordering::SeqCst) {
        return;
    }
    if current_of(cpu).no_preempt.load(Ordering::Relaxed) != 0 {
        // `switch` would refuse as well, but from there nothing can be
        // recovered: a domain that blocks with a lock of its own held is
        // to fail alone.
        drop(irq);
        panic!("a task tried to block while it held a preemption guard");
    }
    switch(&irq, After::Park);
    // A token left by the `unpark` that woke the task is stale: whatever it
    // announced happened before the caller looks at its condition again.
    current_of(cpu::local(&irq))
        .notified
        .store(false, Ordering::SeqCst);
    drop(irq);
    // Woken because the call it waits in is being stopped?
    crate::recover::check_abort();
}

/// End the calling task.
pub fn exit() -> ! {
    let irq = IrqGuard::new();
    switch(&irq, After::Exit);
    unreachable!("an exited task was resumed");
}

/// Make sure the CPU's floating-point registers hold the running task's
/// user state. Called on the way into user mode, with interrupts masked.
pub(crate) fn load_user_fpu(cpu: &CpuLocal) {
    let current = current_of(cpu);
    if !current.fpu_loaded.swap(true, Ordering::Relaxed) {
        let state = current.fpu.call_once(FpuState::new);
        // SAFETY: the state is a copy of the clean state or was written by
        // `fpu::save` when this task was last switched out, and only the
        // CPU running the task uses it.
        unsafe { fpu::restore(state) };
    }
}

/// Called from the timer interrupt: ask the policy whether the running task
/// should be preempted.
pub(crate) fn on_tick() {
    let irq = IrqGuard::new();
    let cpu = cpu::local(&irq);
    if cpu.current.get().is_null() {
        return;
    }
    let current = current_of(cpu);
    if current.idle {
        return;
    }
    let preempt = match SCHEDULER.get() {
        Some(scheduler) => scheduler.tick(cpu.index(), &current),
        None => !FALLBACK.lock().is_empty(),
    };
    if preempt {
        cpu.need_resched.set(true);
    }
}

/// Called at the end of interrupt handling: switch away from the
/// interrupted task if the policy asked for it.
pub(crate) fn preempt_if_needed() {
    let irq = IrqGuard::new();
    if cpu::local(&irq).need_resched.replace(false) {
        switch(&irq, After::Preempt);
    }
}

/// Run `action` on the lock-order checker's record of the blocking locks
/// held by the task running on `cpu`. Does nothing before tasking starts.
#[cfg(debug_assertions)]
pub(crate) fn with_lock_stack(
    cpu: &CpuLocal,
    action: impl FnOnce(&crate::sync::lockdep::LockStack),
) {
    let current = cpu.current.get();
    if !current.is_null() {
        // SAFETY: the slot holds a strong reference to the running task.
        // Its lock record is only ever touched by that task, here, with
        // interrupts masked (the caller holds an `IrqGuard` for `cpu`).
        action(unsafe { &(*current).lock_stack });
    }
}

/// What a recovery gate restores when the call it guards is abandoned.
pub(crate) struct GateState {
    previous: *mut Gate,
    /// Preemption guards held when the gate was entered.
    no_preempt: usize,
    /// Those of them that were [`SectionGuard`]s.
    sections: usize,
    /// The heap the task allocated from when the gate was entered.
    heap: *mut DomainHeapInner,
    /// Its rights to protection keys then.
    keys: u32,
    /// The task's innermost pin when the gate was entered.
    pins: *mut PinFrame,
    /// Blocking locks held when the gate was entered.
    #[cfg(debug_assertions)]
    locks: usize,
    /// Spin locks the CPU held then.
    #[cfg(debug_assertions)]
    spin_locks: usize,
}

impl GateState {
    /// The gate that was innermost before this one.
    pub(crate) fn previous(&self) -> *mut Gate {
        self.previous
    }
}

/// Number of preemption guards the running task holds, not counting those
/// of sections that may be abandoned; 0 before tasking starts.
pub(crate) fn firm_preempt_guards() -> usize {
    let irq = IrqGuard::new();
    let current = cpu::local(&irq).current.get();
    if current.is_null() {
        return 0;
    }
    // SAFETY: the slot holds a strong reference to the running task.
    let task = unsafe { &*current };
    task.no_preempt.load(Ordering::Relaxed) - task.sections.load(Ordering::Relaxed)
}

/// Make `gate` the innermost recovery gate of the calling task. Returns
/// `None` before tasking starts.
pub(crate) fn enter_gate(gate: *mut Gate) -> Option<GateState> {
    let irq = IrqGuard::new();
    let current = cpu::local(&irq).current.get();
    if current.is_null() {
        return None;
    }
    // SAFETY: the slot holds a strong reference to the running task.
    let task = unsafe { &*current };
    Some(GateState {
        previous: task.gate.swap(gate, Ordering::Relaxed),
        no_preempt: task.no_preempt.load(Ordering::Relaxed),
        sections: task.sections.load(Ordering::Relaxed),
        heap: task.heap.load(Ordering::Relaxed),
        keys: task.keys.load(Ordering::Relaxed),
        pins: task.pins.load(Ordering::Relaxed),
        #[cfg(debug_assertions)]
        locks: task.lock_stack.len(),
        #[cfg(debug_assertions)]
        spin_locks: cpu::local(&irq).lock_stack.len(),
    })
}

/// Undo [`enter_gate`]. After a fault, also forget the guards that were
/// taken inside the abandoned call: their destructors will never run.
///
/// Returns the pins of the abandoned frames as a chain: its top, and the
/// frame at which it ends (the task's innermost pin again). The caller
/// releases them while the abandoned stack is still mapped.
pub(crate) fn leave_gate(state: GateState, faulted: bool) -> (*const PinFrame, *const PinFrame) {
    let irq = IrqGuard::new();
    let current = cpu::local(&irq).current.get();
    // SAFETY: `enter_gate` returned a state, so a task is running, and it
    // is the same task: a gate is entered and left by one task.
    let task = unsafe { &*current };
    task.gate.store(state.previous, Ordering::Relaxed);
    if !faulted {
        return (core::ptr::null(), core::ptr::null());
    }
    // The spin locks of the abandoned frames were taken on this CPU: they
    // kept the task on it until here.
    #[cfg(debug_assertions)]
    cpu::local(&irq).lock_stack.truncate(state.spin_locks);
    task.sections.store(state.sections, Ordering::Relaxed);
    task.no_preempt.store(state.no_preempt, Ordering::SeqCst);
    // The frames that had switched heaps are gone; whoever keeps the
    // heap of that moment alive is further down the stack.
    task.heap.store(state.heap, Ordering::Relaxed);
    task.keys.store(state.keys, Ordering::Relaxed);
    arch::set_key_rights(state.keys);
    #[cfg(debug_assertions)]
    task.lock_stack.truncate(state.locks);
    let abandoned = task.pins.swap(state.pins, Ordering::AcqRel);
    (abandoned, state.pins)
}

/// The calling task's innermost pin, or null.
pub(crate) fn current_pins() -> *const PinFrame {
    let irq = IrqGuard::new();
    let current = cpu::local(&irq).current.get();
    if current.is_null() {
        return core::ptr::null();
    }
    // SAFETY: the slot holds a strong reference to the running task.
    unsafe { (*current).pins.load(Ordering::Relaxed) }
}

/// Make `frame`, which is complete, the calling task's innermost pin.
/// Before tasking starts there is no chain and nothing to abandon.
///
/// The compiler moves nothing across this: what is in the frame is written
/// before the frame can be found, and its memory is not used for anything
/// else before it cannot.
pub(crate) fn set_pins(frame: *const PinFrame) {
    let irq = IrqGuard::new();
    let current = cpu::local(&irq).current.get();
    if !current.is_null() {
        // SAFETY: the slot holds a strong reference to the running task.
        unsafe { (*current).pins.swap(frame.cast_mut(), Ordering::AcqRel) };
    }
}

/// The innermost recovery gate of the calling task, or null.
pub(crate) fn current_gate() -> *mut Gate {
    let irq = IrqGuard::new();
    let current = cpu::local(&irq).current.get();
    if current.is_null() {
        return core::ptr::null_mut();
    }
    // SAFETY: the slot holds a strong reference to the running task.
    unsafe { (*current).gate.load(Ordering::Relaxed) }
}

/// The domain heap the calling task allocates from, or null: the kernel
/// heap, also before tasking starts.
pub(crate) fn current_heap() -> *const DomainHeapInner {
    let irq = IrqGuard::new();
    let current = cpu::local(&irq).current.get();
    if current.is_null() {
        return core::ptr::null();
    }
    // SAFETY: the slot holds a strong reference to the running task.
    unsafe { (*current).heap.load(Ordering::Relaxed) }
}

/// Make `heap` the heap the calling task allocates from (null for the
/// kernel heap) and return the one it was. The caller keeps `heap` alive
/// until it has put the old one back. Before tasking starts this does
/// nothing.
pub(crate) fn swap_heap(heap: *const DomainHeapInner) -> *const DomainHeapInner {
    let irq = IrqGuard::new();
    let current = cpu::local(&irq).current.get();
    if current.is_null() {
        return core::ptr::null();
    }
    // SAFETY: the slot holds a strong reference to the running task.
    unsafe { (*current).heap.swap(heap.cast_mut(), Ordering::Relaxed) }
}

/// The calling task's rights to protection keys; 0 before tasking starts.
pub(crate) fn key_rights() -> u32 {
    let irq = IrqGuard::new();
    let current = cpu::local(&irq).current.get();
    if current.is_null() {
        return 0;
    }
    // SAFETY: the slot holds a strong reference to the running task.
    unsafe { (*current).keys.load(Ordering::Relaxed) }
}

/// Give the calling task the rights `rights` to protection keys, at once
/// and whenever it runs from now on, and return the ones it had. Before
/// tasking starts this does nothing.
pub(crate) fn swap_key_rights(rights: u32) -> u32 {
    let irq = IrqGuard::new();
    let current = cpu::local(&irq).current.get();
    if current.is_null() {
        return 0;
    }
    // SAFETY: the slot holds a strong reference to the running task.
    let previous = unsafe { (*current).keys.swap(rights, Ordering::Relaxed) };
    // Interrupts are masked, so the task cannot move between the two.
    arch::set_key_rights(rights);
    previous
}

/// Record a quiescent state for the calling CPU if the task running on it
/// holds no preemption guard. Called at the end of every interrupt, where
/// "the task" is the interrupted one.
pub(crate) fn note_quiescent() {
    let irq = IrqGuard::new();
    let cpu = cpu::local(&irq);
    let current = cpu.current.get();
    // SAFETY: a non-null slot holds a strong reference to the running task.
    if current.is_null() || unsafe { (*current).no_preempt.load(Ordering::Relaxed) } == 0 {
        cpu.quiescent.fetch_add(1, Ordering::SeqCst);
    }
}

/// While one of these exists, the calling task is not preempted and stays
/// on its CPU. Blocking while holding one is a fatal error; `yield_now`
/// does nothing.
///
/// Interrupts still arrive. Use it for short sections only: other tasks
/// waiting for the CPU are held up for as long as the guard lives.
pub struct PreemptGuard {
    // The count belongs to the task that created the guard.
    _not_send: PhantomData<*mut ()>,
}

impl PreemptGuard {
    /// Forbid preemption of the calling task until the guard is dropped.
    pub fn new() -> Self {
        let irq = IrqGuard::new();
        let current = cpu::local(&irq).current.get();
        // Before tasking starts there is nothing that could preempt.
        if !current.is_null() {
            // SAFETY: the slot holds a strong reference to the running task.
            unsafe { (*current).no_preempt.fetch_add(1, Ordering::SeqCst) };
        }
        Self {
            _not_send: PhantomData,
        }
    }

    /// Whether the calling task holds a preemption guard.
    pub fn held() -> bool {
        let irq = IrqGuard::new();
        let current = cpu::local(&irq).current.get();
        // SAFETY: a non-null slot holds a strong reference to the running
        // task.
        !current.is_null() && unsafe { (*current).no_preempt.load(Ordering::Relaxed) } != 0
    }
}

impl Default for PreemptGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for PreemptGuard {
    fn drop(&mut self) {
        let last = {
            let irq = IrqGuard::new();
            let current = cpu::local(&irq).current.get();
            // SAFETY: a non-null slot holds a strong reference to the
            // running task, which is the task that created this guard: it
            // could not have left its CPU or been replaced on it since.
            !current.is_null()
                && unsafe { (*current).no_preempt.fetch_sub(1, Ordering::SeqCst) } == 1
        };
        // A preemption that came due while the guard was held happens now,
        // unless the caller has interrupts masked for its own reasons.
        if last && irq::enabled() {
            preempt_if_needed();
        }
    }
}

/// A [`PreemptGuard`] for a section in which the calling task may be
/// abandoned by the recovery gate it is in: what the section works on goes
/// away with the call's domain. For the spin locks in domain heaps.
pub(crate) struct SectionGuard {
    // Dropped after the count of sections was put back.
    _preempt: PreemptGuard,
}

impl SectionGuard {
    pub(crate) fn new() -> SectionGuard {
        let preempt = PreemptGuard::new();
        Self::count(1);
        SectionGuard { _preempt: preempt }
    }

    fn count(by: isize) {
        let irq = IrqGuard::new();
        let current = cpu::local(&irq).current.get();
        if !current.is_null() {
            // SAFETY: the slot holds a strong reference to the running task.
            unsafe {
                (*current)
                    .sections
                    .fetch_add(by as usize, Ordering::Relaxed)
            };
        }
    }
}

impl Drop for SectionGuard {
    fn drop(&mut self) {
        Self::count(-1);
    }
}

/// Body of every idle task: run whatever becomes runnable, sleep otherwise.
fn idle_loop() -> ! {
    loop {
        // Checking for work and going to sleep must not be separated by a
        // window in which a wake-up interrupt could be taken and missed.
        let _ = irq::disable_save();
        {
            let irq = IrqGuard::new();
            cpu::local(&irq).quiescent.fetch_add(1, Ordering::SeqCst);
            switch(&irq, After::Idle);
        }
        irq::enable_and_halt();
    }
}

/// Create the idle task of a CPU that has not started yet and return the
/// top of its stack, on which that CPU is to start.
pub(crate) fn prepare_idle(cpu: &CpuLocal) -> Option<usize> {
    let idle = Task::create("idle", Box::new(()), None, true, RUNNING)?;
    let top = idle
        .stack
        .lock()
        .as_ref()
        .map(KStack::top)
        .expect("an idle task has its stack");
    cpu.idle_shared.call_once(|| idle.clone());
    cpu.idle.set(Arc::into_raw(idle));
    Some(top)
}

/// Turn the calling application processor, which runs on the stack from
/// [`prepare_idle`], into its idle task.
pub(crate) fn run_idle(cpu: &CpuLocal) -> ! {
    let idle = cpu.idle.get();
    // SAFETY: `prepare_idle` stored a strong reference that is never
    // released; the `current` slot gets a reference of its own.
    unsafe { Arc::increment_strong_count(idle) };
    cpu.current.set(idle);
    idle_loop()
}

/// Start tasking on the boot CPU: create its idle task and a first task
/// running `main`, and switch to that task for good. The stack the caller
/// runs on is never used again.
pub(crate) fn start(main: impl FnOnce() + Send + 'static) -> ! {
    let irq = IrqGuard::new();
    let cpu = cpu::local(&irq);
    let idle = Task::create(
        "idle",
        Box::new(()),
        Some(Box::new(|| idle_loop())),
        true,
        RUNNABLE,
    )
    .expect("no memory for the idle task");
    cpu.idle_shared.call_once(|| idle.clone());
    cpu.idle.set(Arc::into_raw(idle));
    let main = Task::create("main", Box::new(()), Some(Box::new(main)), false, RUNNING)
        .expect("no memory for the main task");
    let load = main.saved_sp.get();
    cpu.current.set(Arc::into_raw(main));

    let mut abandoned = 0usize;
    // SAFETY: the main task was just created with a fresh initial context
    // and is resumed nowhere else; interrupts are masked. The boot stack's
    // pointer is saved into a local that is never used.
    unsafe { context_switch(&raw mut abandoned, load) };
    unreachable!("the boot stack was resumed");
}
