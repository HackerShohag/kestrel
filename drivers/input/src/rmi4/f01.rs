// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2011-2016 Synaptics Incorporated
// Copyright (c) 2011 Unixphere

// Translated from Linux 7.3.5's drivers/input/rmi4/rmi_f01.c
// (GPL-2.0-only), onto kestrel-rfl.

//! F01, device control: what the chip is, how it sleeps, and whether it
//! still has its configuration.
//!
//! Difference from Linux: `syna,doze-holdoff-ms` is divided by 100 for a
//! register that counts in units of 100 ms; Linux multiplies it.

use alloc::format;
use alloc::string::{String, ToString};

use kernel::device::property::FwNode;
use kernel::prelude::*;

use super::driver::FunctionDescriptor;
use super::{Transport, property_u32};

const PRODUCT_ID_LENGTH: usize = 10;
/// From query 0 through 20.
const BASIC_QUERY_LEN: usize = 21;

const QRY1_HAS_LTS: u8 = 1 << 2;
const QRY1_HAS_SENSOR_ID: u8 = 1 << 3;
const QRY1_HAS_ADJ_DOZE: u8 = 1 << 5;
const QRY1_HAS_ADJ_DOZE_HOFF: u8 = 1 << 6;
const QRY1_HAS_QUERY42: u8 = 1 << 7;
const QRY5_YEAR_MASK: u8 = 0x1f;
const QRY6_MONTH_MASK: u8 = 0x0f;
const QRY7_DAY_MASK: u8 = 0x1f;

/// The device has lost its configuration for some reason.
const STATUS_UNCONFIGURED: u8 = 0x80;
const STATUS_BOOTLOADER: u8 = 0x40;
const STATUS_CODE_MASK: u8 = 0x0f;

/// Sleep mode controls power management on the device and affects all
/// functions of the device.
const CTRL0_SLEEP_MODE_MASK: u8 = 0x03;
/// This bit disables whatever sleep mode may be selected by the sleep_mode
/// field and forces the device to run at full power without sleeping.
const CTRL0_NOSLEEP: u8 = 1 << 2;
/// Written by the host as an indicator that the device has been
/// successfully configured.
const CTRL0_CONFIGURED: u8 = 1 << 7;

const NOSLEEP_OFF: u32 = 1;
const NOSLEEP_ON: u32 = 2;

/// What the chip says it is, `struct f01_basic_properties`.
struct Properties {
    manufacturer_id: u8,
    has_lts: bool,
    has_adjustable_doze: bool,
    has_adjustable_doze_holdoff: bool,
    date_of_manufacture: String,
    product_id: String,
    firmware_id: u32,
    package_id: u32,
}

impl Properties {
    /// `rmi_f01_read_properties`.
    fn read(transport: &Transport, query_base: u16) -> Result<Properties> {
        let failed = |what: &'static str| {
            move |error: &Error| dev_err!(transport.dev(), "Failed to read {}: {:?}\n", what, error)
        };
        let mut queries = [0; BASIC_QUERY_LEN];
        transport
            .read_block(query_base, &mut queries)
            .inspect_err(failed("device query registers"))?;
        let product = &queries[11..11 + PRODUCT_ID_LENGTH];
        let length = product.iter().position(|&byte| byte == 0);
        let product = &product[..length.unwrap_or(PRODUCT_ID_LENGTH)];
        let mut properties = Properties {
            manufacturer_id: queries[0],
            has_lts: queries[1] & QRY1_HAS_LTS != 0,
            has_adjustable_doze: queries[1] & QRY1_HAS_ADJ_DOZE != 0,
            has_adjustable_doze_holdoff: queries[1] & QRY1_HAS_ADJ_DOZE_HOFF != 0,
            date_of_manufacture: format!(
                "20{:02}/{:02}/{:02}",
                queries[5] & QRY5_YEAR_MASK,
                queries[6] & QRY6_MONTH_MASK,
                queries[7] & QRY7_DAY_MASK
            ),
            product_id: String::from_utf8_lossy(product).into_owned(),
            firmware_id: 0,
            package_id: 0,
        };

        let mut product_info = query_base + 17;
        let mut query = query_base + BASIC_QUERY_LEN as u16;
        if queries[1] & QRY1_HAS_SENSOR_ID != 0 {
            query += 1;
        }
        if queries[1] & QRY1_HAS_QUERY42 == 0 {
            return Ok(properties);
        }
        let has_ds4_queries = transport
            .read(query)
            .inspect_err(failed("query 42 register"))?
            & 1
            != 0;
        query += 1;
        if !has_ds4_queries {
            return Ok(properties);
        }
        let length = transport
            .read(query)
            .inspect_err(failed("DS4 queries length"))?;
        query += 1;
        if length == 0 {
            return Ok(properties);
        }
        let ds4 = transport.read(query).inspect_err(failed("DS4 queries"))?;
        if ds4 & 1 != 0 {
            let mut info = [0; 8];
            transport
                .read_block(product_info, &mut info)
                .inspect_err(failed("package info"))?;
            properties.package_id = u32::from_le_bytes([info[0], info[1], info[2], info[3]]);
            product_info += 1;
        }
        if ds4 & 2 != 0 {
            let mut info = [0; 3];
            transport
                .read_block(product_info, &mut info)
                .inspect_err(failed("product info"))?;
            properties.firmware_id = u32::from_le_bytes([info[0], info[1], info[2], 0]);
        }
        Ok(properties)
    }
}

/// A register of the chip and what the driver keeps in it.
struct Setting {
    address: u16,
    value: u8,
}

impl Setting {
    /// The one at `address`: written if the device tree gives a value,
    /// read otherwise.
    fn new(transport: &Transport, address: u16, wanted: u8, what: &str) -> Result<Setting> {
        let value = if wanted != 0 {
            transport.write(address, wanted).map(|()| wanted)
        } else {
            transport.read(address)
        }
        .inspect_err(|error| {
            dev_err!(
                transport.dev(),
                "Failed to set up F01 {} register: {:?}\n",
                what,
                error
            );
        })?;
        Ok(Setting { address, value })
    }
}

/// The function, `struct f01_data`.
pub(super) struct F01 {
    data_base: u16,
    properties: Properties,
    /// What a reset makes the chip forget, device control first.
    settings: alloc::vec::Vec<Setting>,
}

impl F01 {
    /// `rmi_f01_probe`.
    pub(super) fn probe(
        transport: &Transport,
        entry: &FunctionDescriptor,
        node: Option<&FwNode>,
        irq_registers: usize,
    ) -> Result<F01> {
        let dev = transport.dev();
        // Set the configured bit and (optionally) other important stuff in
        // the device control register.
        let mut ctrl0 = transport.read(entry.control_base).inspect_err(|error| {
            dev_err!(dev, "Failed to read F01 control: {:?}\n", error);
        })?;
        match property_u32(node, c"syna,nosleep-mode") {
            NOSLEEP_OFF => ctrl0 &= !CTRL0_NOSLEEP,
            NOSLEEP_ON => ctrl0 |= CTRL0_NOSLEEP,
            _ => {}
        }
        // Sleep mode might be set as a hangover from a system crash or
        // reboot without power cycle. If so, clear it so the sensor is
        // certain to function.
        if ctrl0 & CTRL0_SLEEP_MODE_MASK != 0 {
            dev_warn!(dev, "WARNING: Non-zero sleep mode found. Clearing...\n");
            ctrl0 &= !CTRL0_SLEEP_MODE_MASK;
        }
        ctrl0 |= CTRL0_CONFIGURED;
        transport
            .write(entry.control_base, ctrl0)
            .inspect_err(|error| {
                dev_err!(dev, "Failed to write F01 control: {:?}\n", error);
            })?;
        // Dummy read in order to clear irqs.
        transport
            .read(entry.data_base + 1)
            .inspect_err(|_| dev_err!(dev, "Failed to read Interrupt Status.\n"))?;

        let properties = Properties::read(transport, entry.query_base)?;
        dev_info!(
            dev,
            "found RMI device, manufacturer: {}, product: {}, fw id: {}\n",
            if properties.manufacturer_id == 1 {
                "Synaptics"
            } else {
                "unknown"
            },
            properties.product_id,
            properties.firmware_id
        );

        let mut settings = alloc::vec![Setting {
            address: entry.control_base,
            value: ctrl0,
        }];
        // The interrupt enable registers are in between.
        let mut address = entry.control_base + 1 + irq_registers as u16;
        if properties.has_adjustable_doze {
            let interval = (property_u32(node, c"syna,doze-interval-ms") / 10) as u8;
            settings.push(Setting::new(transport, address, interval, "doze interval")?);
            let threshold = property_u32(node, c"syna,wakeup-threshold") as u8;
            settings.push(Setting::new(
                transport,
                address + 1,
                threshold,
                "wakeup threshold",
            )?);
            address += 2;
        }
        if properties.has_lts {
            address += 1;
        }
        if properties.has_adjustable_doze_holdoff {
            let holdoff = (property_u32(node, c"syna,doze-holdoff-ms") / 100) as u8;
            settings.push(Setting::new(transport, address, holdoff, "doze holdoff")?);
        }

        let status = transport.read(entry.data_base).inspect_err(|error| {
            dev_err!(dev, "Failed to read device status: {:?}\n", error);
        })?;
        if status & STATUS_UNCONFIGURED != 0 {
            dev_err!(
                dev,
                "Device was reset during configuration process, status: {:#04x}!\n",
                status & STATUS_CODE_MASK
            );
            return Err(EINVAL);
        }
        Ok(F01 {
            data_base: entry.data_base,
            properties,
            settings,
        })
    }

    /// `rmi_f01_get_product_ID`.
    pub(super) fn product_id(&self) -> &str {
        &self.properties.product_id
    }

    /// The attributes in sysfs, with what they read.
    pub(super) fn attributes(&self) -> [(&'static str, String); 5] {
        let properties = &self.properties;
        let package = properties.package_id;
        [
            ("manufacturer_id", properties.manufacturer_id.to_string()),
            (
                "date_of_manufacture",
                properties.date_of_manufacture.clone(),
            ),
            ("product_id", properties.product_id.clone()),
            ("firmware_id", properties.firmware_id.to_string()),
            (
                "package_id",
                format!("{:04x}.{:04x}", package & 0xffff, package >> 16),
            ),
        ]
    }

    /// `rmi_f01_config`.
    pub(super) fn config(&self, transport: &Transport) -> Result {
        for setting in &self.settings {
            transport.write(setting.address, setting.value)?;
        }
        Ok(())
    }

    /// The chip has something to say about itself, `rmi_f01_attention`:
    /// whether it has reset itself.
    pub(super) fn attention(&self, transport: &Transport) -> Result<bool> {
        let dev = transport.dev();
        let status = transport.read(self.data_base).inspect_err(|error| {
            dev_err!(dev, "Failed to read device status: {:?}.\n", error);
        })?;
        if status & STATUS_BOOTLOADER != 0 {
            dev_warn!(dev, "Device in bootloader mode, please update firmware\n");
        }
        let reset = status & STATUS_UNCONFIGURED != 0;
        if reset {
            dev_warn!(dev, "Device reset detected.\n");
        }
        Ok(reset)
    }
}
