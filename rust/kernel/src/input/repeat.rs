// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 1999-2002 Vojtech Pavlik

// Translated from the autorepeat part of Linux 7.3.5's
// drivers/input/input.c (GPL-2.0-only).

//! A key that is held down repeats: after a delay, and then again after
//! each period, its device sends it with value 2, until a key goes up.
//!
//! The core does it for devices with `EV_REP`. One task does it for all of
//! them, started with the first; Linux has a timer in each device.

use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;

use rust_alloc::vec::Vec;

use super::{
    EV_KEY, EV_REP, EV_SYN, InputDev, InputDevice, InputValue, REP_DELAY, REP_PERIOD, SYN_REPORT,
    State, devices,
};
use crate::error::{EINVAL, Result};
use crate::sync::WaitQueue;

/// What a device's keys do when held, in milliseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Repeat {
    /// `REP_DELAY` and `REP_PERIOD`.
    pub(super) rep: [i32; 2],
    key: u16,
    /// When the key is sent next.
    at: Option<Duration>,
}

fn millis(value: i32) -> Duration {
    Duration::from_millis(u64::try_from(value).unwrap_or(0))
}

impl InputDev {
    /// Have held keys repeat: `EV_REP`, with what `input_register_device`
    /// sets for it, 250 ms and then every 33.
    pub fn enable_autorepeat(&mut self) {
        self.evbit.assign(EV_REP, true);
        self.repeat.rep = [250, 33];
    }
}

impl InputDevice {
    /// The delay and the period of held keys in milliseconds
    /// (`EVIOCGREP`); `None` if they do not repeat.
    pub fn autorepeat(&self) -> Option<(i32, i32)> {
        let [delay, period] = self.state.lock().repeat.rep;
        self.dev.evbit.test(EV_REP).then_some((delay, period))
    }

    /// Change them (`EVIOCSREP`); 0 for either stops repeating, and a
    /// negative one is ignored.
    pub fn set_autorepeat(&self, delay: i32, period: i32) -> Result {
        if !self.dev.evbit.test(EV_REP) {
            return Err(EINVAL);
        }
        self.event(EV_REP, REP_DELAY, delay);
        self.event(EV_REP, REP_PERIOD, period);
        Ok(())
    }

    /// The frame was handed on: a key that went down is the one to repeat,
    /// and one that went up ends it (`input_pass_values`).
    pub(super) fn follow_keys(&self, frame: &[InputValue], now: Duration) {
        if !self.dev.evbit.test(EV_REP) {
            return;
        }
        let mut started = false;
        {
            let mut state = self.state.lock();
            let repeat = &mut state.repeat;
            for value in frame.iter().filter(|value| value.r#type == EV_KEY) {
                match value.value {
                    0 => repeat.at = None,
                    2 => {}
                    // input_start_autorepeat.
                    _ if repeat.rep.iter().all(|&time| time > 0) => {
                        repeat.key = value.code;
                        repeat.at = Some(now + millis(repeat.rep[usize::from(REP_DELAY)]));
                        started = true;
                    }
                    _ => {}
                }
            }
        }
        if started {
            CHANGED.store(true, Ordering::Release);
            WAKE.wake_all();
        }
    }

    /// Send the held key again if it is time to, `input_repeat_key`. When
    /// the next time is.
    #[cfg_attr(not(target_os = "none"), allow(dead_code))]
    pub(super) fn repeat_key(&self, now: Duration) -> Option<Duration> {
        let _order = self.in_order();
        let (frames, next) = {
            let state: &mut State = &mut self.state.lock();
            let at = state.repeat.at?;
            if at > now {
                return Some(at);
            }
            state.repeat.at = None;
            let key = state.repeat.key;
            if !state.registered || !state.key.test(key) {
                return None;
            }
            let frames: Vec<_> = [(EV_KEY, key, 2), (EV_SYN, SYN_REPORT, 1)]
                .into_iter()
                .filter_map(|(r#type, code, value)| self.handle(state, r#type, code, value))
                .collect();
            let period = state.repeat.rep[usize::from(REP_PERIOD)];
            if period > 0 {
                state.repeat.at = Some(now + millis(period));
            }
            (frames, state.repeat.at)
        };
        for frame in frames {
            self.pass(&frame);
        }
        next
    }
}

/// Send again what is due. When the next key is.
#[cfg_attr(not(target_os = "none"), allow(dead_code))]
fn repeat_keys(now: Duration) -> Option<Duration> {
    devices()
        .iter()
        .filter_map(|device| device.repeat_key(now))
        .min()
}

/// A key went down that repeats.
static CHANGED: AtomicBool = AtomicBool::new(false);
static WAKE: WaitQueue = WaitQueue::new();

/// Start the task, once.
pub(super) fn start() {
    #[cfg(target_os = "none")]
    {
        static STARTED: AtomicBool = AtomicBool::new(false);
        if !STARTED.swap(true, Ordering::AcqRel)
            && kestrel_sched::spawn("input-repeat", run).is_none()
        {
            STARTED.store(false, Ordering::Release);
            crate::pr_err!("input: no task for autorepeat\n");
        }
    }
}

#[cfg(target_os = "none")]
fn run() {
    let changed = || CHANGED.swap(false, Ordering::AcqRel).then_some(());
    loop {
        let now = crate::time::now();
        match repeat_keys(now) {
            Some(at) => {
                let wait = at.saturating_sub(now).as_nanos() as i64;
                let _ = WAKE.wait_until_timeout(crate::time::Delta::from_nanos(wait), changed);
            }
            None => WAKE.wait_until(changed),
        }
    }
}
