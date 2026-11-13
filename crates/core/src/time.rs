//! The monotonic clock and the periodic tick.

use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;

use crate::arch::{apic, regs, timer};

/// Timer interrupts per second on every CPU.
pub const TICK_HZ: u64 = 250;

/// TSC value when the clock was started.
static TSC_START: AtomicU64 = AtomicU64::new(0);
/// Nanoseconds per TSC increment as a 32.32 fixed-point number.
static NANOS_PER_TSC: AtomicU64 = AtomicU64::new(0);
/// Local APIC timer decrements between two ticks.
static TICK_PERIOD: AtomicU64 = AtomicU64::new(0);
/// Timer interrupts taken, summed over all CPUs.
static TICKS: AtomicU64 = AtomicU64::new(0);

/// Calibrate the clocks. Runs once on the boot CPU with interrupts masked.
pub(crate) fn init() {
    let calibration = timer::calibrate();
    assert!(
        calibration.tsc_hz > 0 && calibration.apic_timer_hz > 0,
        "clock calibration failed"
    );
    TSC_START.store(regs::rdtsc(), Ordering::Relaxed);
    NANOS_PER_TSC.store(
        ((1_000_000_000u128 << 32) / calibration.tsc_hz as u128) as u64,
        Ordering::Relaxed,
    );
    TICK_PERIOD.store(calibration.apic_timer_hz / TICK_HZ, Ordering::Relaxed);
    crate::info!(
        "clocks: TSC {} MHz, APIC timer {} MHz, tick {} Hz",
        calibration.tsc_hz / 1_000_000,
        calibration.apic_timer_hz / 1_000_000,
        TICK_HZ
    );
}

/// Start the periodic tick on the calling CPU.
pub(crate) fn start_tick() {
    apic::timer_start_periodic(TICK_PERIOD.load(Ordering::Relaxed) as u32);
}

/// Called from the timer interrupt.
pub(crate) fn on_tick() {
    TICKS.fetch_add(1, Ordering::Relaxed);
}

/// Time since the clock was started during boot.
pub fn now() -> Duration {
    let elapsed = regs::rdtsc().wrapping_sub(TSC_START.load(Ordering::Relaxed));
    let nanos = (elapsed as u128 * NANOS_PER_TSC.load(Ordering::Relaxed) as u128) >> 32;
    Duration::from_nanos(nanos as u64)
}

/// Timer interrupts taken so far, summed over all CPUs.
pub fn ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}
