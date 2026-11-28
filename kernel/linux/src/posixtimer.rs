// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! POSIX timers: `timer_create`, `timer_settime`, `timer_gettime`,
//! `timer_getoverrun` and `timer_delete`.
//!
//! A timer belongs to a process, counts on a clock (the wall clock, the
//! monotonic clock, or a CPU-time clock of the process or of a thread) and
//! when it expires sends a signal to the process or to one thread, or
//! nothing. Wall-clock and monotonic timers are kept by one kernel task,
//! which sleeps until the earliest; CPU-time timers are looked at when the
//! CPU time is (`check_cpu`).
//!
//! As on Linux, a periodic timer whose signal is still waiting to be taken
//! is not sent again: it is set again when the signal is taken
//! (`delivered`), and the periods that went by meanwhile are its overrun,
//! which `timer_getoverrun` reports, at most `INT_MAX`.

use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use core::time::Duration;

use kestrel_core::sync::{Once, SpinLock};
use kestrel_core::time;
use kestrel_sync::WaitQueue;
use kestrel_vfs::{Errno, Result};

use crate::family;
use crate::signal::SigInfo;

/// `si_code` of a timer's signal.
pub const SI_TIMER: i32 = -2;
/// The most timers a process has.
const MAX_TIMERS: usize = 1024;

/// Timers on a CPU-time clock, of every process. Changed under `TIMERS`'s
/// lock; read without it by [`has_cpu_timers`], which every system call
/// asks, so that it takes no lock all CPUs share while there are none.
static CPU_CLOCK_TIMERS: AtomicUsize = AtomicUsize::new(0);

fn on_cpu_clock(clock: Clock) -> bool {
    matches!(clock, Clock::Process | Clock::Thread(_))
}

/// What a timer counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Clock {
    /// The wall clock (`CLOCK_REALTIME` and its alarm form).
    Real,
    /// Time since boot (`CLOCK_MONOTONIC`, `CLOCK_BOOTTIME`...).
    Monotonic,
    /// The CPU time of the process, or of one of its threads.
    Process,
    Thread(u32),
}

/// What an expiry does: a signal, to the process or to one thread, with a
/// value; or nothing (`SIGEV_NONE`).
#[derive(Clone, Copy, Debug)]
pub struct Notify {
    pub signal: Option<(u8, u64)>,
    pub thread: Option<u32>,
}

#[derive(Clone, Copy, Debug)]
struct Timer {
    clock: Clock,
    notify: Notify,
    /// When it expires next, on its clock; `None` when disarmed.
    deadline: Option<Duration>,
    interval: Duration,
    /// Its signal was sent and not taken yet: it expired at `deadline`
    /// and waits to be set again.
    pending: bool,
    /// Expirations not signalled since the last signal was sent, and
    /// what the last signal taken carried.
    overrun: u64,
    last_overrun: i32,
}

static TIMERS: SpinLock<BTreeMap<(u32, i32), Timer>> = SpinLock::new(BTreeMap::new());
static TASK: Once<bool> = Once::new();
static CHANGED: WaitQueue = WaitQueue::new();
static NEWS: AtomicBool = AtomicBool::new(false);

/// A clock's time now. `cpu` gives the CPU time of the process or of a
/// thread, for the CPU-time clocks.
fn now_on(clock: Clock, cpu: &impl Fn(Clock) -> Option<Duration>) -> Option<Duration> {
    match clock {
        Clock::Real => Some(crate::process::wall_clock()),
        Clock::Monotonic => Some(time::now()),
        cpu_clock => cpu(cpu_clock),
    }
}

/// The CPU time of process `pid` (or of its thread) for a CPU-time clock.
fn cpu_time_of(pid: u32) -> impl Fn(Clock) -> Option<Duration> {
    move |clock| match clock {
        Clock::Process => family::find(pid).map(|process| process.times().total),
        Clock::Thread(tid) => family::find_thread(tid).map(|thread| thread.times().total),
        _ => None,
    }
}

/// `timer_create`: a new timer of process `pid`, its id. Without a
/// `notify`, it sends `SIGALRM` with its id as the value, as Linux does.
pub fn create(pid: u32, clock: Clock, notify: Option<Notify>) -> Result<i32> {
    let mut timers = TIMERS.lock();
    let mine = timers.range((pid, 0)..=(pid, i32::MAX));
    if mine.clone().count() >= MAX_TIMERS {
        return Err(Errno::EAGAIN);
    }
    // The lowest free id, from 0, as Linux hands them out.
    let mut id = 0;
    for (&(_, used), _) in mine {
        if used != id {
            break;
        }
        id += 1;
    }
    let notify = notify.unwrap_or(Notify {
        signal: Some((crate::signal::SIGALRM, id as u64)),
        thread: None,
    });
    if on_cpu_clock(clock) {
        CPU_CLOCK_TIMERS.fetch_add(1, Ordering::Release);
    }
    timers.insert(
        (pid, id),
        Timer {
            clock,
            notify,
            deadline: None,
            interval: Duration::ZERO,
            pending: false,
            overrun: 0,
            last_overrun: 0,
        },
    );
    Ok(id)
}

/// `timer_delete`.
pub fn delete(pid: u32, id: i32) -> Result<()> {
    let timer = TIMERS.lock().remove(&(pid, id)).ok_or(Errno::EINVAL)?;
    if on_cpu_clock(timer.clock) {
        CPU_CLOCK_TIMERS.fetch_sub(1, Ordering::Relaxed);
    }
    Ok(())
}

/// The process ended or called `execve`: its timers go.
pub fn delete_all(pid: u32) {
    TIMERS.lock().retain(|&(owner, _), timer| {
        let gone = owner == pid;
        if gone && on_cpu_clock(timer.clock) {
            CPU_CLOCK_TIMERS.fetch_sub(1, Ordering::Relaxed);
        }
        !gone
    });
}

/// What is left until the timer expires, and its interval.
fn left(timer: &Timer, now: Option<Duration>) -> (Duration, Duration) {
    let left = match (timer.deadline, now) {
        (Some(deadline), Some(now)) if !timer.pending => {
            // Expired but not looked at yet: about to go off.
            deadline.saturating_sub(now).max(Duration::from_nanos(1))
        }
        (Some(_), _) if timer.pending => timer.interval,
        _ => Duration::ZERO,
    };
    (left, timer.interval)
}

/// `timer_gettime`.
pub fn get(pid: u32, id: i32) -> Result<(Duration, Duration)> {
    let timer = *TIMERS.lock().get(&(pid, id)).ok_or(Errno::EINVAL)?;
    Ok(left(&timer, now_on(timer.clock, &cpu_time_of(pid))))
}

/// `timer_settime`: arm the timer to expire after `value` (at `value`
/// on its clock, `absolute`), then every `interval`; a zero value
/// disarms it. Gives what it was set to before.
pub fn set(
    pid: u32,
    id: i32,
    value: Duration,
    interval: Duration,
    absolute: bool,
) -> Result<(Duration, Duration)> {
    let cpu = cpu_time_of(pid);
    let mut timers = TIMERS.lock();
    let timer = timers.get_mut(&(pid, id)).ok_or(Errno::EINVAL)?;
    let now = now_on(timer.clock, &cpu);
    let old = left(timer, now);
    timer.pending = false;
    timer.overrun = 0;
    timer.interval = interval;
    timer.deadline = if value.is_zero() {
        None
    } else if absolute {
        Some(value)
    } else {
        Some(now.unwrap_or_default().saturating_add(value))
    };
    let clock = timer.clock;
    drop(timers);
    if matches!(clock, Clock::Process | Clock::Thread(_)) {
        if let Some(process) = family::find(pid) {
            process.cpu_timers_armed.store(true, Ordering::Relaxed);
        }
        crate::cpuwatch::watch();
    } else {
        start();
        NEWS.store(true, Ordering::Release);
        CHANGED.wake_all();
    }
    Ok(old)
}

/// `timer_getoverrun`.
pub fn overrun(pid: u32, id: i32) -> Result<i32> {
    TIMERS
        .lock()
        .get(&(pid, id))
        .map(|timer| timer.last_overrun)
        .ok_or(Errno::EINVAL)
}

/// Whether process `pid` has a CPU-time timer armed.
pub fn has_cpu_timers(pid: u32) -> bool {
    if CPU_CLOCK_TIMERS.load(Ordering::Acquire) == 0 {
        return false;
    }
    TIMERS
        .lock()
        .range((pid, 0)..=(pid, i32::MAX))
        .any(|(_, timer)| timer.deadline.is_some() && on_cpu_clock(timer.clock))
}

/// A timer is due at `now`: send its signal (unless the last one waits
/// still), and set it again if it sends none.
fn expire(
    pid: u32,
    id: i32,
    timer: &mut Timer,
    now: Duration,
    sends: &mut alloc::vec::Vec<(u32, i32, Notify)>,
) {
    let Some(deadline) = timer.deadline else {
        return;
    };
    if timer.notify.signal.is_none() {
        // Nothing to tell: it just goes on.
        timer.deadline = periodic_next(deadline, timer.interval, now).map(|(next, _)| next);
        return;
    }
    if timer.pending {
        return;
    }
    timer.pending = true;
    if timer.interval.is_zero() {
        timer.deadline = Some(deadline);
    }
    sends.push((pid, id, timer.notify));
}

/// The next expiry of a timer that expired at `deadline` with `interval`,
/// past `now`, and how many periods went by unsignalled.
fn periodic_next(deadline: Duration, interval: Duration, now: Duration) -> Option<(Duration, u64)> {
    if interval.is_zero() {
        return None;
    }
    let late = now.saturating_sub(deadline).as_nanos();
    let periods = (late / interval.as_nanos()) as u64;
    let next = deadline
        .as_nanos()
        .saturating_add(interval.as_nanos() * (u128::from(periods) + 1));
    Some((
        Duration::from_nanos(next.min(u128::from(u64::MAX)) as u64),
        periods,
    ))
}

/// Send the signals of the timers that expired.
fn send(sends: alloc::vec::Vec<(u32, i32, Notify)>) {
    for (pid, id, notify) in sends {
        let Some((number, value)) = notify.signal else {
            continue;
        };
        let info = SigInfo {
            value,
            // si_timerid and si_overrun are where a sender's pid and uid
            // are.
            ..SigInfo::from_process(number, SI_TIMER, id as u32, 0)
        };
        let target = family::find(pid);
        match notify.thread.and_then(family::find_thread) {
            Some(thread) => {
                thread.send_info(info);
            }
            None => {
                if let Some(process) = target {
                    process.send_info(info);
                }
            }
        }
    }
}

/// A timer's signal was taken by process `pid`: it is set again for its
/// next period, and the periods missed since it expired are its overrun.
pub fn delivered(pid: u32, id: i32) {
    let cpu = cpu_time_of(pid);
    let mut timers = TIMERS.lock();
    let Some(timer) = timers.get_mut(&(pid, id)) else {
        return;
    };
    if !timer.pending {
        return;
    }
    timer.pending = false;
    let now = now_on(timer.clock, &cpu).unwrap_or_default();
    match timer
        .deadline
        .and_then(|deadline| periodic_next(deadline, timer.interval, now))
    {
        Some((next, periods)) => {
            timer.last_overrun = (timer.overrun + periods).min(i32::MAX as u64) as i32;
            timer.deadline = Some(next);
        }
        None => {
            timer.last_overrun = timer.overrun.min(i32::MAX as u64) as i32;
            timer.deadline = None;
        }
    }
    timer.overrun = 0;
    drop(timers);
    NEWS.store(true, Ordering::Release);
    CHANGED.wake_all();
}

/// The CPU time of process `pid` passed: its CPU-time timers that are due
/// go off.
pub fn check_cpu(pid: u32) {
    let cpu = cpu_time_of(pid);
    let mut sends = alloc::vec::Vec::new();
    {
        let mut timers = TIMERS.lock();
        for (&(owner, id), timer) in timers.range_mut((pid, 0)..=(pid, i32::MAX)) {
            if !matches!(timer.clock, Clock::Process | Clock::Thread(_)) {
                continue;
            }
            let (Some(deadline), Some(now)) = (timer.deadline, now_on(timer.clock, &cpu)) else {
                continue;
            };
            if now >= deadline {
                expire(owner, id, timer, now, &mut sends);
            }
        }
    }
    send(sends);
}

fn start() {
    TASK.call_once(|| kestrel_sched::spawn("posix timers", run).is_some());
}

/// The kernel task of the wall-clock and monotonic timers.
fn run() {
    loop {
        NEWS.store(false, Ordering::Release);
        let mono = time::now();
        let real = crate::process::wall_clock();
        let mut sends = alloc::vec::Vec::new();
        // The earliest next expiry, as a monotonic time.
        let mut next: Option<Duration> = None;
        {
            let mut timers = TIMERS.lock();
            for (&(pid, id), timer) in timers.iter_mut() {
                let now = match timer.clock {
                    Clock::Real => real,
                    Clock::Monotonic => mono,
                    _ => continue,
                };
                let Some(deadline) = timer.deadline else {
                    continue;
                };
                if !timer.pending && deadline <= now {
                    expire(pid, id, timer, now, &mut sends);
                }
                if let (Some(deadline), false) = (timer.deadline, timer.pending) {
                    let at = mono + deadline.saturating_sub(now);
                    next = Some(next.map_or(at, |next| next.min(at)));
                }
            }
        }
        send(sends);
        let wake = || NEWS.load(Ordering::Acquire).then_some(());
        match next {
            None => CHANGED.wait_until(wake),
            Some(at) => {
                let _ = CHANGED.wait_until_timeout(at.saturating_sub(time::now()), wake);
            }
        }
    }
}
