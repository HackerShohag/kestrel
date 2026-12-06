// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for the blocking synchronisation primitives.

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use core::time::Duration;

use kestrel_core::sync::lockdep;
use kestrel_core::task::{self, Task};
use kestrel_core::{cpu, time};
use kestrel_sync::{Condvar, Mutex, RwLock, Semaphore, SpinLock, WaitQueue, channel};

fn oom() -> String {
    String::from("out of memory")
}

fn join_all(tasks: &[Arc<Task>]) {
    for task in tasks {
        task.join();
    }
}

pub fn mutex_excludes() -> Result<(), String> {
    // Tasks on every CPU increment a plain integer under the mutex and
    // give up the CPU in the middle of the critical section, so that
    // others have to block.
    const ROUNDS: usize = 300;
    let tasks_count = 3 * cpu::online_count();
    let counter = Arc::new(Mutex::new(0usize));
    let inside = Arc::new(AtomicBool::new(false));
    let overlaps = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::new();
    for index in 0..tasks_count {
        let (counter, inside, overlaps) = (counter.clone(), inside.clone(), overlaps.clone());
        let task = kestrel_sched::spawn("locker", move || {
            for round in 0..ROUNDS {
                let mut guard = counter.lock();
                if inside.swap(true, Ordering::AcqRel) {
                    overlaps.fetch_add(1, Ordering::Relaxed);
                }
                let value = *guard;
                if (round + index) % 4 == 0 {
                    task::yield_now();
                }
                *guard = value + 1;
                inside.store(false, Ordering::Release);
            }
        })
        .ok_or_else(oom)?;
        tasks.push(task);
    }
    join_all(&tasks);
    check!(
        overlaps.load(Ordering::Relaxed) == 0,
        "two tasks were inside the mutex at once"
    );
    let total = *counter.lock();
    check!(
        total == tasks_count * ROUNDS,
        "the counter is {} instead of {}",
        total,
        tasks_count * ROUNDS
    );

    let held = counter.lock();
    check!(
        counter.try_lock().is_none(),
        "try_lock succeeded on a held mutex"
    );
    drop(held);
    check!(
        counter.try_lock().is_some(),
        "try_lock failed on a free mutex"
    );
    Ok(())
}

pub fn rwlock_readers_and_writers() -> Result<(), String> {
    // Writers keep the two halves of a pair equal, but only at the end of
    // their critical section. A reader that ever sees them differ got in
    // while a writer was inside.
    const ROUNDS: usize = 200;
    let pair = Arc::new(RwLock::new((0u64, 0u64)));
    let torn = Arc::new(AtomicUsize::new(0));
    let most_readers = Arc::new(AtomicUsize::new(0));
    let readers_inside = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::new();
    for index in 0..4 * cpu::online_count() {
        let (pair, torn, most_readers, readers_inside) = (
            pair.clone(),
            torn.clone(),
            most_readers.clone(),
            readers_inside.clone(),
        );
        let writer = index % 4 == 0;
        let task = kestrel_sched::spawn("rw", move || {
            for _ in 0..ROUNDS {
                if writer {
                    let mut guard = pair.write();
                    guard.0 += 1;
                    task::yield_now();
                    guard.1 += 1;
                } else {
                    let guard = pair.read();
                    let now = readers_inside.fetch_add(1, Ordering::AcqRel) + 1;
                    most_readers.fetch_max(now, Ordering::Relaxed);
                    if guard.0 != guard.1 {
                        torn.fetch_add(1, Ordering::Relaxed);
                    }
                    task::yield_now();
                    readers_inside.fetch_sub(1, Ordering::AcqRel);
                }
            }
        })
        .ok_or_else(oom)?;
        tasks.push(task);
    }
    join_all(&tasks);
    check!(
        torn.load(Ordering::Relaxed) == 0,
        "a reader saw a half-finished write"
    );
    let writers = cpu::online_count();
    let (a, b) = *pair.read();
    check!(
        a == b && a as usize == writers * ROUNDS,
        "the pair ended as ({}, {})",
        a,
        b
    );
    check!(
        most_readers.load(Ordering::Relaxed) >= 2,
        "readers never shared the lock"
    );
    Ok(())
}

pub fn condvar_queue() -> Result<(), String> {
    // A bounded queue between producers and consumers.
    const CAPACITY: usize = 4;
    const PER_PRODUCER: usize = 250;
    const PRODUCERS: usize = 4;
    const CONSUMERS: usize = 3;
    struct Channel {
        queue: Mutex<VecDeque<usize>>,
        not_empty: Condvar,
        not_full: Condvar,
    }
    let channel = Arc::new(Channel {
        queue: Mutex::new(VecDeque::new()),
        not_empty: Condvar::new(),
        not_full: Condvar::new(),
    });
    let sum = Arc::new(AtomicUsize::new(0));
    let received = Arc::new(AtomicUsize::new(0));
    let overfull = Arc::new(AtomicUsize::new(0));
    let total = PRODUCERS * PER_PRODUCER;
    let mut tasks = Vec::new();
    for producer in 0..PRODUCERS {
        let (channel, overfull) = (channel.clone(), overfull.clone());
        let task = kestrel_sched::spawn("producer", move || {
            for item in 0..PER_PRODUCER {
                let guard = channel.queue.lock();
                let mut guard = channel
                    .not_full
                    .wait_while(guard, |queue| queue.len() >= CAPACITY);
                guard.push_back(producer * PER_PRODUCER + item);
                if guard.len() > CAPACITY {
                    overfull.fetch_add(1, Ordering::Relaxed);
                }
                drop(guard);
                channel.not_empty.notify_one();
            }
        })
        .ok_or_else(oom)?;
        tasks.push(task);
    }
    for _ in 0..CONSUMERS {
        let (channel, sum, received) = (channel.clone(), sum.clone(), received.clone());
        let task = kestrel_sched::spawn("consumer", move || {
            loop {
                let mut guard = channel.queue.lock();
                // `usize::MAX` in the queue tells a consumer to stop.
                guard = channel
                    .not_empty
                    .wait_while(guard, |queue| queue.is_empty());
                let item = guard.pop_front().expect("the queue is not empty");
                drop(guard);
                channel.not_full.notify_one();
                if item == usize::MAX {
                    return;
                }
                sum.fetch_add(item, Ordering::Relaxed);
                received.fetch_add(1, Ordering::Relaxed);
            }
        })
        .ok_or_else(oom)?;
        tasks.push(task);
    }
    join_all(&tasks[..PRODUCERS]);
    for _ in 0..CONSUMERS {
        let guard = channel.queue.lock();
        let mut guard = channel
            .not_full
            .wait_while(guard, |queue| queue.len() >= CAPACITY);
        guard.push_back(usize::MAX);
        drop(guard);
        channel.not_empty.notify_one();
    }
    join_all(&tasks[PRODUCERS..]);
    check!(
        received.load(Ordering::Relaxed) == total,
        "{} of {} items arrived",
        received.load(Ordering::Relaxed),
        total
    );
    check!(
        sum.load(Ordering::Relaxed) == total * (total - 1) / 2,
        "the items do not add up"
    );
    check!(
        overfull.load(Ordering::Relaxed) == 0,
        "the queue grew beyond its capacity"
    );

    // Nobody notifies: the timed wait gives up.
    let lonely = Condvar::new();
    let mutex = Mutex::new(());
    let start = time::now();
    let (_guard, timed_out) = lonely.wait_timeout(mutex.lock(), Duration::from_millis(10));
    check!(timed_out, "a wait that nobody notified did not time out");
    check!(
        time::now() - start >= Duration::from_millis(10),
        "the timed wait returned early"
    );
    Ok(())
}

pub fn semaphore_limits() -> Result<(), String> {
    const PERMITS: usize = 3;
    let semaphore = Arc::new(Semaphore::new(PERMITS));
    let inside = Arc::new(AtomicUsize::new(0));
    let most = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::new();
    for _ in 0..4 * cpu::online_count() {
        let (semaphore, inside, most) = (semaphore.clone(), inside.clone(), most.clone());
        let task = kestrel_sched::spawn("permit", move || {
            for _ in 0..20 {
                semaphore.acquire();
                let now = inside.fetch_add(1, Ordering::AcqRel) + 1;
                most.fetch_max(now, Ordering::Relaxed);
                task::yield_now();
                inside.fetch_sub(1, Ordering::AcqRel);
                semaphore.release();
            }
        })
        .ok_or_else(oom)?;
        tasks.push(task);
    }
    join_all(&tasks);
    let most = most.load(Ordering::Relaxed);
    check!(most <= PERMITS, "{} tasks held a permit at once", most);
    check!(
        semaphore.available() == PERMITS,
        "{} permits are left",
        semaphore.available()
    );

    // With every permit taken, a timed acquire gives up and a release lets
    // a blocked task through.
    for _ in 0..PERMITS {
        check!(semaphore.try_acquire(), "a free permit could not be taken");
    }
    check!(
        !semaphore.try_acquire(),
        "a permit was taken from an empty semaphore"
    );
    check!(
        !semaphore.acquire_timeout(Duration::from_millis(5)),
        "the timed acquire did not time out"
    );
    let waiter = {
        let semaphore = semaphore.clone();
        kestrel_sched::spawn("blocked", move || semaphore.acquire()).ok_or_else(oom)?
    };
    kestrel_sched::sleep(Duration::from_millis(5));
    check!(
        !waiter.is_finished(),
        "a task got through an empty semaphore"
    );
    semaphore.release();
    waiter.join();
    Ok(())
}

pub fn wait_queue() -> Result<(), String> {
    let queue = Arc::new(WaitQueue::new());
    let ready = Arc::new(AtomicBool::new(false));
    let waiters = 2 * cpu::online_count();
    let mut tasks = Vec::new();
    for _ in 0..waiters {
        let (queue, ready) = (queue.clone(), ready.clone());
        let task = kestrel_sched::spawn("waiter", move || {
            queue.wait_until(|| ready.load(Ordering::Acquire).then_some(()));
        })
        .ok_or_else(oom)?;
        tasks.push(task);
    }
    kestrel_sched::sleep(Duration::from_millis(10));
    check!(
        tasks.iter().all(|task| !task.is_finished()),
        "a waiter got through before the condition held"
    );
    ready.store(true, Ordering::Release);
    queue.wake_all();
    join_all(&tasks);

    let never = WaitQueue::new();
    let result = never.wait_until_timeout(Duration::from_millis(5), || None::<()>);
    check!(
        result.is_none(),
        "a condition that never holds was reported as met"
    );
    check!(!never.wake_one(), "an empty queue reported a waiter");
    Ok(())
}

pub fn channel_between_cpus() -> Result<(), String> {
    // A small ring between two CPUs, so that both sides have to block now
    // and then. Everything must arrive, once, in order.
    const COUNT: u64 = 20_000;
    let (mut sender, mut receiver) = channel::spsc::<u64>(16);
    let cpus = cpu::online_count();
    let producer = kestrel_sched::spawn_on(0, "sender", move || {
        for value in 0..COUNT {
            if sender.send(value).is_err() {
                return;
            }
        }
        // Dropping the sender ends the stream.
    })
    .ok_or_else(oom)?;
    let out_of_order = Arc::new(AtomicUsize::new(0));
    let received = Arc::new(AtomicUsize::new(0));
    let consumer = {
        let (out_of_order, received) = (out_of_order.clone(), received.clone());
        kestrel_sched::spawn_on(cpus - 1, "receiver", move || {
            let mut expected = 0;
            while let Some(value) = receiver.recv() {
                if value != expected {
                    out_of_order.fetch_add(1, Ordering::Relaxed);
                }
                expected = value + 1;
                received.fetch_add(1, Ordering::Relaxed);
            }
        })
        .ok_or_else(oom)?
    };
    let done = super::wait_until(Duration::from_secs(30), || {
        producer.is_finished() && consumer.is_finished()
    });
    check!(
        done,
        "stuck after {} values: sender is {:?}, receiver is {:?}",
        received.load(Ordering::Relaxed),
        producer.state(),
        consumer.state()
    );
    check!(
        received.load(Ordering::Relaxed) == COUNT as usize,
        "{} of {} values arrived",
        received.load(Ordering::Relaxed),
        COUNT
    );
    check!(
        out_of_order.load(Ordering::Relaxed) == 0,
        "values arrived out of order"
    );

    // A receiver that is already blocked when the sender goes away must
    // be told, and a sender blocked on a full channel likewise.
    let (sender, mut receiver) = channel::spsc::<u32>(2);
    let saw_end = Arc::new(AtomicBool::new(false));
    let blocked_receiver = {
        let saw_end = saw_end.clone();
        kestrel_sched::spawn("blocked receiver", move || {
            saw_end.store(receiver.recv().is_none(), Ordering::Release);
        })
        .ok_or_else(oom)?
    };
    kestrel_sched::sleep(Duration::from_millis(5));
    check!(
        !blocked_receiver.is_finished(),
        "recv returned on an empty, open channel"
    );
    drop(sender);
    let ended = super::wait_until(Duration::from_secs(10), || blocked_receiver.is_finished());
    check!(
        ended,
        "a blocked receiver was not woken when the sender went away"
    );
    check!(
        saw_end.load(Ordering::Acquire),
        "the receiver got a value from a closed, empty channel"
    );

    let (mut sender, receiver) = channel::spsc::<u32>(2);
    let refused = Arc::new(AtomicBool::new(false));
    let blocked_sender = {
        let refused = refused.clone();
        kestrel_sched::spawn("blocked sender", move || {
            let filled = sender.send(1).is_ok() && sender.send(2).is_ok();
            refused.store(filled && sender.send(3) == Err(3), Ordering::Release);
        })
        .ok_or_else(oom)?
    };
    kestrel_sched::sleep(Duration::from_millis(5));
    check!(
        !blocked_sender.is_finished(),
        "send returned on a full, open channel"
    );
    drop(receiver);
    let ended = super::wait_until(Duration::from_secs(10), || blocked_sender.is_finished());
    check!(
        ended,
        "a blocked sender was not woken when the receiver went away"
    );
    check!(
        refused.load(Ordering::Acquire),
        "the blocked send did not hand its value back"
    );

    // A sender whose receiver is gone gets its value back.
    let (mut sender, receiver) = channel::spsc::<u32>(2);
    drop(receiver);
    check!(
        sender.send(7) == Err(7),
        "sending into a closed channel succeeded"
    );
    // Without blocking: full means the value comes back.
    let (mut sender, mut receiver) = channel::spsc::<u32>(2);
    check!(
        sender.try_send(1).is_ok() && sender.try_send(2).is_ok(),
        "an empty channel refused values"
    );
    check!(
        sender.try_send(3) == Err(3),
        "a full channel accepted a value"
    );
    check!(
        receiver.try_recv() == Some(1) && receiver.try_recv() == Some(2),
        "values came out wrong"
    );
    check!(
        receiver.try_recv().is_none(),
        "an empty channel produced a value"
    );
    Ok(())
}

pub fn lock_order_checker() -> Result<(), String> {
    if !lockdep::enabled() {
        kestrel_core::kprintln!("        (release build: the lock-order checker is compiled out)");
        return Ok(());
    }
    // Each lock is created on its own line, so each is its own class.
    static FIRST: SpinLock<()> = SpinLock::new(());
    static SECOND: SpinLock<()> = SpinLock::new(());
    static OUTER: Mutex<()> = Mutex::new(());
    static INNER: Mutex<()> = Mutex::new(());

    // One order, used consistently, is fine however often it is repeated.
    let clean = lockdep::violation_count();
    for _ in 0..3 {
        let _first = FIRST.lock();
        let _second = SECOND.lock();
    }
    for _ in 0..3 {
        let _outer = OUTER.lock();
        let _inner = INNER.lock();
    }
    check!(
        lockdep::violation_count() == clean,
        "a consistent lock order was reported"
    );

    // From here on the test breaks the rules on purpose; report, do not
    // panic. Nothing else runs in between: these locks are private.
    lockdep::set_fatal(false);

    // kestrel-rfl's locks wrap the core's; each must still be the class
    // of the line that creates it, not of the wrapper. Otherwise any two
    // of them held at once look like one class taken twice (a regulator
    // switching its enable line did exactly that).
    static RFL_OUTER: kernel::sync::SpinLock<()> = kernel::sync::SpinLock::__new(());
    static RFL_INNER: kernel::sync::SpinLock<()> = kernel::sync::SpinLock::__new(());
    static RFL_MUTEX: kernel::sync::Mutex<()> = kernel::sync::Mutex::__new(());
    let before_rfl = lockdep::violation_count();
    {
        let _mutex = RFL_MUTEX.lock();
        let _outer = RFL_OUTER.lock();
        let _inner = RFL_INNER.lock();
    }
    let after_rfl = lockdep::violation_count();

    let before = lockdep::violation_count();
    {
        let _second = SECOND.lock();
        let _first = FIRST.lock();
    }
    let after_spin = lockdep::violation_count();
    {
        let _inner = INNER.lock();
        let _outer = OUTER.lock();
    }
    let after_blocking = lockdep::violation_count();
    {
        let _first = FIRST.lock();
        let _outer = OUTER.lock();
    }
    let after_mixed = lockdep::violation_count();
    lockdep::set_fatal(true);

    check!(
        after_rfl == before_rfl,
        "two kestrel-rfl locks from different lines gave {} reports",
        after_rfl - before_rfl
    );
    check!(
        after_spin == before + 1,
        "an inverted spin-lock order gave {} reports",
        after_spin - before
    );
    check!(
        after_blocking == after_spin + 1,
        "an inverted mutex order gave {} reports",
        after_blocking - after_spin
    );
    check!(
        after_mixed == after_blocking + 1,
        "a mutex taken under a spin lock gave {} reports",
        after_mixed - after_blocking
    );
    Ok(())
}
