// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2010-2011, Code Aurora Forum. All rights reserved.
// Copyright (c) 2023, Linaro Limited

// Translated from Linux 7.3.5's drivers/rtc/rtc-pm8xxx.c (GPL-2.0), onto
// kestrel-rfl.

//! The real-time clock of Qualcomm's PMICs: a 32-bit seconds counter that
//! keeps running while the phone is off, and an alarm.
//!
//! On most phones the counter may not be set (the device tree says
//! `allow-set-time` where it may): the boot loader and the modem rely on
//! it, so the time of day is the counter plus an offset kept elsewhere,
//! in an nvmem cell or a UEFI variable.
//!
//! Differences from Linux: Kestrel has neither nvmem nor UEFI variables,
//! so the offset is 0 and the time cannot be set unless `allow-set-time`
//! is given; a device tree naming an nvmem `offset` cell gets a warning
//! and the same, and one asking for the UEFI variable fails to probe, as
//! Linux built without EFI does. Without that storage nothing is written
//! at shutdown. There is no suspend, so the alarm does not wake.

use kernel::device::Core;
use kernel::irq::{self, IrqReturn};
use kernel::of;
use kernel::platform;
use kernel::prelude::*;
use kernel::regmap::{self, Regmap};
use kernel::rtc::{
    self, RtcDevice, RtcOps, RtcTime, RtcWkAlrm, rtc_time64_to_tm, rtc_tm_to_time64,
};
use kernel::sync::Arc;

// RTC_CTRL register bit fields.
const PM8XXX_RTC_ENABLE: u32 = 1 << 7;
const PM8XXX_RTC_ALARM_CLEAR: u32 = 1 << 0;
const PM8XXX_RTC_ALARM_ENABLE: u32 = 1 << 7;

const NUM_8_BIT_RTC_REGS: usize = 0x4;

/// The registers of a PMIC generation, `struct pm8xxx_rtc_regs`.
pub struct Pm8xxxRtcRegs {
    ctrl: u32,
    write: u32,
    read: u32,
    alarm_ctrl: u32,
    alarm_ctrl2: u32,
    alarm_rw: u32,
    alarm_en: u32,
}

const PM8921_REGS: Pm8xxxRtcRegs = Pm8xxxRtcRegs {
    ctrl: 0x11d,
    write: 0x11f,
    read: 0x123,
    alarm_rw: 0x127,
    alarm_ctrl: 0x11d,
    alarm_ctrl2: 0x11e,
    alarm_en: 1 << 1,
};

const PM8058_REGS: Pm8xxxRtcRegs = Pm8xxxRtcRegs {
    ctrl: 0x1e8,
    write: 0x1ea,
    read: 0x1ee,
    alarm_rw: 0x1f2,
    alarm_ctrl: 0x1e8,
    alarm_ctrl2: 0x1e9,
    alarm_en: 1 << 1,
};

const PM8941_REGS: Pm8xxxRtcRegs = Pm8xxxRtcRegs {
    ctrl: 0x6046,
    write: 0x6040,
    read: 0x6048,
    alarm_rw: 0x6140,
    alarm_ctrl: 0x6146,
    alarm_ctrl2: 0x6148,
    alarm_en: 1 << 7,
};

const PMK8350_REGS: Pm8xxxRtcRegs = Pm8xxxRtcRegs {
    ctrl: 0x6146,
    write: 0x6140,
    read: 0x6148,
    alarm_rw: 0x6240,
    alarm_ctrl: 0x6246,
    alarm_ctrl2: 0x6248,
    alarm_en: 1 << 7,
};

/// The clock, `struct pm8xxx_rtc`.
struct Pm8xxxRtc {
    regmap: Regmap,
    allow_set_time: bool,
    regs: &'static Pm8xxxRtcRegs,
    /// Seconds from 1970 to the counter's 0.
    offset: u32,
}

impl Pm8xxxRtc {
    /// The counter, `pm8xxx_rtc_read_raw`.
    fn read_raw(&self) -> Result<u32> {
        let regs = self.regs;
        let mut value = [0u8; NUM_8_BIT_RTC_REGS];
        self.regmap.bulk_read(regs.read, &mut value)?;
        // Read the LSB again and check if there has been a carry over.
        // If there has, redo the read operation.
        let reg = self.regmap.read(regs.read)?;
        if reg < u32::from(value[0]) {
            self.regmap.bulk_read(regs.read, &mut value)?;
        }
        Ok(u32::from_le_bytes(value))
    }

    /// Set the counter, `__pm8xxx_rtc_set_time`:
    /// 1. Disable alarm if enabled.
    /// 2. Disable rtc if enabled.
    /// 3. Write 0x00 to LSB.
    /// 4. Write Byte[1], Byte[2], Byte[3] then Byte[0].
    /// 5. Enable rtc if disabled in step 2.
    /// 6. Enable alarm if disabled in step 1.
    fn write_raw(&self, secs: u32) -> Result {
        let regs = self.regs;
        let value = secs.to_le_bytes();
        let alarm_enabled = self.regmap.read(regs.alarm_ctrl)? & regs.alarm_en != 0;
        self.regmap.update_bits(regs.alarm_ctrl, regs.alarm_en, 0)?;
        // Disable RTC.
        self.regmap.update_bits(regs.ctrl, PM8XXX_RTC_ENABLE, 0)?;
        // Write 0 to Byte[0].
        self.regmap.write(regs.write, 0)?;
        // Write Byte[1], Byte[2], Byte[3].
        self.regmap.bulk_write(regs.write + 1, &value[1..])?;
        // Write Byte[0].
        self.regmap.write(regs.write, u32::from(value[0]))?;
        // Enable RTC.
        self.regmap
            .update_bits(regs.ctrl, PM8XXX_RTC_ENABLE, PM8XXX_RTC_ENABLE)?;
        if alarm_enabled {
            self.regmap
                .update_bits(regs.alarm_ctrl, regs.alarm_en, regs.alarm_en)?;
        }
        Ok(())
    }

    /// `pm8xxx_rtc_alarm_irq_enable`.
    fn alarm_irq_enable(&self, enable: bool) -> Result {
        let regs = self.regs;
        let val = if enable { regs.alarm_en } else { 0 };
        self.regmap
            .update_bits(regs.alarm_ctrl, regs.alarm_en, val)?;
        // Clear alarm register.
        if !enable {
            self.regmap
                .bulk_write(regs.alarm_rw, &[0; NUM_8_BIT_RTC_REGS])?;
        }
        Ok(())
    }
}

impl RtcOps for Pm8xxxRtc {
    /// `pm8xxx_rtc_read_time`.
    fn read_time(&self) -> Result<RtcTime> {
        let secs = self.read_raw()?.wrapping_add(self.offset);
        Ok(rtc_time64_to_tm(i64::from(secs)))
    }

    /// `pm8xxx_rtc_set_time`. Without `allow-set-time` the offset would
    /// change instead, and there is nowhere to keep it
    /// (`pm8xxx_rtc_update_offset` without a cell or UEFI).
    fn set_time(&self, tm: &RtcTime) -> Result {
        let secs = rtc_tm_to_time64(tm) as u32;
        if !self.allow_set_time {
            return Err(ENODEV);
        }
        self.write_raw(secs)
    }

    /// `pm8xxx_rtc_read_alarm`.
    fn read_alarm(&self) -> Result<RtcWkAlrm> {
        let regs = self.regs;
        let mut value = [0u8; NUM_8_BIT_RTC_REGS];
        self.regmap.bulk_read(regs.alarm_rw, &mut value)?;
        let secs = u32::from_le_bytes(value).wrapping_add(self.offset);
        let ctrl_reg = self.regmap.read(regs.alarm_ctrl)?;
        Ok(RtcWkAlrm {
            enabled: ctrl_reg & PM8XXX_RTC_ALARM_ENABLE != 0,
            pending: false,
            time: rtc_time64_to_tm(i64::from(secs)),
        })
    }

    /// `pm8xxx_rtc_set_alarm`.
    fn set_alarm(&self, alarm: &RtcWkAlrm) -> Result {
        let regs = self.regs;
        let secs = (rtc_tm_to_time64(&alarm.time) as u32).wrapping_sub(self.offset);
        self.regmap.update_bits(regs.alarm_ctrl, regs.alarm_en, 0)?;
        self.regmap.bulk_write(regs.alarm_rw, &secs.to_le_bytes())?;
        if alarm.enabled {
            self.regmap
                .update_bits(regs.alarm_ctrl, regs.alarm_en, regs.alarm_en)?;
        }
        Ok(())
    }

    fn alarm_irq_enable(&self, enabled: bool) -> Result {
        Pm8xxxRtc::alarm_irq_enable(self, enabled)
    }
}

/// The alarm's interrupt, `pm8xxx_alarm_trigger`.
struct AlarmTrigger {
    rtc_dd: Arc<Pm8xxxRtc>,
    rtc: Arc<RtcDevice>,
}

impl irq::Handler for AlarmTrigger {
    fn handle(&self) -> IrqReturn {
        let regs = self.rtc_dd.regs;
        let regmap = &self.rtc_dd.regmap;
        self.rtc
            .update_irq(1, rtc::events::RTC_IRQF | rtc::events::RTC_AF);
        // Disable alarm.
        if regmap
            .update_bits(regs.alarm_ctrl, regs.alarm_en, 0)
            .is_err()
        {
            return IrqReturn::None;
        }
        // Clear alarm status.
        if regmap
            .update_bits(regs.alarm_ctrl2, PM8XXX_RTC_ALARM_CLEAR, 0)
            .is_err()
        {
            return IrqReturn::None;
        }
        IrqReturn::Handled
    }
}

/// What the driver keeps while it is bound: the interrupt goes before the
/// clock.
struct Pm8xxx<'bound> {
    _irq: Option<irq::Registration<'bound, AlarmTrigger>>,
    _rtc: rtc::Registration,
}

/// Where the offset is kept, `pm8xxx_rtc_probe_offset`: nowhere Kestrel
/// can reach, so 0.
fn probe_offset(dev: &kernel::device::Device<Core<'_>>) -> Result<u32> {
    let node = dev.fwnode().ok_or(ENODEV)?;
    if node
        .property_match_string(c"nvmem-cell-names", c"offset")
        .is_ok()
    {
        dev_warn!(dev, "nvmem not supported, the time offset is 0\n");
        return Ok(0);
    }
    // Use UEFI storage as fallback if available.
    if node.property_read_bool(c"qcom,uefi-rtc-info") {
        dev_warn!(dev, "efivars not available\n");
        return Err(ENODEV);
    }
    Ok(0)
}

/// `pm8xxx_rtc_probe`.
fn pm8xxx_rtc_probe<'bound>(
    pdev: &'bound platform::Device<Core<'_>>,
    regs: &'static Pm8xxxRtcRegs,
) -> Result<Pm8xxx<'bound>> {
    let dev = pdev.as_ref();
    let node = dev.fwnode().ok_or(ENODEV)?;
    let parent = dev.parent().ok_or(ENXIO)?;
    let regmap = regmap::dev_get_regmap(&*parent).ok_or(ENXIO)?;

    let alarm_irq = if !node.property_read_bool(c"qcom,no-alarm") {
        Some(pdev.irq_by_index(0).map_err(|_| ENXIO)?)
    } else {
        None
    };
    let allow_set_time = node.property_read_bool(c"allow-set-time");
    let offset = if !allow_set_time {
        probe_offset(dev)?
    } else {
        0
    };

    // pm8xxx_rtc_enable.
    regmap.update_bits(regs.ctrl, PM8XXX_RTC_ENABLE, PM8XXX_RTC_ENABLE)?;

    let rtc_dd = Arc::new(
        Pm8xxxRtc {
            regmap,
            allow_set_time,
            regs,
            offset,
        },
        GFP_KERNEL,
    )?;
    let rtc = rtc::Registration::register(dev, rtc_dd.clone(), 0, i64::from(u32::MAX))?;
    let irq = match alarm_irq {
        Some(request) => Some(
            irq::Registration::new(
                request,
                irq::Flags::TRIGGER_RISING,
                c"pm8xxx_rtc_alarm",
                AlarmTrigger {
                    rtc_dd,
                    rtc: rtc.device().clone(),
                },
            )
            .__pinned_init()?,
        ),
        None => None,
    };
    Ok(Pm8xxx {
        _irq: irq,
        _rtc: rtc,
    })
}

kernel::of_device_table!(
    PM8XXX_ID_TABLE,
    &'static Pm8xxxRtcRegs,
    [
        (of::DeviceId::new(c"qcom,pm8921-rtc"), &PM8921_REGS),
        (of::DeviceId::new(c"qcom,pm8058-rtc"), &PM8058_REGS),
        (of::DeviceId::new(c"qcom,pm8941-rtc"), &PM8941_REGS),
        (of::DeviceId::new(c"qcom,pmk8350-rtc"), &PMK8350_REGS),
    ]
);

struct Pm8xxxRtcDriver;

impl platform::Driver for Pm8xxxRtcDriver {
    type IdInfo = &'static Pm8xxxRtcRegs;
    type Data<'bound> = Pm8xxx<'bound>;
    const OF_ID_TABLE: Option<of::IdTable<&'static Pm8xxxRtcRegs>> = Some(&PM8XXX_ID_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        info: Option<&'bound &'static Pm8xxxRtcRegs>,
    ) -> impl PinInit<Pm8xxx<'bound>, Error> + 'bound {
        pm8xxx_rtc_probe(pdev, info.copied().ok_or(ENXIO)?)
    }
}

kernel::module_platform_driver! {
    type: Pm8xxxRtcDriver,
    name: "rtc-pm8xxx",
    authors: ["Anirudh Ghayal <aghayal@codeaurora.org>", "Johan Hovold <johan@kernel.org>"],
    description: "PMIC8xxx RTC driver",
    license: "GPL v2",
}
