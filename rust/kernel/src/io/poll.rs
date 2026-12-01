// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Polling a device until a condition holds.

use crate::error::{ETIMEDOUT, Result};
use crate::time::delay::{fsleep, udelay};
use crate::time::{Delta, Instant, Monotonic};

/// Call `op` until `cond` holds for what it returns, sleeping
/// `sleep_delta` between calls, for at most `timeout_delta` (forever if
/// it is zero). Returns the value that satisfied `cond`, `op`'s error, or
/// `ETIMEDOUT`.
pub fn read_poll_timeout<Op, Cond, T>(
    mut op: Op,
    mut cond: Cond,
    sleep_delta: Delta,
    timeout_delta: Delta,
) -> Result<T>
where
    Op: FnMut() -> Result<T>,
    Cond: FnMut(&T) -> bool,
{
    let start = Instant::<Monotonic>::now();
    loop {
        let value = op()?;
        if cond(&value) {
            return Ok(value);
        }
        if !timeout_delta.is_zero() && start.elapsed() > timeout_delta {
            // One last look, as Linux does, in case the sleep overran.
            let value = op()?;
            return if cond(&value) {
                Ok(value)
            } else {
                Err(ETIMEDOUT)
            };
        }
        if !sleep_delta.is_zero() {
            fsleep(sleep_delta);
        }
    }
}

/// [`read_poll_timeout`] without sleeping: waits `delay_delta` between
/// calls by spinning, for code that must not sleep.
pub fn read_poll_timeout_atomic<Op, Cond, T>(
    mut op: Op,
    mut cond: Cond,
    delay_delta: Delta,
    timeout_delta: Delta,
) -> Result<T>
where
    Op: FnMut() -> Result<T>,
    Cond: FnMut(&T) -> bool,
{
    let start = Instant::<Monotonic>::now();
    loop {
        let value = op()?;
        if cond(&value) {
            return Ok(value);
        }
        if !timeout_delta.is_zero() && start.elapsed() > timeout_delta {
            return Err(ETIMEDOUT);
        }
        // Without a delay the simulated clock of the host tests would
        // never move; a nanosecond costs nothing on hardware.
        udelay(if delay_delta.is_zero() {
            Delta::from_nanos(1)
        } else {
            delay_delta
        });
    }
}
