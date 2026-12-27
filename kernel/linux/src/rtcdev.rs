// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `/dev/rtcN`: the real-time clocks, as Linux's `rtc-dev` offers them.
//!
//! Reading waits for an alarm and returns Linux's event word (the count
//! of events in the high bits, their kinds in the low byte). `ioctl`
//! reads and sets the time and the alarm and switches the alarm
//! interrupt (`RTC_RD_TIME`, `RTC_SET_TIME`, `RTC_ALM_READ`,
//! `RTC_ALM_SET`, `RTC_WKALM_RD`, `RTC_WKALM_SET`, `RTC_AIE_ON`,
//! `RTC_AIE_OFF`).

use alloc::string::String;

use kernel::rtc::{RtcDevice, RtcTime, RtcWkAlrm, rtc_time64_to_tm, rtc_tm_to_time64};
use kernel::sync::Arc;
use kestrel_vfs::{Errno, Metadata, Result};

use crate::file::{File, Readiness};

/// The device major Linux usually gives `rtc` (it is dynamic there).
pub const MAJOR: u32 = 254;

/// The ioctl requests.
pub const RTC_AIE_ON: u32 = 0x7001;
pub const RTC_AIE_OFF: u32 = 0x7002;
pub const RTC_ALM_SET: u32 = 0x4024_7007;
pub const RTC_ALM_READ: u32 = 0x8024_7008;
pub const RTC_RD_TIME: u32 = 0x8024_7009;
pub const RTC_SET_TIME: u32 = 0x4024_700a;
pub const RTC_WKALM_SET: u32 = 0x4028_700f;
pub const RTC_WKALM_RD: u32 = 0x8028_7010;

/// Size of `struct rtc_time`: nine ints.
pub const TIME_SIZE: usize = 36;
/// Size of `struct rtc_wkalrm`: two bytes, padding, a `struct rtc_time`.
pub const ALARM_SIZE: usize = 40;

/// Wake the Linux ABI's waits on every clock event.
pub fn init() {
    kernel::rtc::set_notify(crate::poll::notify);
}

/// An open `/dev/rtcN`.
pub struct RtcFile {
    key: usize,
    clock: Arc<RtcDevice>,
}

/// Open `/dev/rtc<minor>`.
pub fn open(minor: u32) -> Result<alloc::sync::Arc<dyn File>> {
    let clock = kernel::rtc::get(minor as usize).ok_or(Errno::ENXIO)?;
    Ok(alloc::sync::Arc::new(RtcFile {
        key: crate::poll::new_key(),
        clock,
    }))
}

/// Linux's error number for a driver's error.
fn errno(error: kernel::error::Error) -> Errno {
    Errno((-error.to_errno()) as u16)
}

/// `struct rtc_time` as it is in memory.
pub fn encode_time(tm: &RtcTime) -> [u8; TIME_SIZE] {
    let mut bytes = [0u8; TIME_SIZE];
    let fields = [
        tm.tm_sec,
        tm.tm_min,
        tm.tm_hour,
        tm.tm_mday,
        tm.tm_mon,
        tm.tm_year,
        tm.tm_wday,
        tm.tm_yday,
        tm.tm_isdst,
    ];
    for (chunk, field) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(fields) {
        chunk.copy_from_slice(&field.to_le_bytes());
    }
    bytes
}

/// `struct rtc_time` from memory.
pub fn decode_time(bytes: &[u8; TIME_SIZE]) -> RtcTime {
    let field = |index: usize| {
        i32::from_le_bytes(bytes[index * 4..index * 4 + 4].try_into().unwrap_or([0; 4]))
    };
    RtcTime {
        tm_sec: field(0),
        tm_min: field(1),
        tm_hour: field(2),
        tm_mday: field(3),
        tm_mon: field(4),
        tm_year: field(5),
        tm_wday: field(6),
        tm_yday: field(7),
        tm_isdst: field(8),
    }
}

impl RtcFile {
    /// The clock.
    pub fn clock(&self) -> &Arc<RtcDevice> {
        &self.clock
    }

    fn take(&self, buffer: &mut [u8]) -> Result<usize> {
        if buffer.len() < 4 {
            return Err(Errno::EINVAL);
        }
        let events = self.clock.take_events();
        if events == 0 {
            return Err(Errno::EAGAIN);
        }
        // An unsigned long, or an unsigned int for a smaller buffer.
        if buffer.len() >= 8 {
            buffer[..8].copy_from_slice(&events.to_le_bytes());
            Ok(8)
        } else {
            buffer[..4].copy_from_slice(&(events as u32).to_le_bytes());
            Ok(4)
        }
    }

    /// Answer `request`: `input` is what the program passed (for a
    /// request that writes), and the result is what to copy back.
    pub fn ioctl(
        &self,
        request: u32,
        input: &[u8],
        privileged: bool,
    ) -> Result<alloc::vec::Vec<u8>> {
        let clock = &self.clock;
        match request {
            RTC_RD_TIME => Ok(encode_time(&clock.read_time().map_err(errno)?).to_vec()),
            RTC_SET_TIME => {
                if !privileged {
                    return Err(Errno::EPERM);
                }
                let tm = decode_time(input.try_into().map_err(|_| Errno::EFAULT)?);
                clock.set_time(&tm).map_err(errno)?;
                Ok(alloc::vec::Vec::new())
            }
            RTC_ALM_READ => Ok(encode_time(&clock.read_alarm().map_err(errno)?.time).to_vec()),
            RTC_ALM_SET => {
                // Only the time of day counts: the alarm goes off at the
                // next such moment, today or tomorrow, as in Linux.
                let wanted = decode_time(input.try_into().map_err(|_| Errno::EFAULT)?);
                let now = clock.read_time().map_err(errno)?;
                let mut time = RtcTime {
                    tm_hour: wanted.tm_hour,
                    tm_min: wanted.tm_min,
                    tm_sec: wanted.tm_sec,
                    ..now
                };
                let mut seconds = rtc_tm_to_time64(&time);
                if seconds <= rtc_tm_to_time64(&now) {
                    seconds += 86_400;
                }
                time = rtc_time64_to_tm(seconds);
                let alarm = RtcWkAlrm {
                    enabled: false,
                    pending: false,
                    time,
                };
                clock.set_alarm(&alarm).map_err(errno)?;
                Ok(alloc::vec::Vec::new())
            }
            RTC_WKALM_RD => {
                let alarm = clock.read_alarm().map_err(errno)?;
                let mut bytes = alloc::vec![0u8; ALARM_SIZE];
                bytes[0] = u8::from(alarm.enabled);
                bytes[1] = u8::from(alarm.pending);
                bytes[4..].copy_from_slice(&encode_time(&alarm.time));
                Ok(bytes)
            }
            RTC_WKALM_SET => {
                let bytes: &[u8; ALARM_SIZE] = input.try_into().map_err(|_| Errno::EFAULT)?;
                let time = decode_time(bytes[4..].try_into().map_err(|_| Errno::EFAULT)?);
                let alarm = RtcWkAlrm {
                    enabled: bytes[0] != 0,
                    pending: false,
                    time,
                };
                clock.set_alarm(&alarm).map_err(errno)?;
                Ok(alloc::vec::Vec::new())
            }
            RTC_AIE_ON | RTC_AIE_OFF => {
                clock
                    .alarm_irq_enable(request == RTC_AIE_ON)
                    .map_err(errno)?;
                Ok(alloc::vec::Vec::new())
            }
            _ => Err(Errno::ENOTTY),
        }
    }
}

impl File for RtcFile {
    fn wait_key(&self) -> usize {
        self.key
    }

    fn read(&self, buffer: &mut [u8]) -> Result<usize> {
        loop {
            match self.take(buffer) {
                Err(Errno::EAGAIN) => {}
                result => return result,
            }
            if crate::family::interrupted() {
                return Err(Errno::EINTR);
            }
            crate::poll::wait_on(&[self.key], None, || {
                self.clock.has_events() || crate::family::interrupted()
            });
        }
    }

    fn try_read(&self, buffer: &mut [u8]) -> Result<usize> {
        self.take(buffer)
    }

    fn metadata(&self) -> Metadata {
        crate::file::device_metadata(MAJOR, self.clock.index() as u32)
    }

    fn readiness(&self) -> Readiness {
        Readiness {
            readable: self.clock.has_events(),
            writable: false,
            hangup: false,
        }
    }

    fn rtc(&self) -> Option<&RtcFile> {
        Some(self)
    }

    fn describe(&self, _vfs: &kestrel_vfs::Vfs) -> String {
        alloc::format!("/dev/rtc{}", self.clock.index())
    }
}
