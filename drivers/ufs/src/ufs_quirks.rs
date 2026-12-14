// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2014-2016, The Linux Foundation. All rights reserved.

// Translated in part from Linux 7.3.5's include/ufs/ufs_quirks.h, and
// the device table (ufs_fixups) and ufshcd_fixup_dev_quirks of
// drivers/ufs/core/ufshcd.c, which are GPL-2.0-only and
// GPL-2.0-or-later.

//! Devices that need the link set up their way, by manufacturer
//! (Linux's `ufs_quirks.h`).
//!
//! Only the entries for every model of a manufacturer are kept: Kestrel
//! does not read the product name, which the entries for single models
//! match on.

/// The manufacturer IDs (`wManufacturerID`) the tables name.
pub const UFS_VENDOR_MICRON: u16 = 0x12c;
pub const UFS_VENDOR_SAMSUNG: u16 = 0x1ce;
pub const UFS_VENDOR_SKHYNIX: u16 = 0x1ad;
pub const UFS_VENDOR_TOSHIBA: u16 = 0x198;
pub const UFS_VENDOR_WDC: u16 = 0x145;

/// The device answers DL data frames with NACs back to back (error
/// handling; Kestrel's does not look at it).
pub const UFS_DEVICE_QUIRK_RECOVERY_FROM_DL_NAC_ERRORS: u32 = 1 << 2;
/// The device needs PA_TACTIVATE at 1 ms.
pub const UFS_DEVICE_QUIRK_PA_TACTIVATE: u32 = 1 << 4;
/// The device needs a delay before low power mode (Kestrel enters none).
pub const UFS_DEVICE_QUIRK_DELAY_BEFORE_LPM: u32 = 1 << 6;
/// The host's PA_TACTIVATE must be lower than the device's.
pub const UFS_DEVICE_QUIRK_HOST_PA_TACTIVATE: u32 = 1 << 7;
/// The host needs a longer PA_SaveConfigTime.
pub const UFS_DEVICE_QUIRK_HOST_PA_SAVECONFIGTIME: u32 = 1 << 8;
/// The device needs PA_HIBERN8TIME 100 us longer.
pub const UFS_DEVICE_QUIRK_PA_HIBER8TIME: u32 = 1 << 12;

/// One entry of a table: every model of a manufacturer.
pub struct DevQuirk {
    pub wmanufacturerid: u16,
    pub quirk: u32,
}

/// Linux's `ufs_fixups`, its entries for any model.
pub static UFS_FIXUPS: &[DevQuirk] = &[
    DevQuirk {
        wmanufacturerid: UFS_VENDOR_MICRON,
        quirk: UFS_DEVICE_QUIRK_DELAY_BEFORE_LPM,
    },
    DevQuirk {
        wmanufacturerid: UFS_VENDOR_SAMSUNG,
        quirk: UFS_DEVICE_QUIRK_DELAY_BEFORE_LPM
            | UFS_DEVICE_QUIRK_HOST_PA_TACTIVATE
            | UFS_DEVICE_QUIRK_PA_HIBER8TIME
            | UFS_DEVICE_QUIRK_RECOVERY_FROM_DL_NAC_ERRORS,
    },
    DevQuirk {
        wmanufacturerid: UFS_VENDOR_SKHYNIX,
        quirk: UFS_DEVICE_QUIRK_HOST_PA_SAVECONFIGTIME,
    },
    DevQuirk {
        wmanufacturerid: UFS_VENDOR_TOSHIBA,
        quirk: UFS_DEVICE_QUIRK_DELAY_BEFORE_LPM,
    },
];

/// Linux's `ufshcd_fixup_dev_quirks`: the quirks `table` gives the
/// device of `manufacturer`.
pub fn fixup_dev_quirks(table: &[DevQuirk], manufacturer: u16) -> u32 {
    table
        .iter()
        .filter(|entry| entry.wmanufacturerid == manufacturer)
        .fold(0, |quirks, entry| quirks | entry.quirk)
}
