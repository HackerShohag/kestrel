// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2006 MontaVista Software, Inc. (Deepak Saxena <dsaxena@plexity.net>)
// Copyright (C) 2010 ST-Ericsson AB (Mian Yousaf Kaukab <mian.yousaf.kaukab@stericsson.com>)

// Translated from Linux 7.3.5's drivers/rtc/rtc-pl031.c (GPL-2.0-or-later,
// used here under GPL-2.0), onto kestrel-rfl.

//! Real Time Clock interface for ARM AMBA PrimeCell 031 RTC.
//!
//! Differences from the C driver: Linux binds it as an AMBA device, by
//! the peripheral ID in its registers; here it is a platform device
//! matched by `arm,pl031`, and probe does what Linux's AMBA bus does
//! before the driver's probe: it enables the bus clock (`apb_pclk`) and
//! checks the peripheral ID against the same table. The second ST variant (`stv2`, with a BCD calendar in
//! hardware) is left out: no machine Kestrel runs on has it, and the ID
//! table refuses it. Wake-up from suspend is left out with suspend.

use kernel::device::Core;
use kernel::io::Io;
use kernel::io::mem::DevresIoMem;
use kernel::prelude::*;
use kernel::revocable::RevocableGuard;
use kernel::rtc::{
    self, RtcDevice, RtcOps, RtcTime, RtcWkAlrm, rtc_time64_to_tm, rtc_tm_to_time64,
};
use kernel::sync::Arc;
use kernel::{irq, of, platform};

// Register definitions.
const RTC_DR: usize = 0x00; // Data read register
const RTC_MR: usize = 0x04; // Match register
const RTC_LR: usize = 0x08; // Data load register
const RTC_CR: usize = 0x0c; // Control register
const RTC_IMSC: usize = 0x10; // Interrupt mask and set register
const RTC_RIS: usize = 0x14; // Raw interrupt status register
const RTC_MIS: usize = 0x18; // Masked interrupt status register
const RTC_ICR: usize = 0x1c; // Interrupt clear register
// ST variants have additional timer functionality.
const RTC_YDR: usize = 0x30; // Year data read register
const RTC_YLR: usize = 0x38; // Year data load register

const RTC_CR_EN: u32 = 1 << 0; // counter enable bit
const RTC_CR_CWEN: u32 = 1 << 26; // Clockwatch enable bit

// Common bit definitions for Interrupt status and control registers.
const RTC_BIT_AI: u32 = 1 << 0; // Alarm interrupt bit

// Common bit definitions for ST v2 for reading/writing time.
const RTC_WDAY_SHIFT: u32 = 17;
const RTC_WDAY_MASK: u32 = 0x7 << RTC_WDAY_SHIFT; // Day of Week [1-7] 1=Sunday
const RTC_MDAY_MASK: u32 = 0x1f << 20; // Day of Month [1-31]
const RTC_MON_MASK: u32 = 0xf << 25; // Month [1-12] 1=January

/// The register window an AMBA device decodes.
const SIZE: usize = 0x1000;

/// PrimeCell peripheral identification registers.
const PERIPH_ID: usize = 0xfe0;

/// Per-vendor variations.
struct Pl031VendorData {
    /// An ST Microelectronics version with a clockwatch function.
    clockwatch: bool,
    /// An ST Microelectronics version that needs the weekday fix.
    st_weekday: bool,
    /// Special interrupt flags.
    irqflags: irq::Flags,
    /// The earliest time the clock holds, in seconds since 1970.
    range_min: i64,
    /// The latest.
    range_max: i64,
}

/// Operations for the original ARM version.
static ARM_PL031: Pl031VendorData = Pl031VendorData {
    clockwatch: false,
    st_weekday: false,
    irqflags: irq::Flags::TRIGGER_NONE,
    range_min: 0,
    range_max: u32::MAX as i64,
};

/// The first ST derivative.
static STV1_PL031: Pl031VendorData = Pl031VendorData {
    clockwatch: true,
    st_weekday: true,
    irqflags: irq::Flags::TRIGGER_NONE,
    range_min: 0,
    range_max: u32::MAX as i64,
};

/// Linux's `amba_id`: a peripheral ID, the bits of it that count, and
/// the variant.
struct AmbaId {
    id: u32,
    mask: u32,
    data: &'static Pl031VendorData,
}

static PL031_IDS: [AmbaId; 2] = [
    AmbaId {
        id: 0x0004_1031,
        mask: 0x000f_ffff,
        data: &ARM_PL031,
    },
    // ST Micro variants.
    AmbaId {
        id: 0x0018_0031,
        mask: 0x00ff_ffff,
        data: &STV1_PL031,
    },
];

/// The driver's state, shared by the clock operations and the interrupt
/// handler (Linux's `struct pl031_local`).
struct Pl031Local {
    base: Arc<DevresIoMem<SIZE>>,
}

impl Pl031Local {
    /// The registers, unless the driver has been unbound.
    fn base(&self) -> Result<RevocableGuard<'_, kernel::io::mem::IoMem<'static, SIZE>>> {
        self.base.try_access().ok_or(ENXIO)
    }

    fn alarm_irq_enable(&self, enabled: bool) -> Result {
        let base = self.base()?;
        let base = &*base;
        // Clear any pending alarm interrupts.
        base.write32(RTC_BIT_AI, RTC_ICR);

        let imsc = base.read32(RTC_IMSC);

        if enabled {
            base.write32(imsc | RTC_BIT_AI, RTC_IMSC);
        } else {
            base.write32(imsc & !RTC_BIT_AI, RTC_IMSC);
        }
        Ok(())
    }
}

impl RtcOps for Pl031Local {
    fn read_time(&self) -> Result<RtcTime> {
        let base = self.base()?;
        Ok(rtc_time64_to_tm(i64::from((&*base).read32(RTC_DR))))
    }

    fn set_time(&self, tm: &RtcTime) -> Result {
        let base = self.base()?;
        (&*base).write32(rtc_tm_to_time64(tm) as u32, RTC_LR);
        Ok(())
    }

    fn read_alarm(&self) -> Result<RtcWkAlrm> {
        let base = self.base()?;
        let base = &*base;
        Ok(RtcWkAlrm {
            time: rtc_time64_to_tm(i64::from(base.read32(RTC_MR))),
            pending: base.read32(RTC_RIS) & RTC_BIT_AI != 0,
            enabled: base.read32(RTC_IMSC) & RTC_BIT_AI != 0,
        })
    }

    fn set_alarm(&self, alarm: &RtcWkAlrm) -> Result {
        {
            let base = self.base()?;
            (&*base).write32(rtc_tm_to_time64(&alarm.time) as u32, RTC_MR);
        }
        self.alarm_irq_enable(alarm.enabled)
    }

    fn alarm_irq_enable(&self, enabled: bool) -> Result {
        Pl031Local::alarm_irq_enable(self, enabled)
    }
}

/// The interrupt handler's state: the registers and the clock to report
/// alarms to.
struct Pl031Interrupt {
    local: Arc<Pl031Local>,
    rtc: Arc<RtcDevice>,
}

impl irq::Handler for Pl031Interrupt {
    fn handle(&self) -> irq::IrqReturn {
        let Ok(base) = self.local.base() else {
            return irq::IrqReturn::None;
        };
        let base = &*base;
        let rtcmis = base.read32(RTC_MIS);
        if rtcmis & RTC_BIT_AI != 0 {
            base.write32(RTC_BIT_AI, RTC_ICR);
            let events = rtc::events::RTC_AF | rtc::events::RTC_IRQF;
            self.rtc.update_irq(1, events);

            return irq::IrqReturn::Handled;
        }
        irq::IrqReturn::None
    }
}

/// What the driver keeps while it is bound.
struct Pl031<'bound> {
    /// The AMBA bus clock, enabled while bound.
    _pclk: kernel::clk::OptionalClk,
    _rtc: rtc::Registration,
    _irq: Option<irq::Registration<'bound, Pl031Interrupt>>,
}

struct Pl031Driver;

kernel::of_device_table!(
    OF_TABLE,
    <Pl031Driver as platform::Driver>::IdInfo,
    [(of::DeviceId::new(c"arm,pl031"), ())]
);

impl platform::Driver for Pl031Driver {
    type IdInfo = ();
    type Data<'bound> = Pl031<'bound>;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&OF_TABLE);

    fn probe<'bound>(
        adev: &'bound platform::Device<Core<'_>>,
        _id_info: Option<&'bound ()>,
    ) -> impl PinInit<Pl031<'bound>, Error> + 'bound {
        let dev = adev.as_ref();
        // The AMBA bus's part (amba_get_enable_pclk): the peripheral's bus
        // clock, if the device tree names one.
        let pclk = kernel::clk::OptionalClk::get(dev, Some(c"apb_pclk"))?;
        pclk.prepare_enable()?;
        let ldata = adev
            .io_request_by_index(0)
            .ok_or(ENODEV)?
            .iomap_sized::<SIZE>()?;
        let base = &ldata;

        // What the AMBA bus matches on in Linux.
        let periphid = (0..4).fold(0u32, |id, index| {
            id | (base.read32(PERIPH_ID + 4 * index) & 0xff) << (8 * index)
        });
        let vendor = PL031_IDS
            .iter()
            .find(|id| periphid & id.mask == id.id)
            .ok_or(ENODEV)?
            .data;
        dev_dbg!(dev, "designer ID = 0x{:02x}\n", periphid >> 12 & 0xff);
        dev_dbg!(dev, "revision = 0x{:01x}\n", periphid >> 20 & 0xf);

        let mut data = base.read32(RTC_CR);
        // Enable the clockwatch on ST Variants.
        if vendor.clockwatch {
            data |= RTC_CR_CWEN;
        } else {
            data |= RTC_CR_EN;
        }
        base.write32(data, RTC_CR);

        // On ST PL031 variants, the RTC reset value does not provide
        // correct weekday for 2000-01-01. Correct the erroneous sunday to
        // saturday.
        if vendor.st_weekday && base.read32(RTC_YDR) == 0x2000 {
            let time = base.read32(RTC_DR);
            if time & (RTC_MON_MASK | RTC_MDAY_MASK | RTC_WDAY_MASK) == 0x0212_0000 {
                let time = time | (0x7 << RTC_WDAY_SHIFT);
                base.write32(0x2000, RTC_YLR);
                base.write32(time, RTC_LR);
            }
        }

        let local = Arc::new(
            Pl031Local {
                base: Arc::new(ldata.into_devres()?, GFP_KERNEL)?,
            },
            GFP_KERNEL,
        )?;
        let rtc =
            rtc::Registration::register(dev, local.clone(), vendor.range_min, vendor.range_max)?;

        let irq = if adev.irq_count() > 0 {
            let handler = Pl031Interrupt {
                local,
                rtc: rtc.device().clone(),
            };
            Some(
                adev.request_irq_by_index(vendor.irqflags, 0, c"rtc-pl031", handler)
                    .__pinned_init()?,
            )
        } else {
            None
        };

        Ok(Pl031 {
            _pclk: pclk,
            _rtc: rtc,
            _irq: irq,
        })
    }
}

kernel::module_platform_driver! {
    type: Pl031Driver,
    name: "rtc-pl031",
    authors: ["Deepak Saxena <dsaxena@plexity.net>"],
    description: "ARM AMBA PL031 RTC Driver",
    license: "GPL",
}
