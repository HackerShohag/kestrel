// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Futures on Kestrel: one executor per CPU.
//!
//! Each CPU has a worker task that polls the futures queued for it. A
//! future stays with the executor it was spawned on, so in the common case
//! its state is touched by one CPU only. An executor that runs out of work
//! takes a future from another one; that is the only time futures move.
//!
//! The workers are real-time tasks, just below the highest priority: what
//! runs here answers interrupts (drivers' handlers above all), which Linux
//! does ahead of every program. A busy program would otherwise hold each
//! answer up for a time slice. So a future must be brief between two waits.
//!
//! Everything here is safe Rust. Wakers are built with `alloc::task::Wake`.
//! A future is never polled by two workers at once: a small state machine
//! per future turns a wake-up that arrives during a poll into one more poll
//! afterwards.
//!
//! Futures must not block the worker: no `Mutex::lock`, no `sleep` from
//! `kestrel-sched`, no `IrqLine::wait`. Use the asynchronous forms in this
//! crate instead.

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::task::Wake;
use core::future::Future;
use core::pin::Pin;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use core::task::{Context, Poll, Waker};
use core::time::Duration;

use kestrel_core::cpu::{self, MAX_CPUS};
use kestrel_core::irq::IrqLine;
use kestrel_core::mm::in_kernel_heap;
use kestrel_core::sync::{Mutex, Once, SpinLock};
use kestrel_core::task::{self, Task};
use kestrel_core::time;
use kestrel_sched::{Class, MAX_PRIORITY};

type BoxedFuture = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Not queued and not being polled; waiting for a wake-up.
const IDLE: u8 = 0;
/// In an executor's queue.
const QUEUED: u8 = 1;
/// Being polled.
const RUNNING: u8 = 2;
/// Being polled, and woken meanwhile: poll again afterwards.
const RUNNING_WOKEN: u8 = 3;
/// Finished.
const DONE: u8 = 4;

/// A spawned future together with its scheduling state.
struct Job {
    /// `None` once the future has finished. The lock is never contended:
    /// the state machine admits one poller at a time.
    future: Mutex<Option<BoxedFuture>>,
    state: AtomicU8,
    /// Index of the executor the job belongs to.
    home: AtomicUsize,
}

impl Job {
    fn enqueue(self: &Arc<Self>) {
        EXECUTORS[self.home.load(Ordering::Relaxed)].push(self.clone());
    }

    /// Poll the future once, on executor `index`.
    fn run(self: &Arc<Self>, index: usize) {
        self.home.store(index, Ordering::Relaxed);
        self.state.store(RUNNING, Ordering::Release);
        let waker = Waker::from(self.clone());
        let mut context = Context::from_waker(&waker);
        let finished = {
            let mut slot = self.future.lock();
            match slot.as_mut() {
                Some(future) => {
                    let finished = future.as_mut().poll(&mut context).is_ready();
                    if finished {
                        *slot = None;
                    }
                    finished
                }
                None => true,
            }
        };
        if finished {
            self.state.store(DONE, Ordering::Release);
        } else if self
            .state
            .compare_exchange(RUNNING, IDLE, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            // Woken during the poll: it may have missed what the wake-up
            // announced, so poll again.
            self.state.store(QUEUED, Ordering::Release);
            self.enqueue();
        }
    }
}

impl Wake for Job {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        loop {
            let (from, to) = match self.state.load(Ordering::Acquire) {
                IDLE => (IDLE, QUEUED),
                RUNNING => (RUNNING, RUNNING_WOKEN),
                // Already queued, already marked, or finished.
                _ => return,
            };
            if self
                .state
                .compare_exchange(from, to, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                if to == QUEUED {
                    self.enqueue();
                }
                return;
            }
        }
    }
}

/// One CPU's executor: a queue of jobs and the task that polls them.
struct Executor {
    queue: SpinLock<VecDeque<Arc<Job>>>,
    worker: Once<Arc<Task>>,
    /// Set while the worker has nothing to do and is about to park or
    /// parked. Tells others that it could take work off them.
    idle: AtomicBool,
}

impl Executor {
    const fn new() -> Self {
        Self {
            queue: SpinLock::new(VecDeque::new()),
            worker: Once::new(),
            idle: AtomicBool::new(false),
        }
    }

    fn wake_worker(&self) {
        if let Some(worker) = self.worker.get() {
            worker.unpark();
        }
    }

    fn push(&self, job: Arc<Job>) {
        let backlog = {
            let mut queue = self.queue.lock();
            queue.push_back(job);
            queue.len()
        };
        self.wake_worker();
        // More waiting here than this worker is about to take: an executor
        // with nothing to do can come and help itself. Claiming its idle
        // flag keeps a burst of pushes from waking it over and over.
        if backlog > 1 {
            let helper = EXECUTORS[..cpu::online_count()]
                .iter()
                .find(|other| other.idle.swap(false, Ordering::AcqRel));
            if let Some(helper) = helper {
                helper.wake_worker();
            }
        }
    }

    fn pop(&self) -> Option<Arc<Job>> {
        self.queue.lock().pop_front()
    }
}

static EXECUTORS: [Executor; MAX_CPUS] = [const { Executor::new() }; MAX_CPUS];
static STARTED: AtomicBool = AtomicBool::new(false);

/// Take a job from another executor's queue.
fn steal(thief: usize) -> Option<Arc<Job>> {
    let online = cpu::online_count();
    (1..online).find_map(|offset| EXECUTORS[(thief + offset) % online].pop())
}

fn worker(index: usize) {
    loop {
        match EXECUTORS[index].pop().or_else(|| steal(index)) {
            Some(job) => job.run(index),
            None => {
                // A push to this executor after the checks above leaves a
                // wake-up token, so `park` returns at once. An offer of
                // work from another executor that is missed here only
                // costs parallelism: that executor still does the work.
                EXECUTORS[index].idle.store(true, Ordering::Release);
                task::park();
                EXECUTORS[index].idle.store(false, Ordering::Release);
            }
        }
    }
}

/// Start one executor per CPU. Call once, after the scheduling policy is
/// registered. Returns `false` if the executors were already started or a
/// worker task could not be created.
pub fn init() -> bool {
    if STARTED.swap(true, Ordering::AcqRel) {
        return false;
    }
    for (index, executor) in EXECUTORS.iter().enumerate().take(cpu::online_count()) {
        let class = Class::RealTime {
            priority: MAX_PRIORITY - 1,
            round_robin: false,
        };
        let task = kestrel_sched::spawn_with("executor", class, Some(index), move || worker(index));
        let Some(task) = task else {
            return false;
        };
        executor.worker.call_once(|| task);
    }
    true
}

/// What a spawned future leaves behind for whoever joins it.
struct Outcome<T> {
    value: SpinLock<Option<T>>,
    /// The joiner to tell when the value arrives.
    waiter: SpinLock<Option<Waker>>,
    finished: AtomicBool,
}

/// A handle to a spawned future. Await it for the future's output.
/// Dropping the handle lets the future run on unobserved.
pub struct JoinHandle<T> {
    outcome: Arc<Outcome<T>>,
}

impl<T> JoinHandle<T> {
    /// Whether the future has finished.
    pub fn is_finished(&self) -> bool {
        self.outcome.finished.load(Ordering::Acquire)
    }
}

impl<T> Future for JoinHandle<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<T> {
        let outcome = &self.outcome;
        if !outcome.finished.load(Ordering::Acquire) {
            *outcome.waiter.lock() = Some(context.waker().clone());
            // It may have finished between the check and the registration.
            if !outcome.finished.load(Ordering::Acquire) {
                return Poll::Pending;
            }
        }
        match outcome.value.lock().take() {
            Some(value) => Poll::Ready(value),
            None => panic!("a join handle was polled after it returned its value"),
        }
    }
}

/// Run `future` on the executor of the CPU the caller is on. Returns a
/// handle for its output.
pub fn spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    // The executor's, not the caller's: the heap of a domain may go before
    // the job does.
    let outcome = in_kernel_heap(|| {
        Arc::new(Outcome {
            value: SpinLock::new(None),
            waiter: SpinLock::new(None),
            finished: AtomicBool::new(false),
        })
    });
    let shared = outcome.clone();
    let wrapped = async move {
        let value = future.await;
        *shared.value.lock() = Some(value);
        shared.finished.store(true, Ordering::Release);
        let waiter = shared.waiter.lock().take();
        if let Some(waiter) = waiter {
            waiter.wake();
        }
    };
    let job = in_kernel_heap(|| {
        Arc::new(Job {
            future: Mutex::new(Some(Box::pin(wrapped))),
            state: AtomicU8::new(QUEUED),
            home: AtomicUsize::new(cpu::current_id() % cpu::online_count().max(1)),
        })
    });
    job.enqueue();
    JoinHandle { outcome }
}

/// Wakes a task blocked in [`block_on`].
struct TaskWaker {
    task: Arc<Task>,
    woken: AtomicBool,
}

impl Wake for TaskWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.woken.store(true, Ordering::Release);
        self.task.unpark();
    }
}

/// Run `future` to completion on the calling task, blocking the task while
/// the future waits. This is the bridge from ordinary task code into
/// futures; do not call it from inside a future.
pub fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = core::pin::pin!(future);
    // Whoever is to wake the task may do so after the domain it is in was
    // stopped, and its heap with it.
    let state = in_kernel_heap(|| {
        Arc::new(TaskWaker {
            task: Task::current(),
            woken: AtomicBool::new(false),
        })
    });
    let waker = Waker::from(state.clone());
    let mut context = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
            return value;
        }
        // `park` may return spuriously; only a real wake-up is a reason to
        // poll again.
        while !state.woken.swap(false, Ordering::AcqRel) {
            task::park();
        }
    }
}

/// Let other futures on this executor run, then continue.
pub async fn yield_now() {
    let mut yielded = false;
    core::future::poll_fn(|context| {
        if yielded {
            return Poll::Ready(());
        }
        yielded = true;
        context.waker().wake_by_ref();
        Poll::Pending
    })
    .await;
}

/// Complete at `deadline`, a point in time as [`time::now`] counts it.
pub async fn sleep_until(deadline: Duration) {
    let mut alarm = None;
    core::future::poll_fn(|context| {
        if time::now() >= deadline {
            return Poll::Ready(());
        }
        // One timer per sleep. A wake-up from elsewhere just polls again
        // and finds the deadline not reached.
        if alarm.is_none() {
            alarm = Some(kestrel_sched::wake_at(deadline, context.waker().clone()));
        }
        Poll::Pending
    })
    .await;
}

/// Complete after at least `duration`.
pub async fn sleep(duration: Duration) {
    sleep_until(time::now() + duration).await;
}

/// Complete when at least one interrupt has arrived on `line` since the
/// last wait, with the number that did.
pub async fn interrupt(line: &IrqLine) -> u64 {
    core::future::poll_fn(|context| line.poll_wait(context)).await
}
