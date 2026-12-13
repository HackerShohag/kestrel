// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2015, The Linux Foundation. All rights reserved.
// Copyright (c) 2018, Linaro Limited
// Copyright (c) 2019, 2020, Linaro Ltd.

// Translated (in part) from Linux 7.3.5's drivers/thermal/qcom/tsens.c,
// tsens-v2.c and tsens.h (GPL-2.0), onto kestrel-rfl.

//! The Qualcomm TSENS temperature sensor, version 2 (MSM8996, MSM8998,
//! SDM845): each controller has up to 16 sensors that report their
//! temperature in tenths of a degree, and interrupts when a sensor leaves
//! the window its thresholds set.
//!
//! The controller has two register ranges: SROT, which the boot firmware
//! configures and this driver only reads (the version, and whether the
//! controller is on), and TM, with each sensor's status and thresholds.
//! Each sensor that the device tree's `thermal-zones` names becomes a
//! thermal zone; its thresholds follow the zone's trips (`set_trips`),
//! and the "uplow" interrupt updates the zones whose sensors crossed one.
//!
//! Left out: the older versions (v0.1 and v1, with their calibration
//! from fuses), the combined interrupt of the IPQ chips, hwmon, debugfs
//! and suspend. Unlike Linux, the driver does not unmask the watchdog's
//! bark or mask the cycle-completion monitor on v2.3 and later: it leaves
//! the watchdog as the boot firmware set it. Linux's critical interrupt
//! handler clears a bark, which this one cannot do without writing the
//! watchdog, so the critical interrupt is only requested when both of
//! those sources are masked; otherwise a pending bark would keep the
//! level-triggered line raised.

use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::device::Core;
use kernel::device::property::FwNode;
use kernel::io::Io;
use kernel::io::mem::DevresIoMem;
use kernel::prelude::*;
use kernel::sync::{Mutex, SpinLock};
use kernel::thermal::{ThermalZone, ZoneOps};
use kernel::{irq, of, platform};

// SROT registers.
pub(crate) const SROT_HW_VER_OFF: usize = 0x0000;
pub(crate) const SROT_CTRL_OFF: usize = 0x0004;

// TM registers.
pub(crate) const TM_INT_EN_OFF: usize = 0x0004;
pub(crate) const TM_UPPER_LOWER_INT_CLEAR_OFF: usize = 0x000c;
pub(crate) const TM_UPPER_LOWER_INT_MASK_OFF: usize = 0x0010;
pub(crate) const TM_CRITICAL_INT_CLEAR_OFF: usize = 0x0018;
pub(crate) const TM_CRITICAL_INT_MASK_OFF: usize = 0x001c;
pub(crate) const TM_SN_UPPER_LOWER_THRESHOLD_OFF: usize = 0x0020;
pub(crate) const TM_SN_STATUS_OFF: usize = 0x00a0;

// Fields: VER_MAJOR, VER_MINOR, TSENS_EN.
const VER_MAJOR_SHIFT: u32 = 28;
const VER_MINOR_SHIFT: u32 = 16;
const VER_MINOR_MASK: u32 = 0xfff;
const TSENS_EN: u32 = 1 << 0;
// INT_EN: separate enables for the upper, lower and critical interrupts.
const INT_EN_MASK: u32 = 0x7;
// LOW_THRESH and UP_THRESH in Sn_UPPER_LOWER_THRESHOLD.
const LOW_THRESH_SHIFT: u32 = 0;
const UP_THRESH_SHIFT: u32 = 12;
const THRESH_MASK: u32 = 0xfff;
// UP_INT_* are bits 16-31 of the upper/lower registers, LOW_INT_* 0-15.
const UP_INT_SHIFT: u32 = 16;
// The watchdog's bark and the cycle-completion monitor share the critical
// interrupt's registers (v2.3 and later).
const WDOG_BARK: u32 = 1 << 31;
const CC_MON: u32 = 1 << 30;
// Sn_STATUS.
const LAST_TEMP_MASK: u32 = 0xfff;
const LAST_TEMP_RESOLUTION: u32 = 11;
const LOWER_STATUS: u32 = 1 << 17;
const UPPER_STATUS: u32 = 1 << 18;
const CRITICAL_STATUS: u32 = 1 << 19;
const VALID: u32 = 1 << 21;

/// How often to read a sensor for a valid sample.
const MAX_READ_RETRY: usize = 3;

/// `tsens_v2_feat`.
const MAX_SENSORS: u32 = 16;
const TRIP_MIN_TEMP: i32 = -40000;
const TRIP_MAX_TEMP: i32 = 120000;

/// `enum tsens_irq_type`.
#[derive(Clone, Copy)]
enum IrqType {
    Lower,
    Upper,
    Critical,
}

/// The TM registers (`priv->tm_map`).
pub(crate) struct Tm {
    io: DevresIoMem,
    /// `ul_lock`: serialises the read-modify-writes of the registers
    /// several sensors share.
    lock: SpinLock<()>,
}

/// `tsens_hw_to_mC`: deciCelsius, sign-extended from bit 11, to
/// milliCelsius.
pub(crate) fn hw_to_mc(temp: u32) -> i32 {
    let shift = 31 - LAST_TEMP_RESOLUTION;
    (((temp << shift) as i32) >> shift) * 100
}

/// `tsens_mC_to_hw`: milliCelsius to deciCelsius, in the 12 bits of a
/// threshold field.
pub(crate) fn mc_to_hw(temp: i32) -> u32 {
    ((temp / 100) as u32) & THRESH_MASK
}

impl Tm {
    fn read(&self, offset: usize) -> Result<u32> {
        let io = self.io.try_access().ok_or(ENXIO)?;
        (&*io).try_read32(offset)
    }

    /// `regmap_update_bits`: the register is written only if it changes.
    /// Called with `lock` held.
    fn update_bits(&self, offset: usize, mask: u32, value: u32) -> Result {
        let io = self.io.try_access().ok_or(ENXIO)?;
        let old = (&*io).try_read32(offset)?;
        let new = (old & !mask) | (value & mask);
        if new != old {
            (&*io).try_write32(new, offset)?;
        }
        Ok(())
    }

    /// `tsens_set_interrupt_v2`. To enable the interrupt flag for a
    /// sensor, clear its mask bit; to disable it, mask further interrupts
    /// and write 1 followed by 0 to clear it. Called with `lock` held.
    fn set_interrupt(&self, hw_id: u32, irq_type: IrqType, enable: bool) -> Result {
        let (mask, clear, bit) = match irq_type {
            IrqType::Upper => (
                TM_UPPER_LOWER_INT_MASK_OFF,
                TM_UPPER_LOWER_INT_CLEAR_OFF,
                1 << (UP_INT_SHIFT + hw_id),
            ),
            IrqType::Lower => (
                TM_UPPER_LOWER_INT_MASK_OFF,
                TM_UPPER_LOWER_INT_CLEAR_OFF,
                1 << hw_id,
            ),
            IrqType::Critical => (
                TM_CRITICAL_INT_MASK_OFF,
                TM_CRITICAL_INT_CLEAR_OFF,
                1 << hw_id,
            ),
        };
        if enable {
            self.update_bits(mask, bit, 0)
        } else {
            self.update_bits(mask, bit, bit)?;
            self.update_bits(clear, bit, bit)?;
            self.update_bits(clear, bit, 0)
        }
    }

    /// `tsens_threshold_violated`: the sensor's upper, lower and critical
    /// status bits, if any is set.
    fn threshold_violated(&self, hw_id: u32) -> Result<Option<u32>> {
        let status = self.read(TM_SN_STATUS_OFF + 4 * hw_id as usize)?;
        let violated = status & (UPPER_STATUS | LOWER_STATUS | CRITICAL_STATUS);
        Ok((violated != 0).then_some(violated))
    }

    /// `tsens_read_temp`: the sensor's last temperature, in deciCelsius.
    /// As per the hardware guidelines, if none of the attempts observes a
    /// valid sample, a stable fallback value is returned: the second if
    /// the first two match, else the third if the last two do.
    fn read_temp(&self, hw_id: u32) -> Result<u32> {
        let mut temp_val = [0u32; MAX_READ_RETRY];
        for value in temp_val.iter_mut() {
            let status = self.read(TM_SN_STATUS_OFF + 4 * hw_id as usize)?;
            *value = status & LAST_TEMP_MASK;
            if status & VALID != 0 {
                return Ok(*value);
            }
        }
        if temp_val[0] == temp_val[1] {
            Ok(temp_val[1])
        } else if temp_val[1] == temp_val[2] {
            Ok(temp_val[2])
        } else {
            Err(EAGAIN)
        }
    }

    /// `get_temp_tsens_valid`.
    fn get_temp_valid(&self, hw_id: u32) -> Result<i32> {
        self.read_temp(hw_id).map(hw_to_mc)
    }

    /// `tsens_set_trips`: interrupt when the sensor leaves `low..=high`.
    fn set_trips(&self, hw_id: u32, low: i32, high: i32) -> Result {
        let high_val = mc_to_hw(high.clamp(TRIP_MIN_TEMP, TRIP_MAX_TEMP));
        let low_val = mc_to_hw(low.clamp(TRIP_MIN_TEMP, TRIP_MAX_TEMP));
        let threshold = TM_SN_UPPER_LOWER_THRESHOLD_OFF + 4 * hw_id as usize;

        let _guard = self.lock.lock();
        // Write the new thresholds and clear the status.
        self.update_bits(
            threshold,
            THRESH_MASK << LOW_THRESH_SHIFT,
            low_val << LOW_THRESH_SHIFT,
        )?;
        self.update_bits(
            threshold,
            THRESH_MASK << UP_THRESH_SHIFT,
            high_val << UP_THRESH_SHIFT,
        )?;
        self.set_interrupt(hw_id, IrqType::Lower, true)?;
        self.set_interrupt(hw_id, IrqType::Upper, true)
    }

    /// `tsens_enable_irq`, `tsens_disable_irq`.
    fn set_int_en(&self, enable: bool) -> Result {
        let _guard = self.lock.lock();
        let value = if enable { INT_EN_MASK } else { 0 };
        self.update_bits(TM_INT_EN_OFF, INT_EN_MASK, value)
    }
}

/// A sensor's zone operations (`tsens_of_ops`).
struct Sensor {
    tm: Arc<Tm>,
    hw_id: u32,
}

impl ZoneOps for Sensor {
    fn get_temp(&self) -> Result<i32> {
        self.tm.get_temp_valid(self.hw_id)
    }

    fn set_trips(&self, low: i32, high: i32) -> Result {
        self.tm.set_trips(self.hw_id, low, high)
    }
}

/// What the interrupt handlers share (`struct tsens_priv`): the sensors
/// that have a zone, by hardware id.
struct Priv {
    tm: Arc<Tm>,
    zones: Mutex<Vec<(u32, ThermalZone)>>,
}

impl Priv {
    /// `tsens_irq_thread`: update the zones whose sensors violated their
    /// thresholds. The level-triggered interrupt might deassert if the
    /// temperature returned to within the thresholds by the time the
    /// handler got scheduled; that counts as handled.
    fn uplow(&self) -> irq::IrqReturn {
        let zones = self.zones.lock();
        for (hw_id, zone) in zones.iter() {
            if let Ok(Some(_)) = self.tm.threshold_violated(*hw_id) {
                zone.update();
            }
        }
        irq::IrqReturn::Handled
    }

    /// `tsens_critical_irq_thread`, without the watchdog: mask the
    /// critical interrupt of each sensor that violated its critical
    /// threshold (critical interrupts are unused, as on Linux; the zones'
    /// critical trips act on the upper threshold).
    fn critical(&self) -> irq::IrqReturn {
        let zones = self.zones.lock();
        for (hw_id, _) in zones.iter() {
            let hw_id = *hw_id;
            let Ok(Some(violated)) = self.tm.threshold_violated(hw_id) else {
                continue;
            };
            if self.tm.get_temp_valid(hw_id).is_err() {
                pr_err!("tsens: [{hw_id}] error reading sensor\n");
                continue;
            }
            let _guard = self.tm.lock.lock();
            let masked = self
                .tm
                .read(TM_CRITICAL_INT_MASK_OFF)
                .map_or(true, |mask| mask & (1 << hw_id) != 0);
            if violated & CRITICAL_STATUS != 0 && !masked {
                let _ = self.tm.set_interrupt(hw_id, IrqType::Critical, false);
            }
        }
        irq::IrqReturn::Handled
    }
}

struct Uplow(Arc<Priv>);

impl irq::ThreadedHandler for Uplow {
    fn handle_threaded(&self) -> irq::IrqReturn {
        self.0.uplow()
    }
}

struct Critical(Arc<Priv>);

impl irq::ThreadedHandler for Critical {
    fn handle_threaded(&self) -> irq::IrqReturn {
        self.0.critical()
    }
}

/// What the driver keeps while bound. The interrupts go before the zones,
/// as Linux's devm resources are released in reverse.
struct Tsens<'bound> {
    _uplow: Option<irq::ThreadedRegistration<'bound, Uplow>>,
    _critical: Option<irq::ThreadedRegistration<'bound, Critical>>,
    priv_: Arc<Priv>,
}

impl Drop for Tsens<'_> {
    /// `tsens_remove`.
    fn drop(&mut self) {
        let _ = self.priv_.tm.set_int_en(false);
    }
}

/// `tsens_register_irq`: an interrupt the device tree does not have is
/// not an error.
fn register_irq<'bound, T: irq::ThreadedHandler + Send + 'static>(
    pdev: &'bound platform::Device<Core<'_>>,
    irq_name: &'bound CStr,
    handler: T,
) -> Result<Option<irq::ThreadedRegistration<'bound, T>>> {
    if pdev.irq_by_name(irq_name).err() == Some(ENXIO) {
        return Ok(None);
    }
    let registration = pdev
        .request_threaded_irq_by_name(irq::Flags::ONESHOT, irq_name, c"tsens", handler)
        .__pinned_init()?;
    Ok(Some(registration))
}

/// `tsens_register`: a zone for each sensor that `thermal-zones` names.
fn register_zones(node: &FwNode, tm: &Arc<Tm>, num_sensors: u32) -> Vec<(u32, ThermalZone)> {
    let mut zones = Vec::new();
    for hw_id in 0..num_sensors {
        let sensor = Arc::new(Sensor {
            tm: tm.clone(),
            hw_id,
        });
        if let Ok(zone) = ThermalZone::of_register(node, hw_id, sensor) {
            zones.push((hw_id, zone));
        }
    }
    zones
}

struct TsensDriver;

kernel::of_device_table!(
    TSENS_TABLE,
    <TsensDriver as platform::Driver>::IdInfo,
    [(of::DeviceId::new(c"qcom,tsens-v2"), ())]
);

impl platform::Driver for TsensDriver {
    type IdInfo = ();
    type Data<'bound> = Tsens<'bound>;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&TSENS_TABLE);

    /// `tsens_probe` with `init_common`.
    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _id_info: Option<&'bound ()>,
    ) -> impl PinInit<Tsens<'bound>, Error> + 'bound {
        let dev = pdev.as_ref();
        let node = dev.fwnode().ok_or(ENODEV)?.clone();

        let num_sensors = node
            .property_read::<u32>(c"#qcom,sensors")
            .optional()
            .unwrap_or(0);
        if num_sensors == 0 || num_sensors > MAX_SENSORS {
            dev_err!(dev, "tsens_probe: invalid number of sensors\n");
            return Err(EINVAL);
        }

        // Device trees with SROT and TM in one range are those of older
        // chips; version 2 has them apart.
        let srot = pdev.io_request_by_index(1).ok_or(EINVAL)?.iomap()?;
        let tm = pdev.io_request_by_index(0).ok_or(EINVAL)?.iomap()?;

        let version = (&srot).try_read32(SROT_HW_VER_OFF)?;
        let ver_major = version >> VER_MAJOR_SHIFT;
        let ver_minor = (version >> VER_MINOR_SHIFT) & VER_MINOR_MASK;
        if (&srot).try_read32(SROT_CTRL_OFF)? & TSENS_EN == 0 {
            dev_err!(dev, "init_common: device not enabled\n");
            return Err(ENODEV);
        }
        // The watchdog is there on v2.3 and later (see the module's
        // documentation for why it is left alone).
        let critical_masked = ver_minor <= 2 || {
            let mask = (&tm).try_read32(TM_CRITICAL_INT_MASK_OFF)?;
            mask & (WDOG_BARK | CC_MON) == WDOG_BARK | CC_MON
        };

        let tm = Arc::new(Tm {
            io: tm.into_devres()?,
            lock: SpinLock::__new(()),
        });
        tm.set_int_en(true)?;

        let zones = register_zones(&node, &tm, num_sensors);
        let registered = zones.len();
        let priv_ = Arc::new(Priv {
            tm,
            zones: Mutex::__new(zones),
        });

        let uplow = register_irq(pdev, c"uplow", Uplow(priv_.clone()))?;
        let critical = if critical_masked {
            register_irq(pdev, c"critical", Critical(priv_.clone()))?
        } else {
            dev_info!(
                dev,
                "the watchdog's bark is not masked: not using the critical interrupt\n"
            );
            None
        };
        dev_info!(
            dev,
            "v{ver_major}.{ver_minor}: {num_sensors} sensors, {registered} in thermal zones\n"
        );
        Ok(Tsens {
            _uplow: uplow,
            _critical: critical,
            priv_,
        })
    }
}

kernel::module_platform_driver! {
    type: TsensDriver,
    name: "qcom-tsens",
    authors: ["The Linux Foundation", "Linaro Ltd."],
    description: "QCOM Temperature Sensor driver",
    license: "GPL v2",
}
