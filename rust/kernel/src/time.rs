// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Time: spans ([`Delta`]), instants of the monotonic clock, and delays.
//!
//! In host tests the clock is simulated: it starts at zero and only moves
//! when something sleeps or delays, so polling loops end at once.

use core::marker::PhantomData;

/// A span of time, in nanoseconds; may be negative.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Delta {
    nanos: i64,
}

impl Delta {
    /// No time.
    pub const ZERO: Delta = Delta { nanos: 0 };

    /// `nanos` nanoseconds.
    pub const fn from_nanos(nanos: i64) -> Delta {
        Delta { nanos }
    }
    /// `micros` microseconds.
    pub const fn from_micros(micros: i64) -> Delta {
        Delta {
            nanos: micros.saturating_mul(1_000),
        }
    }
    /// `millis` milliseconds.
    pub const fn from_millis(millis: i64) -> Delta {
        Delta {
            nanos: millis.saturating_mul(1_000_000),
        }
    }
    /// `secs` seconds.
    pub const fn from_secs(secs: i64) -> Delta {
        Delta {
            nanos: secs.saturating_mul(1_000_000_000),
        }
    }
    /// Whether it is zero.
    pub const fn is_zero(self) -> bool {
        self.nanos == 0
    }
    /// Whether it is negative.
    pub const fn is_negative(self) -> bool {
        self.nanos < 0
    }
    /// In nanoseconds.
    pub const fn as_nanos(self) -> i64 {
        self.nanos
    }
    /// In microseconds, rounded up.
    pub const fn as_micros_ceil(self) -> i64 {
        self.nanos.saturating_add(999) / 1_000
    }
    /// In milliseconds, rounded down.
    pub const fn as_millis(self) -> i64 {
        self.nanos / 1_000_000
    }

    pub(crate) fn as_duration(self) -> core::time::Duration {
        core::time::Duration::from_nanos(self.nanos.max(0) as u64)
    }
}

impl core::ops::Add for Delta {
    type Output = Delta;
    fn add(self, other: Delta) -> Delta {
        Delta {
            nanos: self.nanos.saturating_add(other.nanos),
        }
    }
}

impl core::ops::Sub for Delta {
    type Output = Delta;
    fn sub(self, other: Delta) -> Delta {
        Delta {
            nanos: self.nanos.saturating_sub(other.nanos),
        }
    }
}

/// A clock source.
pub trait ClockSource {
    /// Now, in nanoseconds of this clock.
    fn ktime_get() -> i64;
}

/// The monotonic clock: time since boot.
pub struct Monotonic;

impl ClockSource for Monotonic {
    fn ktime_get() -> i64 {
        now().as_nanos() as i64
    }
}

/// An instant of clock `C`.
pub struct Instant<C: ClockSource> {
    nanos: i64,
    _clock: PhantomData<C>,
}

impl<C: ClockSource> Clone for Instant<C> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<C: ClockSource> Copy for Instant<C> {}

impl<C: ClockSource> Instant<C> {
    /// Now.
    pub fn now() -> Instant<C> {
        Instant {
            nanos: C::ktime_get(),
            _clock: PhantomData,
        }
    }

    /// The time since this instant.
    pub fn elapsed(&self) -> Delta {
        Instant::<C>::now() - *self
    }
}

impl<C: ClockSource> core::ops::Sub for Instant<C> {
    type Output = Delta;
    fn sub(self, other: Instant<C>) -> Delta {
        Delta::from_nanos(self.nanos.saturating_sub(other.nanos))
    }
}

#[cfg(target_os = "none")]
pub(crate) fn now() -> core::time::Duration {
    kestrel_core::time::now()
}

#[cfg(all(not(target_os = "none"), not(test)))]
static FAKE_NOW: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);

// Tests run side by side, a thread each. One that sleeps must not make time
// pass for another.
#[cfg(test)]
std::thread_local! {
    static FAKE_NOW: core::sync::atomic::AtomicU64 =
        const { core::sync::atomic::AtomicU64::new(0) };
}

/// Call `f` with the clock of the tests.
#[cfg(not(target_os = "none"))]
fn with_fake_now<T>(f: impl FnOnce(&core::sync::atomic::AtomicU64) -> T) -> T {
    #[cfg(test)]
    return FAKE_NOW.with(f);
    #[cfg(not(test))]
    f(&FAKE_NOW)
}

#[cfg(not(target_os = "none"))]
pub(crate) fn now() -> core::time::Duration {
    core::time::Duration::from_nanos(with_fake_now(|now| {
        now.load(core::sync::atomic::Ordering::Acquire)
    }))
}

#[cfg(not(target_os = "none"))]
fn advance(span: core::time::Duration) {
    with_fake_now(|now| {
        now.fetch_add(span.as_nanos() as u64, core::sync::atomic::Ordering::AcqRel)
    });
}

/// Delays.
pub mod delay {
    use super::Delta;

    /// Sleep for at least `delta`, letting other tasks run.
    pub fn fsleep(delta: Delta) {
        #[cfg(target_os = "none")]
        kestrel_sched::sleep(delta.as_duration());
        #[cfg(not(target_os = "none"))]
        super::advance(delta.as_duration());
    }

    /// Wait for at least `delta` without sleeping, for short waits.
    pub fn udelay(delta: Delta) {
        #[cfg(target_os = "none")]
        {
            let end = super::now() + delta.as_duration();
            while super::now() < end {
                core::hint::spin_loop();
            }
        }
        #[cfg(not(target_os = "none"))]
        super::advance(delta.as_duration());
    }

    /// Wait for at least `delta` without sleeping.
    pub fn ndelay(delta: Delta) {
        udelay(delta)
    }

    /// Sleep for `millis` milliseconds.
    pub fn msleep(millis: u32) {
        fsleep(Delta::from_millis(i64::from(millis)))
    }
}
