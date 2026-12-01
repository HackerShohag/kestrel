// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) the authors of Linux's drivers/rtc/rtc-mc146818-lib.c, which carries no copyright line of its own

// Translated from Linux 7.3.5's drivers/rtc/rtc-mc146818-lib.c (GPL-2.0-only)
// and the register definitions of include/linux/mc146818rtc.h (Copyright
// Torsten Duwe 1993, derived from Motorola's data sheet), onto kestrel-rfl.

//! The MC146818 real-time clock of PCs (the "CMOS" clock): reading and
//! setting the time while no update is in progress.
//!
//! Linux reads the century from a register the ACPI FADT names, and has
//! a variant for DECstations. Kestrel reads no FADT century yet, so the
//! years are 1970 to 2069, as in Linux without ACPI; DECstations are
//! left out.

use kernel::io::port::PortIo;
use kernel::prelude::*;
use kernel::revocable::RevocableGuard;
use kernel::rtc::RtcTime;
use kernel::sync::{SpinLock, SpinLockGuard};
use kernel::time::Delta;
use kernel::time::delay::udelay;

// Register definitions (include/linux/mc146818rtc.h).
pub const RTC_SECONDS: u8 = 0;
pub const RTC_SECONDS_ALARM: u8 = 1;
pub const RTC_MINUTES: u8 = 2;
pub const RTC_MINUTES_ALARM: u8 = 3;
pub const RTC_HOURS: u8 = 4;
pub const RTC_HOURS_ALARM: u8 = 5;
pub const RTC_DAY_OF_MONTH: u8 = 7;
pub const RTC_MONTH: u8 = 8;
pub const RTC_YEAR: u8 = 9;

pub const RTC_FREQ_SELECT: u8 = 10; // RTC_REG_A
pub const RTC_UIP: u8 = 0x80;
pub const RTC_DIV_RESET2: u8 = 0x70;
pub const RTC_AMD_BANK_SELECT: u8 = 0x10;

pub const RTC_CONTROL: u8 = 11; // RTC_REG_B
pub const RTC_SET: u8 = 0x80; // disable updates for clock setting
pub const RTC_PIE: u8 = 0x40; // periodic interrupt enable
pub const RTC_AIE: u8 = 0x20; // alarm interrupt enable
pub const RTC_UIE: u8 = 0x10; // update-finished interrupt enable
pub const RTC_DM_BINARY: u8 = 0x04; // all time/date values are BCD if clear
pub const RTC_24H: u8 = 0x02; // 24 hour mode - else hours bit 7 means pm

pub const RTC_INTR_FLAGS: u8 = 12; // RTC_REG_C
pub const RTC_IRQF: u8 = 0x80; // any of the following 3 is active
pub const RTC_AF: u8 = 0x20;
pub const RTC_IRQMASK: u8 = RTC_PIE | RTC_AIE | RTC_UIE;

/// x86 clocks are read in whatever mode register B says.
const RTC_ALWAYS_BCD: bool = false;

const UIP_RECHECK_DELAY: i64 = 100; // usec
const UIP_RECHECK_DELAY_MS: i64 = 1000 / UIP_RECHECK_DELAY;

const fn uip_recheck_loops_ms(x: i64) -> i64 {
    x / UIP_RECHECK_DELAY_MS
}

/// BCD to binary.
pub fn bcd2bin(value: u8) -> u8 {
    (value & 0x0f) + (value >> 4) * 10
}

/// Binary to BCD.
pub fn bin2bcd(value: u8) -> u8 {
    ((value / 10) << 4) | (value % 10)
}

/// The clock's two ports (index and data) and Linux's `rtc_lock`, which
/// keeps an index and its data access together.
pub struct Cmos {
    ports: kernel::devres::Devres<PortIo<'static>>,
    rtc_lock: SpinLock<()>,
}

/// The clock with `rtc_lock` held: `CMOS_READ` and `CMOS_WRITE`.
pub struct Locked<'a> {
    _lock: SpinLockGuard<'a, ()>,
    ports: RevocableGuard<'a, PortIo<'static>>,
}

impl Locked<'_> {
    /// Linux's `CMOS_READ(addr)`.
    pub fn read(&self, addr: u8) -> u8 {
        self.ports.outb(addr, 0);
        self.ports.inb(1)
    }

    /// Linux's `CMOS_WRITE(value, addr)`.
    pub fn write(&self, value: u8, addr: u8) {
        self.ports.outb(addr, 0);
        self.ports.outb(value, 1);
    }
}

impl Cmos {
    /// The clock behind `ports`.
    pub fn new(ports: kernel::devres::Devres<PortIo<'static>>) -> Cmos {
        Cmos {
            ports,
            rtc_lock: kernel::sync::SpinLock::__new(()),
        }
    }

    /// Take `rtc_lock`; `ENXIO` once the driver is unbound.
    pub fn lock(&self) -> Result<Locked<'_>> {
        let lock = self.rtc_lock.lock();
        let ports = self.ports.try_access().ok_or(ENXIO)?;
        Ok(Locked { _lock: lock, ports })
    }

    /// Execute a function while the UIP (Update-in-progress) bit of the
    /// RTC is unset. The timeout is configurable by the caller in ms.
    ///
    /// Warning: callback may be executed more then once.
    pub fn mc146818_avoid_uip(
        &self,
        mut callback: impl FnMut(u8, &Locked<'_>),
        timeout: i64,
    ) -> bool {
        let mut i = 0;
        while uip_recheck_loops_ms(i) < timeout {
            let Ok(cmos) = self.lock() else {
                return false;
            };
            // Check whether there is an update in progress during which
            // the readout is unspecified. The maximum update time is
            // ~2ms. Poll for completion.
            //
            // Store the second value before checking UIP so a long
            // lasting NMI which happens to hit after the UIP check cannot
            // make an update cycle invisible.
            let seconds = cmos.read(RTC_SECONDS);

            if cmos.read(RTC_FREQ_SELECT) & RTC_UIP != 0 {
                drop(cmos);
                udelay(Delta::from_micros(UIP_RECHECK_DELAY));
                i += 1;
                continue;
            }

            // Revalidate the above readout.
            if seconds != cmos.read(RTC_SECONDS) {
                i += 1;
                continue;
            }

            callback(seconds, &cmos);

            // Check for the UIP bit again. If it is set now then the above
            // values may contain garbage.
            if cmos.read(RTC_FREQ_SELECT) & RTC_UIP != 0 {
                drop(cmos);
                udelay(Delta::from_micros(UIP_RECHECK_DELAY));
                i += 1;
                continue;
            }

            // A NMI might have interrupted the above sequence so check
            // whether the seconds value has changed which indicates that
            // the NMI took longer than the UIP bit was set. Unlikely, but
            // possible and there is also virt...
            if seconds != cmos.read(RTC_SECONDS) {
                i += 1;
                continue;
            }
            drop(cmos);

            if uip_recheck_loops_ms(i) >= 100 {
                pr_warn!(
                    "Reading current time from RTC took around {} ms\n",
                    uip_recheck_loops_ms(i)
                );
            }

            return true;
        }
        false
    }

    /// If the UIP (Update-in-progress) bit of the RTC is set for more
    /// then 10ms, the RTC is apparently broken or not present.
    pub fn mc146818_does_rtc_work(&self) -> bool {
        self.mc146818_avoid_uip(|_, _| {}, 1000)
    }

    /// Get the current time from the RTC, waiting at most `timeout` ms
    /// for it to be ready; `ETIMEDOUT` if it was not.
    pub fn mc146818_get_time(&self, timeout: i64) -> Result<RtcTime> {
        let mut time = RtcTime::default();
        let mut ctrl = 0;
        let got = self.mc146818_avoid_uip(
            |seconds, cmos| {
                // Only the values that we read from the RTC are set. We
                // leave tm_wday, tm_yday and tm_isdst untouched. Even
                // though the RTC has RTC_DAY_OF_WEEK, we ignore it, as it
                // is only updated by the RTC when initially set to a
                // non-zero value.
                time.tm_sec = i32::from(seconds);
                time.tm_min = i32::from(cmos.read(RTC_MINUTES));
                time.tm_hour = i32::from(cmos.read(RTC_HOURS));
                time.tm_mday = i32::from(cmos.read(RTC_DAY_OF_MONTH));
                time.tm_mon = i32::from(cmos.read(RTC_MONTH));
                time.tm_year = i32::from(cmos.read(RTC_YEAR));
                ctrl = cmos.read(RTC_CONTROL);
            },
            timeout,
        );
        if !got {
            return Err(ETIMEDOUT);
        }

        if ctrl & RTC_DM_BINARY == 0 || RTC_ALWAYS_BCD {
            let bin = |value: i32| i32::from(bcd2bin(value as u8));
            time.tm_sec = bin(time.tm_sec);
            time.tm_min = bin(time.tm_min);
            time.tm_hour = bin(time.tm_hour);
            time.tm_mday = bin(time.tm_mday);
            time.tm_mon = bin(time.tm_mon);
            time.tm_year = bin(time.tm_year);
        }

        // Account for differences between how the RTC uses the values and
        // how they are defined in a struct rtc_time;
        if time.tm_year <= 69 {
            time.tm_year += 100;
        }

        time.tm_mon -= 1;

        Ok(time)
    }

    /// Set the current date and time in the real time clock.
    pub fn mc146818_set_time(&self, time: &RtcTime) -> Result {
        let mut yrs = u32::try_from(time.tm_year).map_err(|_| EINVAL)?;
        let mut mon = (time.tm_mon + 1) as u8; // tm_mon starts at zero
        let mut day = time.tm_mday as u8;
        let mut hrs = time.tm_hour as u8;
        let mut min = time.tm_min as u8;
        let mut sec = time.tm_sec as u8;

        if yrs > 255 {
            // They are unsigned
            return Err(EINVAL);
        }

        // These limits and adjustments are independent of whether the chip
        // is in binary mode or not.
        if yrs > 169 {
            return Err(EINVAL);
        }

        if yrs >= 100 {
            yrs -= 100;
        }
        let mut yrs = yrs as u8;

        let save_control = self.lock()?.read(RTC_CONTROL);
        if save_control & RTC_DM_BINARY == 0 || RTC_ALWAYS_BCD {
            sec = bin2bcd(sec);
            min = bin2bcd(min);
            hrs = bin2bcd(hrs);
            day = bin2bcd(day);
            mon = bin2bcd(mon);
            yrs = bin2bcd(yrs);
        }

        let cmos = self.lock()?;
        let save_control = cmos.read(RTC_CONTROL);
        cmos.write(save_control | RTC_SET, RTC_CONTROL);
        let save_freq_select = cmos.read(RTC_FREQ_SELECT);
        if apply_amd_register_a_behavior() {
            cmos.write(save_freq_select & !RTC_AMD_BANK_SELECT, RTC_FREQ_SELECT);
        } else {
            cmos.write(save_freq_select | RTC_DIV_RESET2, RTC_FREQ_SELECT);
        }

        cmos.write(yrs, RTC_YEAR);
        cmos.write(mon, RTC_MONTH);
        cmos.write(day, RTC_DAY_OF_MONTH);
        cmos.write(hrs, RTC_HOURS);
        cmos.write(min, RTC_MINUTES);
        cmos.write(sec, RTC_SECONDS);

        cmos.write(save_control, RTC_CONTROL);
        cmos.write(save_freq_select, RTC_FREQ_SELECT);

        Ok(())
    }
}

/// AMD systems don't allow access to AltCentury with DV1.
fn apply_amd_register_a_behavior() -> bool {
    #[cfg(all(target_os = "none", target_arch = "x86_64"))]
    return kestrel_core::arch::cpu_is_amd();
    #[cfg(not(all(target_os = "none", target_arch = "x86_64")))]
    false
}
