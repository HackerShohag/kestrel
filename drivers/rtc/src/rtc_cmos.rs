// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 1996 Paul Gortmaker (drivers/char/rtc.c)
// Copyright (C) 2006 David Brownell (convert to new framework)

// Translated from Linux 7.3.5's drivers/rtc/rtc-cmos.c (GPL-2.0-or-later,
// used here under GPL-2.0), onto kestrel-rfl.

//! RTC class driver for "CMOS RTC": PCs, ACPI, etc.
//!
//! The part of Linux's driver that a PC without HPET emulation and ACPI
//! wake-up events needs: the time, the alarm (up to a day ahead: the
//! FADT's day and month alarm registers are not read yet), and the alarm
//! interrupt (IRQ 8). Linux finds the clock through ACPI PNP (`PNP0B00`)
//! or, failing that, registers it by hand (`add_rtc_cmos` on x86); Kestrel
//! does the latter. Left out with what they depend on: the HPET path,
//! ACPI wake-up, suspend, NVRAM, periodic and update interrupts.

use kernel::device::Core;
use kernel::prelude::*;
use kernel::rtc::{self, RtcDevice, RtcOps, RtcTime, RtcWkAlrm, rtc_tm_to_time64};
use kernel::sync::Arc;
use kernel::{irq, platform};

use crate::mc146818_lib::*;

/// Linux's `struct cmos_rtc`: the clock, and the alarm's registers.
struct CmosRtc {
    cmos: Cmos,
    /// The clock, once registered: what alarms are reported to.
    rtc: kernel::sync::SpinLock<Option<Arc<RtcDevice>>>,
}

impl CmosRtc {
    fn checkintr(&self, cmos: &Locked<'_>, rtc_control: u8) {
        // NOTE after changing RTC_xIE bits we always read INTR_FLAGS;
        // allegedly some older rtcs need that to handle irqs properly.
        let mut rtc_intr = cmos.read(RTC_INTR_FLAGS);

        rtc_intr &= (rtc_control & RTC_IRQMASK) | RTC_IRQF;
        if is_intr(rtc_intr)
            && let Some(rtc) = &*self.rtc.lock()
        {
            rtc.update_irq(1, u64::from(rtc_intr));
        }
    }

    fn irq_enable(&self, cmos: &Locked<'_>, mask: u8) {
        // Flush any pending IRQ status, notably for update irqs, before we
        // enable new IRQs.
        let mut rtc_control = cmos.read(RTC_CONTROL);
        self.checkintr(cmos, rtc_control);

        rtc_control |= mask;
        cmos.write(rtc_control, RTC_CONTROL);

        self.checkintr(cmos, rtc_control);
    }

    fn irq_disable(&self, cmos: &Locked<'_>, mask: u8) {
        let mut rtc_control = cmos.read(RTC_CONTROL);
        rtc_control &= !mask;
        cmos.write(rtc_control, RTC_CONTROL);

        self.checkintr(cmos, rtc_control);
    }

    fn validate_alarm(&self, t: &RtcWkAlrm) -> Result {
        let now = self.read_time()?;
        // Without a day alarm register, alarms can be a day ahead at most.
        let t_max_date = rtc_tm_to_time64(&now) + 24 * 60 * 60 - 1;
        let t_alrm = rtc_tm_to_time64(&t.time);
        if t_alrm > t_max_date {
            pr_err!("Alarms can be up to one day in the future\n");
            return Err(EINVAL);
        }
        Ok(())
    }
}

fn is_intr(rtc_intr: u8) -> bool {
    rtc_intr & RTC_IRQF != 0
}

impl RtcOps for CmosRtc {
    fn read_time(&self) -> Result<RtcTime> {
        self.cmos.mc146818_get_time(1000).inspect_err(|_| {
            pr_err!("unable to read current time\n");
        })
    }

    fn set_time(&self, t: &RtcTime) -> Result {
        // NOTE: this ignores the issue whereby updating the seconds takes
        // effect exactly 500ms after we write the register. (Also queueing
        // and other delays before we get this far.)
        self.cmos.mc146818_set_time(t)
    }

    fn read_alarm(&self) -> Result<RtcWkAlrm> {
        let mut time = RtcTime::default();
        let mut rtc_control = 0;

        // Basic alarms only support hour, minute, and seconds fields.
        //
        // Some Intel chipsets disconnect the alarm registers when the
        // clock update is in progress - during this time reads return
        // bogus values and writes may fail silently. Use
        // mc146818_avoid_UIP() to avoid this.
        let got = self.cmos.mc146818_avoid_uip(
            |_, cmos| {
                time.tm_sec = i32::from(cmos.read(RTC_SECONDS_ALARM));
                time.tm_min = i32::from(cmos.read(RTC_MINUTES_ALARM));
                time.tm_hour = i32::from(cmos.read(RTC_HOURS_ALARM));
                rtc_control = cmos.read(RTC_CONTROL);
            },
            10,
        );
        if !got {
            return Err(EIO);
        }

        if rtc_control & RTC_DM_BINARY == 0 {
            let field = |value: i32, limit: i32| {
                if (0..limit).contains(&value) {
                    i32::from(bcd2bin(value as u8))
                } else {
                    -1
                }
            };
            time.tm_sec = field(time.tm_sec, 0x60);
            time.tm_min = field(time.tm_min, 0x60);
            time.tm_hour = field(time.tm_hour, 0x24);
        }
        // The day and month the alarm is for are not stored: those of the
        // next time the alarm time comes round, as the RTC class completes
        // a basic alarm in Linux.
        let now = self.read_time()?;
        let mut alarm = RtcTime {
            tm_sec: time.tm_sec.max(0),
            tm_min: time.tm_min.max(0),
            tm_hour: time.tm_hour.max(0),
            ..now
        };
        if rtc_tm_to_time64(&alarm) < rtc_tm_to_time64(&now) {
            alarm = rtc::rtc_time64_to_tm(rtc_tm_to_time64(&alarm) + 86_400);
        }

        Ok(RtcWkAlrm {
            enabled: rtc_control & RTC_AIE != 0,
            pending: false,
            time: alarm,
        })
    }

    fn set_alarm(&self, t: &RtcWkAlrm) -> Result {
        self.validate_alarm(t)?;

        let mut hrs = t.time.tm_hour as u8;
        let mut min = t.time.tm_min as u8;
        let mut sec = t.time.tm_sec as u8;

        let rtc_control = self.cmos.lock()?.read(RTC_CONTROL);
        if rtc_control & RTC_DM_BINARY == 0 {
            // Writing 0xff means "don't care" or "match all".
            hrs = if hrs < 24 { bin2bcd(hrs) } else { 0xff };
            min = if min < 60 { bin2bcd(min) } else { 0xff };
            sec = if sec < 60 { bin2bcd(sec) } else { 0xff };
        }

        // Some Intel chipsets disconnect the alarm registers when the
        // clock update is in progress - during this time writes fail
        // silently. Use mc146818_avoid_UIP() to avoid this.
        let set = self.cmos.mc146818_avoid_uip(
            |_, cmos| {
                // Next rtc irq must not be from previous alarm setting.
                self.irq_disable(cmos, RTC_AIE);

                // Update alarm.
                cmos.write(hrs, RTC_HOURS_ALARM);
                cmos.write(min, RTC_MINUTES_ALARM);
                cmos.write(sec, RTC_SECONDS_ALARM);

                if t.enabled {
                    self.irq_enable(cmos, RTC_AIE);
                }
            },
            10,
        );
        if !set {
            return Err(ETIMEDOUT);
        }
        Ok(())
    }

    fn alarm_irq_enable(&self, enabled: bool) -> Result {
        let cmos = self.cmos.lock()?;
        if enabled {
            self.irq_enable(&cmos, RTC_AIE);
        } else {
            self.irq_disable(&cmos, RTC_AIE);
        }
        Ok(())
    }
}

/// The alarm interrupt.
struct CmosInterrupt {
    cmos: Arc<CmosRtc>,
}

impl irq::Handler for CmosInterrupt {
    fn handle(&self) -> irq::IrqReturn {
        let irqstat = {
            let Ok(cmos) = self.cmos.cmos.lock() else {
                return irq::IrqReturn::None;
            };
            let mut irqstat = cmos.read(RTC_INTR_FLAGS);
            let mut rtc_control = cmos.read(RTC_CONTROL);
            irqstat &= (rtc_control & RTC_IRQMASK) | RTC_IRQF;

            // All Linux RTC alarms should be treated as if they were
            // oneshot.
            if irqstat & RTC_AIE != 0 {
                rtc_control &= !RTC_AIE;
                cmos.write(rtc_control, RTC_CONTROL);
                cmos.read(RTC_INTR_FLAGS);
            }
            irqstat
        };

        if is_intr(irqstat) {
            if let Some(rtc) = &*self.cmos.rtc.lock() {
                rtc.update_irq(1, u64::from(irqstat));
            }
            irq::IrqReturn::Handled
        } else {
            irq::IrqReturn::None
        }
    }
}

/// What the driver keeps while it is bound.
struct CmosDriverData<'bound> {
    cmos: Arc<CmosRtc>,
    _rtc: rtc::Registration,
    _irq: Option<irq::Registration<'bound, CmosInterrupt>>,
}

impl Drop for CmosDriverData<'_> {
    fn drop(&mut self) {
        // The clock holds the driver's state and the state the clock:
        // let go of the clock, as Linux's remove does.
        *self.cmos.rtc.lock() = None;
    }
}

struct CmosDriver;

/// The latest time a clock without a century register holds:
/// 2099-12-31 23:59:59, Linux's `RTC_TIMESTAMP_END_2099`.
const RTC_TIMESTAMP_END_2099: i64 = 4_102_444_799;

impl platform::Driver for CmosDriver {
    type IdInfo = ();
    type Data<'bound> = CmosDriverData<'bound>;

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _id_info: Option<&'bound ()>,
    ) -> impl PinInit<CmosDriverData<'bound>, Error> + 'bound {
        let dev = pdev.as_ref();
        let ports = pdev.ioport_by_index(0)?.into_devres()?;
        let cmos = Cmos::new(ports);

        // The RTC is broken or not present.
        if !cmos.mc146818_does_rtc_work() {
            dev_warn!(dev, "broken or not accessible\n");
            return Err(ENXIO);
        }

        let rtc_control = {
            let locked = cmos.lock()?;
            // Disable irqs, without reporting what is pending.
            let rtc_control = locked.read(RTC_CONTROL) & !RTC_IRQMASK;
            locked.write(rtc_control, RTC_CONTROL);
            locked.read(RTC_INTR_FLAGS);
            rtc_control
        };
        if rtc_control & RTC_24H == 0 {
            dev_warn!(dev, "only 24-hr supported\n");
            return Err(ENXIO);
        }

        let cmos = Arc::new(
            CmosRtc {
                cmos,
                rtc: kernel::sync::SpinLock::__new(None),
            },
            GFP_KERNEL,
        )?;
        let registration =
            rtc::Registration::register(dev, cmos.clone(), 0, RTC_TIMESTAMP_END_2099)?;
        *cmos.rtc.lock() = Some(registration.device().clone());

        let irq = if pdev.irq_count() > 0 {
            Some(
                pdev.request_irq_by_index(
                    irq::Flags::TRIGGER_NONE,
                    0,
                    c"rtc_cmos",
                    CmosInterrupt { cmos: cmos.clone() },
                )
                .__pinned_init()?,
            )
        } else {
            None
        };

        dev_info!(dev, "alarms up to one day\n");
        Ok(CmosDriverData {
            cmos,
            _rtc: registration,
            _irq: irq,
        })
    }
}

kernel::module_platform_driver! {
    type: CmosDriver,
    name: "rtc_cmos",
    authors: ["David Brownell"],
    description: "Driver for PC-style 'CMOS' RTCs",
    license: "GPL",
}
