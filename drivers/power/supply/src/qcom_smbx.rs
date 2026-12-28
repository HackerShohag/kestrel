// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2016-2019 The Linux Foundation. All rights reserved.
// Copyright (c) 2023, Linaro Ltd.

// Translated from Linux 7.3.5's drivers/power/supply/qcom_smbx.c
// (GPL-2.0-only), onto kestrel-rfl.

//! The battery charger in Qualcomm's PMI8998 and PM660 (SMB2): what it is
//! doing, and what feeds it.
//!
//! The charger works on its own, with the limits the boot loader set.
//!
//! Differences from Linux: this driver only watches. Linux sets the
//! charger up anew when it starts (whether to charge, charging currents,
//! the voltage to charge to, the watchdog), sets the input current for
//! the kind of USB port, and lets root stop charging or change that
//! current. None of it is here, nor are the interrupts, which Linux needs
//! to act on a new cable, and which would have to be enabled in the PMIC.
//! The current and voltage at the USB port are missing because the ADC
//! that measures them has no driver yet. The limits found are logged.

use alloc::format;
use alloc::sync::Arc;

use kernel::device::{Core, Device};
use kernel::of;
use kernel::platform;
use kernel::power_supply::{self, Health, PowerSupplyOps, Property, Status, Type, UsbType, Value};
use kernel::prelude::*;
use kernel::regmap::{self, Regmap};

const BATTERY_CHARGER_STATUS_1: u32 = 0x06;
const BATTERY_CHARGER_STATUS_MASK: u8 = 0x07;
const BATTERY_CHARGER_STATUS_2: u32 = 0x07;
const CHARGER_ERROR_STATUS_BAT_OV_BIT: u8 = 1 << 5;
const BAT_TEMP_STATUS_HOT_SOFT_LIMIT_BIT: u8 = 1 << 3;
const BAT_TEMP_STATUS_COLD_SOFT_LIMIT_BIT: u8 = 1 << 2;
const BAT_TEMP_STATUS_TOO_HOT_BIT: u8 = 1 << 1;
const BAT_TEMP_STATUS_TOO_COLD_BIT: u8 = 1 << 0;

const CHARGING_ENABLE_CMD: u32 = 0x42;
const CHGR_CFG2: u32 = 0x51;
const PRE_CHARGE_CURRENT_CFG: u32 = 0x60;
const PRE_CHARGE_CURRENT_SETTING_MASK: u8 = 0x3f;
const FAST_CHARGE_CURRENT_CFG: u32 = 0x61;
const FLOAT_VOLTAGE_CFG: u32 = 0x70;

const APSD_STATUS: u32 = 0x307;
const APSD_DTC_STATUS_DONE_BIT: u8 = 1 << 0;
const APSD_RESULT_STATUS: u32 = 0x308;
const FLOAT_CHARGER_BIT: u8 = 1 << 4;
const DCP_CHARGER_BIT: u8 = 1 << 3;
const CDP_CHARGER_BIT: u8 = 1 << 2;
const OCP_CHARGER_BIT: u8 = 1 << 1;
const USBIN_CMD_IL: u32 = 0x340;
const USBIN_CURRENT_LIMIT_CFG: u32 = 0x370;

const ICL_STATUS: u32 = 0x607;
const POWER_PATH_STATUS: u32 = 0x60b;
const P_PATH_USE_USBIN_BIT: u8 = 1 << 4;
const P_PATH_VALID_INPUT_POWER_SOURCE_STS_BIT: u8 = 1 << 0;
const WD_CFG: u32 = 0x651;
const SNARL_BARK_BITE_WD_CFG: u32 = 0x653;

/// Registers represent current in increments of 1/40th of an amp.
const CURRENT_SCALE_FACTOR: i32 = 25_000;
const FLOAT_VOLTAGE_MIN_UV: i32 = 3_487_500;
const FLOAT_VOLTAGE_STEP_UV: i32 = 7_500;

// `enum charger_status`: up to here the battery is being charged.
const TAPER_CHARGE: u8 = 4;
const TERMINATE_CHARGE: u8 = 5;
const INHIBIT_CHARGE: u8 = 6;

/// The charger's registers. There is no way to write them: a wrong limit
/// can damage the battery.
struct Registers {
    regmap: Regmap,
    base: u32,
}

impl Registers {
    fn read(&self, register: u32) -> Result<u8> {
        Ok(self.regmap.read(self.base + register)? as u8)
    }
}

/// `struct smb_chip`.
struct Charger {
    registers: Registers,
    model: &'static str,
}

impl Charger {
    /// Whether USB feeds the phone, `smb_get_prop_usb_online`.
    fn usb_online(&self) -> Result<bool> {
        let needed = P_PATH_USE_USBIN_BIT | P_PATH_VALID_INPUT_POWER_SOURCE_STS_BIT;
        Ok(self.registers.read(POWER_PATH_STATUS)? & needed == needed)
    }

    /// The kind of port, as the charger found out when the cable came
    /// (`smb_apsd_get_charger_type`: "automatic power source detection").
    fn usb_type(&self) -> Result<UsbType> {
        if !self.usb_online()? {
            return Ok(UsbType::Unknown);
        }
        if self.registers.read(APSD_STATUS)? & APSD_DTC_STATUS_DONE_BIT == 0 {
            return Err(EAGAIN);
        }
        let result = self.registers.read(APSD_RESULT_STATUS)?;
        Ok(if result & CDP_CHARGER_BIT != 0 {
            UsbType::Cdp
        } else if result & (DCP_CHARGER_BIT | OCP_CHARGER_BIT | FLOAT_CHARGER_BIT) != 0 {
            UsbType::Dcp
        } else {
            UsbType::Sdp
        })
    }

    /// `smb_get_prop_status`.
    fn status(&self) -> Result<Status> {
        if !self.usb_online()? {
            return Ok(Status::Discharging);
        }
        let status = self.registers.read(BATTERY_CHARGER_STATUS_1)?;
        if self.registers.read(BATTERY_CHARGER_STATUS_2)? & CHARGER_ERROR_STATUS_BAT_OV_BIT != 0 {
            return Ok(Status::NotCharging);
        }
        Ok(match status & BATTERY_CHARGER_STATUS_MASK {
            0..=TAPER_CHARGE => Status::Charging,
            TERMINATE_CHARGE | INHIBIT_CHARGE => Status::Full,
            // DISABLE_CHARGE.
            _ => Status::NotCharging,
        })
    }

    /// `smb_get_prop_health`.
    fn health(&self) -> Result<Health> {
        let status = self.registers.read(BATTERY_CHARGER_STATUS_2)?;
        let has = |bit| status & bit != 0;
        Ok(if has(CHARGER_ERROR_STATUS_BAT_OV_BIT) {
            Health::Overvoltage
        } else if has(BAT_TEMP_STATUS_TOO_COLD_BIT) {
            Health::Cold
        } else if has(BAT_TEMP_STATUS_TOO_HOT_BIT) {
            Health::Overheat
        } else if has(BAT_TEMP_STATUS_COLD_SOFT_LIMIT_BIT) {
            Health::Cool
        } else if has(BAT_TEMP_STATUS_HOT_SOFT_LIMIT_BIT) {
            Health::Warm
        } else {
            Health::Good
        })
    }

    /// Say how the boot loader left the charger, which is how it charges.
    fn log_setup(&self, dev: &Device<Core<'_>>) -> Result {
        let read = |register| self.registers.read(register);
        let milliamps = |register| read(register).map(|raw| i32::from(raw) * 25);
        let float =
            FLOAT_VOLTAGE_MIN_UV + i32::from(read(FLOAT_VOLTAGE_CFG)?) * FLOAT_VOLTAGE_STEP_UV;
        dev_info!(
            dev,
            "as the boot loader set it: charges to {} mV with up to {} mA ({} mA when empty), input limit {} mA\n",
            float / 1000,
            milliamps(FAST_CHARGE_CURRENT_CFG)?,
            i32::from(read(PRE_CHARGE_CURRENT_CFG)? & PRE_CHARGE_CURRENT_SETTING_MASK) * 25,
            milliamps(USBIN_CURRENT_LIMIT_CFG)?
        );
        dev_info!(
            dev,
            "enable command {:#04x}, configuration {:#04x}, input command {:#04x}, watchdog {:#04x} {:#04x}\n",
            read(CHARGING_ENABLE_CMD)?,
            read(CHGR_CFG2)?,
            read(USBIN_CMD_IL)?,
            read(WD_CFG)?,
            read(SNARL_BARK_BITE_WD_CFG)?
        );
        Ok(())
    }
}

impl PowerSupplyOps for Charger {
    fn supply_type(&self) -> Type {
        Type::Usb
    }

    /// `smb_properties`, less the current and voltage of the port.
    fn properties(&self) -> &'static [Property] {
        &[
            Property::Manufacturer,
            Property::ModelName,
            Property::CurrentMax,
            Property::Status,
            Property::Health,
            Property::Online,
            Property::UsbType,
        ]
    }

    fn usb_types(&self) -> &'static [UsbType] {
        &[UsbType::Unknown, UsbType::Sdp, UsbType::Dcp, UsbType::Cdp]
    }

    /// `smb_get_property`.
    fn get_property(&self, property: Property) -> Result<Value> {
        match property {
            Property::Manufacturer => Ok(Value::Text("Qualcomm")),
            Property::ModelName => Ok(Value::Text(self.model)),
            // The input limit in force, `smb_get_current_limit`.
            Property::CurrentMax => {
                let limit = self.registers.read(ICL_STATUS)?;
                Ok(Value::Int(i32::from(limit) * CURRENT_SCALE_FACTOR))
            }
            Property::Status => self.status().map(Value::Status),
            Property::Health => self.health().map(Value::Health),
            Property::Online => Ok(Value::Int(i32::from(self.usb_online()?))),
            Property::UsbType => self.usb_type().map(Value::UsbType),
            _ => Err(EINVAL),
        }
    }
}

/// `smb_probe`, without what it writes.
fn smb_probe(
    pdev: &platform::Device<Core<'_>>,
    model: &'static str,
) -> Result<power_supply::Registration> {
    let dev = pdev.as_ref();
    let parent = dev.parent().ok_or(ENODEV)?;
    let regmap = regmap::dev_get_regmap(&*parent).ok_or(ENODEV)?;
    let node = dev.fwnode().ok_or(ENODEV)?;
    let base = node.property_read::<u32>(c"reg").required_by(dev)?;
    let charger = Arc::new(Charger {
        registers: Registers { regmap, base },
        model,
    });
    charger.log_setup(dev)?;
    power_supply::Registration::register(&format!("{model}-charger"), charger)
}

kernel::of_device_table!(
    SMB_MATCH_ID_TABLE,
    &'static str,
    [
        (of::DeviceId::new(c"qcom,pmi8998-charger"), "pmi8998"),
        (of::DeviceId::new(c"qcom,pm660-charger"), "pm660"),
    ]
);

struct QcomSpmiSmb;

impl platform::Driver for QcomSpmiSmb {
    type IdInfo = &'static str;
    type Data<'bound> = power_supply::Registration;
    const OF_ID_TABLE: Option<of::IdTable<&'static str>> = Some(&SMB_MATCH_ID_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        model: Option<&'bound &'static str>,
    ) -> impl PinInit<power_supply::Registration, Error> + 'bound {
        smb_probe(pdev, model.copied().ok_or(ENODEV)?)
    }
}

kernel::module_platform_driver! {
    type: QcomSpmiSmb,
    name: "qcom-smbx-charger",
    authors: ["Casey Connolly <casey.connolly@linaro.org>"],
    description: "Qualcomm SMB2 Charger Driver",
    license: "GPL",
}
