// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2017-18 Linaro Limited

// Translated from Linux 7.3.5's drivers/power/reset/qcom-pon.c (GPL-2.0),
// onto kestrel-rfl.

//! The power-on (PON) peripheral of Qualcomm's PMICs: it powers the
//! phone on and off, and keeps a spare register across a restart, in
//! which the reason for it is left for the boot loader (fastboot,
//! recovery). Its power key and reset input are child nodes with drivers
//! of their own (`pm8941-pwrkey`).
//!
//! Only that register is written here: the other PON registers decide
//! when the PMIC cuts the power.

use alloc::sync::Arc;

use kernel::device::Core;
use kernel::of;
use kernel::platform;
use kernel::prelude::*;
use kernel::regmap::{self, Regmap};

use crate::reboot_mode::{self, RebootMode, RebootModeWrite};

const PON_SOFT_RB_SPARE: u32 = 0x8f;

const GEN1_REASON_SHIFT: u32 = 2;
const GEN2_REASON_SHIFT: u32 = 1;
const NO_REASON_SHIFT: u32 = 0;

/// Bits `h` down to `l`.
const fn genmask(h: u32, l: u32) -> u32 {
    (u32::MAX >> (31 - h)) & (u32::MAX << l)
}

/// Where the reason goes: the spare register's upper bits.
struct PonReason {
    regmap: Regmap,
    baseaddr: u32,
    reason_shift: u32,
}

impl RebootModeWrite for PonReason {
    /// `qcom_pon_reboot_mode_write`.
    fn write(&self, magic: u32) -> Result {
        self.regmap
            .update_bits(
                self.baseaddr + PON_SOFT_RB_SPARE,
                genmask(7, self.reason_shift),
                magic << self.reason_shift,
            )
            .inspect_err(|_| {
                kernel::pr_err!("qcom-pon: update reboot mode bits failed\n");
            })
    }
}

/// A bound PON: its reboot modes, if its generation keeps a reason. Its
/// children are the platform bus's, removed when it is unbound.
pub struct QcomPon {
    reboot_mode: Option<RebootMode>,
}

impl QcomPon {
    /// The reboot modes, if any.
    pub fn reboot_mode(&self) -> Option<&RebootMode> {
        self.reboot_mode.as_ref()
    }
}

/// `qcom_pon_probe`.
fn qcom_pon_probe(pdev: &platform::Device<Core<'_>>, reason_shift: u32) -> Result<QcomPon> {
    let dev = pdev.as_ref();
    let parent = dev.parent().ok_or(ENODEV)?;
    let regmap = regmap::dev_get_regmap(&*parent).ok_or_else(|| {
        dev_err!(dev, "failed to locate regmap\n");
        ENODEV
    })?;
    let node = dev.fwnode().ok_or(ENODEV)?;
    let baseaddr = node.property_read::<u32>(c"reg").required_by(dev)?;

    let reboot_mode = if reason_shift != NO_REASON_SHIFT {
        let reason = Arc::new(PonReason {
            regmap,
            baseaddr,
            reason_shift,
        });
        Some(
            reboot_mode::devm_reboot_mode_register(dev, reason).inspect_err(|_| {
                dev_err!(dev, "can't register reboot mode\n");
            })?,
        )
    } else {
        None
    };
    pdev.populate_children()?;
    Ok(QcomPon { reboot_mode })
}

kernel::of_device_table!(
    QCOM_PON_ID_TABLE,
    u32,
    [
        (of::DeviceId::new(c"qcom,pm8916-pon"), GEN1_REASON_SHIFT),
        (of::DeviceId::new(c"qcom,pm8941-pon"), NO_REASON_SHIFT),
        (of::DeviceId::new(c"qcom,pms405-pon"), GEN1_REASON_SHIFT),
        (of::DeviceId::new(c"qcom,pm8998-pon"), GEN2_REASON_SHIFT),
        (of::DeviceId::new(c"qcom,pmk8350-pon"), GEN2_REASON_SHIFT),
    ]
);

struct QcomPonDriver;

impl platform::Driver for QcomPonDriver {
    type IdInfo = u32;
    type Data<'bound> = QcomPon;
    const OF_ID_TABLE: Option<of::IdTable<u32>> = Some(&QCOM_PON_ID_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        info: Option<&'bound u32>,
    ) -> impl PinInit<QcomPon, Error> + 'bound {
        qcom_pon_probe(pdev, info.copied().unwrap_or(NO_REASON_SHIFT))
    }
}

kernel::module_platform_driver! {
    type: QcomPonDriver,
    name: "qcom-pon",
    authors: ["Linaro Limited"],
    description: "Qualcomm Power On driver",
    license: "GPL v2",
}
