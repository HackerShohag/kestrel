// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The monotonic clock and the per-CPU timer.
//!
//! Until a policy says otherwise every CPU takes a periodic tick. A policy
//! that registers a [`TimerHandler`] takes over: from then on each CPU's
//! timer fires only when the handler asked for it, which allows a CPU with
//! nothing to time to take no timer interrupts at all.

use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;

use crate::arch::timer;
use crate::cpu;
use crate::sync::{IrqGuard, Once};

/// Timer interrupts per second on every CPU while no [`TimerHandler`] is
/// registered.
pub const TICK_HZ: u64 = 250;

/// Value of the free-running counter when the clock was started.
static COUNTER_START: AtomicU64 = AtomicU64::new(0);
/// Nanoseconds per counter increment as a 32.32 fixed-point number.
static NANOS_PER_COUNT: AtomicU64 = AtomicU64::new(0);
/// Decrements of the interrupt timer per second.
static TIMER_HZ: AtomicU64 = AtomicU64::new(0);
/// Timer interrupts taken, summed over all CPUs.
static TICKS: AtomicU64 = AtomicU64::new(0);

/// Find out how fast the clocks run. Runs once on the boot CPU with
/// interrupts masked.
pub(crate) fn init() {
    let rates = timer::init();
    assert!(
        rates.counter_hz > 0 && rates.timer_hz > 0,
        "the clocks could not be measured"
    );
    COUNTER_START.store(timer::counter(), Ordering::Relaxed);
    NANOS_PER_COUNT.store(
        ((1_000_000_000u128 << 32) / rates.counter_hz as u128) as u64,
        Ordering::Relaxed,
    );
    TIMER_HZ.store(rates.timer_hz, Ordering::Relaxed);
    crate::info!(
        "clocks: counter {} MHz, timer {} MHz, tick {} Hz",
        rates.counter_hz / 1_000_000,
        rates.timer_hz / 1_000_000,
        TICK_HZ
    );
}

/// Start the periodic tick on the calling CPU.
pub(crate) fn start_tick() {
    timer::start_periodic(TIMER_HZ.load(Ordering::Relaxed) / TICK_HZ);
}

/// Decides when each CPU's timer fires. Implemented by the scheduling
/// policy.
pub trait TimerHandler: Sync {
    /// Something happened on `cpu` that the policy may want to react to:
    /// its timer fired or another CPU asked it to look at its queues.
    /// Called with interrupts masked, in interrupt context.
    ///
    /// Returns the time (as [`now`] counts it) at which the timer should
    /// fire next, or `None` to leave it off.
    fn fired(&self, cpu: usize, now: Duration) -> Option<Duration>;
}

static HANDLER: Once<&'static dyn TimerHandler> = Once::new();

/// Hand the per-CPU timers to `handler`. Each CPU switches from the
/// periodic tick at its next timer interrupt. Only the first call has an
/// effect; returns whether this call was it.
pub fn set_timer_handler(handler: &'static dyn TimerHandler) -> bool {
    let mut first = false;
    HANDLER.call_once(|| {
        first = true;
        handler
    });
    first
}

/// Program the calling CPU's timer. Interrupts must be masked.
fn program(deadline: Option<Duration>) {
    match deadline {
        None => timer::stop(),
        Some(deadline) => {
            let delay = deadline.saturating_sub(now()).as_nanos();
            let ticks = delay * TIMER_HZ.load(Ordering::Relaxed) as u128 / 1_000_000_000;
            // A delay beyond the counter's range fires early; the handler
            // then finds nothing due and asks again.
            timer::start_oneshot(ticks.min(u64::MAX as u128) as u64);
        }
    }
}

/// Make the timer of the CPU the caller is running on fire at `deadline`,
/// or switch it off with `None`. This replaces the previous setting.
///
/// Mask interrupts around the decision and this call (hold an
/// [`IrqGuard`]) so that both happen on the same CPU.
pub fn arm(deadline: Option<Duration>) {
    let _irq = IrqGuard::new();
    program(deadline);
}

/// Called from the timer interrupt (`timer` is true) and from the
/// reschedule interrupt.
pub(crate) fn on_event(timer: bool) {
    if timer {
        TICKS.fetch_add(1, Ordering::Relaxed);
    }
    if let Some(handler) = HANDLER.get() {
        let irq = IrqGuard::new();
        let next = handler.fired(cpu::local(&irq).index(), now());
        program(next);
    }
}

/// Time since the clock was started during boot.
pub fn now() -> Duration {
    let elapsed = timer::counter().wrapping_sub(COUNTER_START.load(Ordering::Relaxed));
    let nanos = (elapsed as u128 * NANOS_PER_COUNT.load(Ordering::Relaxed) as u128) >> 32;
    Duration::from_nanos(nanos as u64)
}

/// Timer interrupts taken so far, summed over all CPUs.
pub fn ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}
