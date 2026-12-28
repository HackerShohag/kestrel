// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2016-2019 The Linux Foundation. All rights reserved.
// Copyright (c) 2023, Linaro Ltd.

// Translated from Linux 7.3.5's drivers/power/supply/qcom_smbx.c
// (GPL-2.0-only), onto kestrel-rfl.

//! The battery charger in Qualcomm's PMI8998 and PM660 (SMB2): what it is
//! doing, what feeds it, and a charging current that is safe
//! ([`charging`]).
//!
//! Differences from Linux: Linux sets the charger up anew when it starts
//! (whether to charge, charging currents, the voltage to charge to, the
//! watchdog), sets the input current for the kind of USB port, and lets
//! root stop charging or change that current. Here all of that stays as
//! the boot loader set it, which is logged, but for the charging current
//! and the watchdog. The interrupts are not used either; they would have
//! to be enabled in the PMIC. The current and voltage at the USB port are
//! missing because the ADC that measures them has no driver yet.

pub mod charging;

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
/// How much the battery is charged with, in the main phase.
const FAST_CHARGE_CURRENT_CFG: u32 = 0x61;
const FLOAT_VOLTAGE_CFG: u32 = 0x70;

const APSD_STATUS: u32 = 0x307;
const APSD_DTC_STATUS_DONE_BIT: u8 = 1 << 0;
const APSD_RESULT_STATUS: u32 = 0x308;
const APSD_RESULT_STATUS_MASK: u8 = 0x7f;
const FLOAT_CHARGER_BIT: u8 = 1 << 4;
const DCP_CHARGER_BIT: u8 = 1 << 3;
const CDP_CHARGER_BIT: u8 = 1 << 2;
const OCP_CHARGER_BIT: u8 = 1 << 1;
const USBIN_CMD_IL: u32 = 0x340;
const USBIN_CURRENT_LIMIT_CFG: u32 = 0x370;

/// Whether the charger takes less by itself when its source gives in.
const USBIN_AICL_OPTIONS_CFG: u32 = 0x380;
const USBIN_AICL_EN_BIT: u8 = 1 << 2;
const ICL_STATUS: u32 = 0x607;
const POWER_PATH_STATUS: u32 = 0x60b;
const P_PATH_USE_USBIN_BIT: u8 = 1 << 4;
const P_PATH_VALID_INPUT_POWER_SOURCE_STS_BIT: u8 = 1 << 0;
const BARK_BITE_WDOG_PET: u32 = 0x643;
const BARK_BITE_WDOG_PET_BIT: u8 = 1 << 0;
const WD_CFG: u32 = 0x651;
const WDOG_TIMER_EN_BIT: u8 = 1 << 0;
const SNARL_BARK_BITE_WD_CFG: u32 = 0x653;
const BITE_WDOG_DISABLE_CHARGING_CFG_BIT: u8 = 1 << 7;
const BARK_WDOG_TIMEOUT_MASK: u8 = 3 << 2;
const BITE_WDOG_TIMEOUT_MASK: u8 = 3;
/// The watchdog barks after 16 s ...
const BARK_WDOG_TIMEOUT_16S: u8 = 0;
/// ... and bites 8 s later.
const BITE_WDOG_TIMEOUT_8S: u8 = 3;

/// Registers represent current in increments of 1/40th of an amp.
const CURRENT_SCALE_FACTOR: i32 = 25_000;
const FLOAT_VOLTAGE_MIN_UV: i32 = 3_487_500;
const FLOAT_VOLTAGE_STEP_UV: i32 = 7_500;

// `enum charger_status`: up to here the battery is being charged.
const FAST_CHARGE: u8 = 2;
const TAPER_CHARGE: u8 = 4;
const TERMINATE_CHARGE: u8 = 5;
const INHIBIT_CHARGE: u8 = 6;
const DISABLE_CHARGE: u8 = 7;

/// [`charging::WALL_INPUT_UA`] as the register has it.
const WALL_INPUT: u8 = (charging::WALL_INPUT_UA / CURRENT_SCALE_FACTOR) as u8;

/// How the watchdog was set up.
#[derive(Clone, Copy)]
struct Watchdog {
    enable: u8,
    timeouts: u8,
}

/// The charger's registers. A wrong limit can damage the battery, so they
/// are only written by the methods here, each with the one value it is
/// for.
struct Registers {
    regmap: Regmap,
    base: u32,
}

impl Registers {
    fn read(&self, register: u32) -> Result<u8> {
        Ok(self.regmap.read(self.base + register)? as u8)
    }

    /// Write, and see that it was taken.
    fn write_checked(&self, register: u32, value: u8) -> Result {
        self.regmap.write(self.base + register, u32::from(value))?;
        if self.read(register)? != value {
            return Err(EIO);
        }
        Ok(())
    }

    /// Charge the battery with [`charging::CURRENT_UA`].
    fn allow_current(&self) -> Result {
        let value = (charging::CURRENT_UA / CURRENT_SCALE_FACTOR) as u8;
        self.write_checked(FAST_CHARGE_CURRENT_CFG, value)
    }

    /// Whether there is any current, as far as one can tell.
    fn current_allowed(&self) -> bool {
        self.read(FAST_CHARGE_CURRENT_CFG) != Ok(0)
    }

    /// Charge it with nothing.
    fn stop_current(&self) -> Result {
        self.write_checked(FAST_CHARGE_CURRENT_CFG, 0)
    }

    /// What is taken from the USB port at most.
    fn input_limit(&self) -> Result<u8> {
        self.read(USBIN_CURRENT_LIMIT_CFG)
    }

    /// Take up to [`charging::WALL_INPUT_UA`] from it.
    fn raise_input_limit(&self) -> Result {
        self.write_checked(USBIN_CURRENT_LIMIT_CFG, WALL_INPUT)
    }

    /// Take from the USB port what the boot loader had it take.
    fn restore_input_limit(&self, before: u8) -> Result {
        self.write_checked(USBIN_CURRENT_LIMIT_CFG, before)
    }

    /// Have the watchdog stop the charging when it is not petted for 24 s.
    /// How it was before.
    fn arm_watchdog(&self) -> Result<Watchdog> {
        let before = Watchdog {
            enable: self.read(WD_CFG)?,
            timeouts: self.read(SNARL_BARK_BITE_WD_CFG)?,
        };
        let timeouts = before.timeouts & !(BARK_WDOG_TIMEOUT_MASK | BITE_WDOG_TIMEOUT_MASK)
            | BITE_WDOG_DISABLE_CHARGING_CFG_BIT
            | BARK_WDOG_TIMEOUT_16S
            | BITE_WDOG_TIMEOUT_8S;
        let armed = self
            .write_checked(SNARL_BARK_BITE_WD_CFG, timeouts)
            .and_then(|()| self.pet_watchdog())
            .and_then(|()| self.write_checked(WD_CFG, before.enable | WDOG_TIMER_EN_BIT));
        if let Err(error) = armed {
            let _ = self.restore_watchdog(before);
            return Err(error);
        }
        Ok(before)
    }

    /// Set the watchdog up as it was before [`arm_watchdog`](Self::arm_watchdog).
    fn restore_watchdog(&self, before: Watchdog) -> Result {
        let enable = self.write_checked(WD_CFG, before.enable);
        self.write_checked(SNARL_BARK_BITE_WD_CFG, before.timeouts)?;
        enable
    }

    /// Tell the watchdog that somebody looks after the battery.
    fn pet_watchdog(&self) -> Result {
        // The bit clears itself.
        self.regmap.write(
            self.base + BARK_BITE_WDOG_PET,
            u32::from(BARK_BITE_WDOG_PET_BIT),
        )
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
        // Unlike Linux: the charger says that it charges with a current of
        // nothing too.
        if self.registers.read(FAST_CHARGE_CURRENT_CFG)? == 0
            && matches!(
                status & BATTERY_CHARGER_STATUS_MASK,
                FAST_CHARGE..=TAPER_CHARGE
            )
        {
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

    /// Whether it has a cable, and is switched off all the same.
    fn disabled(&self) -> Result<bool> {
        let status = self.registers.read(BATTERY_CHARGER_STATUS_1)?;
        Ok(self.usb_online()? && status & BATTERY_CHARGER_STATUS_MASK == DISABLE_CHARGE)
    }

    /// Whether it hangs on a wall charger that may give more than a
    /// computer. Unlike Linux, a source that is not known for one
    /// (`FLOAT_CHARGER_BIT`) does not count, and the charger has to take
    /// less by itself if the source cannot give that much.
    fn on_wall_charger(&self) -> Result<bool> {
        if !self.usb_online()?
            || self.registers.read(APSD_STATUS)? & APSD_DTC_STATUS_DONE_BIT == 0
            || self.registers.read(USBIN_AICL_OPTIONS_CFG)? & USBIN_AICL_EN_BIT == 0
        {
            return Ok(false);
        }
        let kind = self.registers.read(APSD_RESULT_STATUS)? & APSD_RESULT_STATUS_MASK;
        Ok(matches!(kind, DCP_CHARGER_BIT | OCP_CHARGER_BIT))
    }

    /// The voltage it charges to, in µV.
    fn float_voltage(&self) -> Result<i32> {
        let raw = self.registers.read(FLOAT_VOLTAGE_CFG)?;
        Ok(FLOAT_VOLTAGE_MIN_UV + i32::from(raw) * FLOAT_VOLTAGE_STEP_UV)
    }

    /// Say how the boot loader left the charger, which is how it charges.
    fn log_setup(&self, dev: &Device<Core<'_>>) -> Result {
        let read = |register| self.registers.read(register);
        let milliamps = |register| read(register).map(|raw| i32::from(raw) * 25);
        dev_info!(
            dev,
            "as the boot loader set it: charges to {} mV with up to {} mA ({} mA when empty), input limit {} mA\n",
            self.float_voltage()? / 1000,
            milliamps(FAST_CHARGE_CURRENT_CFG)?,
            i32::from(read(PRE_CHARGE_CURRENT_CFG)? & PRE_CHARGE_CURRENT_SETTING_MASK) * 25,
            milliamps(USBIN_CURRENT_LIMIT_CFG)?
        );
        dev_info!(
            dev,
            "enable command {:#04x}, configuration {:#04x}, input command {:#04x}, watchdog {:#04x} {:#04x}, input adaptation {:#04x}\n",
            read(CHARGING_ENABLE_CMD)?,
            read(CHGR_CFG2)?,
            read(USBIN_CMD_IL)?,
            read(WD_CFG)?,
            read(SNARL_BARK_BITE_WD_CFG)?,
            read(USBIN_AICL_OPTIONS_CFG)?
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

/// What the driver keeps while it is bound: charging stops before the
/// supply goes.
struct Smb {
    _charging: charging::Charging,
    _supply: power_supply::Registration,
}

/// `smb_probe`, without the set-up it writes.
fn smb_probe(pdev: &platform::Device<Core<'_>>, model: &'static str) -> Result<Smb> {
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
    let supply =
        power_supply::Registration::register(&format!("{model}-charger"), charger.clone())?;
    Ok(Smb {
        _charging: charging::Charging::start(charger, charging::design(node)),
        _supply: supply,
    })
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
    type Data<'bound> = Smb;
    const OF_ID_TABLE: Option<of::IdTable<&'static str>> = Some(&SMB_MATCH_ID_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        model: Option<&'bound &'static str>,
    ) -> impl PinInit<Smb, Error> + 'bound {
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
