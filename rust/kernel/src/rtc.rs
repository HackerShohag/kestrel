// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Real-time clocks.
//!
//! Linux's Rust crate has no RTC API yet, so this one is Kestrel's, shaped
//! like Linux's C one: a driver implements [`RtcOps`] (Linux's
//! `rtc_class_ops`) and registers it ([`Registration`]), which makes it
//! `rtc0`, `rtc1` and so on. The kernel reads the wall clock from `rtc0`
//! at boot, and `/dev/rtcN` reaches the clocks from programs. A driver
//! reports an alarm with [`RtcDevice::update_irq`].
//!
//! Times are [`RtcTime`], Linux's `struct rtc_time`: broken down, in
//! UTC, the year counted from 1900 and the month from 0.

use kestrel_core::sync::SpinLock;
use rust_alloc::sync::Arc;

use crate::sync::Arc as KArc;
use rust_alloc::vec::Vec;

use crate::device::{Bound, Device};
use crate::error::{EINVAL, ERANGE, Result};

/// A broken-down time, Linux's `struct rtc_time`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RtcTime {
    pub tm_sec: i32,
    pub tm_min: i32,
    pub tm_hour: i32,
    /// Day of the month, from 1.
    pub tm_mday: i32,
    /// Month, from 0.
    pub tm_mon: i32,
    /// Years since 1900.
    pub tm_year: i32,
    /// Day of the week, from 0 for Sunday.
    pub tm_wday: i32,
    /// Day of the year, from 0.
    pub tm_yday: i32,
    pub tm_isdst: i32,
}

/// An alarm, Linux's `struct rtc_wkalrm`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RtcWkAlrm {
    /// Whether the alarm interrupt is enabled.
    pub enabled: bool,
    /// Whether the alarm has fired and not been acknowledged.
    pub pending: bool,
    /// When it fires.
    pub time: RtcTime,
}

/// What [`RtcDevice::update_irq`] reports: Linux's `RTC_IRQF` and the
/// kinds of event.
pub mod events {
    /// An interrupt happened.
    pub const RTC_IRQF: u64 = 0x80;
    /// A periodic interrupt.
    pub const RTC_PF: u64 = 0x40;
    /// An alarm.
    pub const RTC_AF: u64 = 0x20;
    /// An update (once a second).
    pub const RTC_UF: u64 = 0x10;
}

/// Days from 1970-01-01 to `year`-`month`-`day` (month from 1), in the
/// proleptic Gregorian calendar.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let month_index = (month + 9) % 12;
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn is_leap(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || year % 400 == 0
}

/// Days in `month` (from 0) of `year`.
pub fn rtc_month_days(month: u32, year: u32) -> i32 {
    const DAYS: [i32; 12] = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let leap = month == 1 && is_leap(i64::from(year));
    DAYS[month as usize % 12] + i32::from(leap)
}

/// Seconds since 1970 to a broken-down time.
pub fn rtc_time64_to_tm(time: i64) -> RtcTime {
    let days = time.div_euclid(86_400);
    let seconds = time.rem_euclid(86_400);
    // The civil date of `days` (Howard Hinnant's algorithm).
    let shifted = days + 719_468;
    let era = shifted.div_euclid(146_097);
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    RtcTime {
        tm_sec: (seconds % 60) as i32,
        tm_min: (seconds / 60 % 60) as i32,
        tm_hour: (seconds / 3600) as i32,
        tm_mday: day as i32,
        tm_mon: (month - 1) as i32,
        tm_year: (year - 1900) as i32,
        // 1970-01-01 was a Thursday.
        tm_wday: (days + 4).rem_euclid(7) as i32,
        tm_yday: (days - days_from_civil(year, 1, 1)) as i32,
        tm_isdst: 0,
    }
}

/// A broken-down time to seconds since 1970.
pub fn rtc_tm_to_time64(tm: &RtcTime) -> i64 {
    let days = days_from_civil(
        i64::from(tm.tm_year) + 1900,
        i64::from(tm.tm_mon) + 1,
        i64::from(tm.tm_mday),
    );
    days * 86_400 + i64::from(tm.tm_hour) * 3600 + i64::from(tm.tm_min) * 60 + i64::from(tm.tm_sec)
}

/// `EINVAL` unless every field of `tm` is in range.
pub fn rtc_valid_tm(tm: &RtcTime) -> Result {
    let year = tm.tm_year + 1900;
    let valid = year >= 1970
        && (0..12).contains(&tm.tm_mon)
        && tm.tm_mday >= 1
        && tm.tm_mday <= rtc_month_days(tm.tm_mon as u32, year as u32)
        && (0..24).contains(&tm.tm_hour)
        && (0..60).contains(&tm.tm_min)
        && (0..60).contains(&tm.tm_sec);
    if valid { Ok(()) } else { Err(EINVAL) }
}

/// What a real-time clock driver provides, Linux's `rtc_class_ops`.
/// Methods a clock lacks keep their default, which fails with `EINVAL`.
pub trait RtcOps: Send + Sync + 'static {
    /// The current time.
    fn read_time(&self) -> Result<RtcTime>;
    /// Set the time; `tm` is valid and in the clock's range.
    fn set_time(&self, tm: &RtcTime) -> Result {
        let _ = tm;
        Err(EINVAL)
    }
    /// The alarm.
    fn read_alarm(&self) -> Result<RtcWkAlrm> {
        Err(EINVAL)
    }
    /// Set the alarm; its time is valid.
    fn set_alarm(&self, alarm: &RtcWkAlrm) -> Result {
        let _ = alarm;
        Err(EINVAL)
    }
    /// Enable or disable the alarm interrupt.
    fn alarm_irq_enable(&self, enabled: bool) -> Result {
        let _ = enabled;
        Err(EINVAL)
    }
}

/// A registered real-time clock.
pub struct RtcDevice {
    index: usize,
    ops: Arc<dyn RtcOps>,
    range_min: i64,
    range_max: i64,
    /// Events since the last [`take_events`](RtcDevice::take_events):
    /// count in the high bits, kinds in the low byte, as Linux's
    /// `/dev/rtc` returns them.
    events: SpinLock<u64>,
    waiters: SpinLock<Vec<core::task::Waker>>,
}

static CLOCKS: SpinLock<Vec<KArc<RtcDevice>>> = SpinLock::new(Vec::new());

/// Called after every event, for whoever waits on clocks without a waker
/// (the Linux ABI's `poll`).
static NOTIFY: SpinLock<Option<fn()>> = SpinLock::new(None);

/// Have `notify` called after every clock event.
pub fn set_notify(notify: fn()) {
    *NOTIFY.lock() = Some(notify);
}

impl RtcDevice {
    /// Its number: 0 for `rtc0`.
    pub fn index(&self) -> usize {
        self.index
    }

    /// The current time.
    pub fn read_time(&self) -> Result<RtcTime> {
        let tm = self.ops.read_time()?;
        rtc_valid_tm(&tm)?;
        Ok(tm)
    }

    /// Set the time.
    pub fn set_time(&self, tm: &RtcTime) -> Result {
        rtc_valid_tm(tm)?;
        let seconds = rtc_tm_to_time64(tm);
        if seconds < self.range_min || seconds > self.range_max {
            return Err(ERANGE);
        }
        self.ops.set_time(tm)
    }

    /// The alarm.
    pub fn read_alarm(&self) -> Result<RtcWkAlrm> {
        self.ops.read_alarm()
    }

    /// Set the alarm.
    pub fn set_alarm(&self, alarm: &RtcWkAlrm) -> Result {
        rtc_valid_tm(&alarm.time)?;
        let seconds = rtc_tm_to_time64(&alarm.time);
        if seconds < self.range_min || seconds > self.range_max {
            return Err(ERANGE);
        }
        self.ops.set_alarm(alarm)
    }

    /// Enable or disable the alarm interrupt.
    pub fn alarm_irq_enable(&self, enabled: bool) -> Result {
        self.ops.alarm_irq_enable(enabled)
    }

    /// Report `count` events of kinds `events` (from [`events`]), as
    /// Linux's `rtc_update_irq`: they wait for a reader of `/dev/rtcN`.
    pub fn update_irq(&self, count: u64, events: u64) {
        {
            let mut pending = self.events.lock();
            let total = (*pending >> 8) + count;
            *pending = total << 8 | (*pending | events) & 0xff;
        }
        let waiters = core::mem::take(&mut *self.waiters.lock());
        for waker in waiters {
            waker.wake();
        }
        let notify = *NOTIFY.lock();
        if let Some(notify) = notify {
            notify();
        }
    }

    /// Whether events are waiting to be taken.
    pub fn has_events(&self) -> bool {
        *self.events.lock() != 0
    }

    /// The events reported since the last call, or 0.
    pub fn take_events(&self) -> u64 {
        core::mem::take(&mut *self.events.lock())
    }

    /// Wake `waker` at the next event.
    pub fn wait_events(&self, waker: &core::task::Waker) {
        self.waiters.lock().push(waker.clone());
    }
}

/// Keeps a clock registered; dropping it removes the clock.
pub struct Registration {
    device: KArc<RtcDevice>,
}

impl Registration {
    /// Register `ops` as a clock of `dev` that holds times from
    /// `range_min` to `range_max` seconds since 1970.
    pub fn register<T: RtcOps>(
        dev: &Device<Bound>,
        ops: crate::sync::Arc<T>,
        range_min: i64,
        range_max: i64,
    ) -> Result<Registration> {
        let _ = dev;
        let ops: Arc<T> = crate::sync::Arc::into_std(ops);
        let ops: Arc<dyn RtcOps> = ops;
        let mut clocks = CLOCKS.lock();
        let index = (0..)
            .find(|index| clocks.iter().all(|clock| clock.index != *index))
            .expect("some number is free");
        let device = KArc::from_std(Arc::new(RtcDevice {
            index,
            ops,
            range_min,
            range_max,
            events: SpinLock::new(0),
            waiters: SpinLock::new(Vec::new()),
        }));
        clocks.push(device.clone());
        clocks.sort_by_key(|clock| clock.index);
        Ok(Registration { device })
    }

    /// The registered clock.
    pub fn device(&self) -> &KArc<RtcDevice> {
        &self.device
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        CLOCKS
            .lock()
            .retain(|clock| !KArc::ptr_eq(clock, &self.device));
    }
}

/// Clock `rtcN`.
pub fn get(index: usize) -> Option<KArc<RtcDevice>> {
    CLOCKS
        .lock()
        .iter()
        .find(|clock| clock.index == index)
        .cloned()
}

/// The registered clocks' numbers.
pub fn indices() -> Vec<usize> {
    CLOCKS.lock().iter().map(|clock| clock.index).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_convert_both_ways() {
        let epoch = rtc_time64_to_tm(0);
        assert_eq!(
            (
                epoch.tm_year,
                epoch.tm_mon,
                epoch.tm_mday,
                epoch.tm_wday,
                epoch.tm_yday
            ),
            (70, 0, 1, 4, 0)
        );
        // 2026-12-01 12:34:56 UTC, a Tuesday, day 334 of the year.
        let tm = rtc_time64_to_tm(1_796_128_496);
        assert_eq!(
            (
                tm.tm_year, tm.tm_mon, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec, tm.tm_wday,
                tm.tm_yday
            ),
            (126, 11, 1, 12, 34, 56, 2, 334)
        );
        for time in [
            0,
            951_782_400,
            1_796_128_496,
            4_294_967_295,
            253_402_300_799,
        ] {
            let tm = rtc_time64_to_tm(time);
            assert_eq!(rtc_tm_to_time64(&tm), time);
            assert_eq!(rtc_valid_tm(&tm), Ok(()));
        }
        // 2000-02-29 exists, 2100-02-29 does not.
        assert_eq!(rtc_month_days(1, 2000), 29);
        assert_eq!(rtc_month_days(1, 2100), 28);
        let bad = RtcTime {
            tm_mday: 31,
            tm_mon: 3,
            tm_year: 126,
            ..RtcTime::default()
        };
        assert_eq!(rtc_valid_tm(&bad), Err(EINVAL));
    }
}
