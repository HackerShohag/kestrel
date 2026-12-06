// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2014, The Linux Foundation. All rights reserved.
// Copyright (c) 2022 Linaro. All rights reserved.

// Translated from Linux 7.3.5's drivers/mfd/qcom-spmi-pmic.c and
// include/soc/qcom/qcom-spmi-pmic.h (GPL-2.0), onto kestrel-rfl.

//! Qualcomm's SPMI PMICs: the chip itself, whose functions (power key,
//! real-time clock, GPIOs, regulators) are its device tree node's
//! children and become devices of their own, reaching the chip's
//! registers through its register map.
//!
//! A PMIC answers on one or two slave IDs; only the first holds the
//! revision ID block (type 0x51, then subtype and revision), which the
//! second copies from it.
//!
//! Differences from Linux: the revision of each bound PMIC is kept in a
//! list by device tree node, where Linux keeps it as the device's driver
//! data; [`pmics`] lists them, for the self-test.

use alloc::string::String;
use alloc::vec::Vec;

use kernel::device::property::FwNode;
use kernel::device::{Core, Device, DeviceContext};
use kernel::of;
use kernel::prelude::*;
use kernel::regmap::Regmap;
use kernel::spmi;
use kernel::sync::Mutex;

const PMIC_REV2: u32 = 0x101;
const PMIC_REV3: u32 = 0x102;
const PMIC_REV4: u32 = 0x103;
const PMIC_TYPE: u32 = 0x104;
const PMIC_SUBTYPE: u32 = 0x105;
const PMIC_FAB_ID: u32 = 0x1f2;

const PMIC_TYPE_VALUE: u32 = 0x51;
const PMIC_REV4_V2: u32 = 0x02;

// The PMICs' subtypes, include/soc/qcom/qcom-spmi-pmic.h.
pub const COMMON_SUBTYPE: u32 = 0x00;
pub const PM8941_SUBTYPE: u32 = 0x01;
pub const PM8841_SUBTYPE: u32 = 0x02;
pub const PM8019_SUBTYPE: u32 = 0x03;
pub const PM8226_SUBTYPE: u32 = 0x04;
pub const PM8110_SUBTYPE: u32 = 0x05;
pub const PMA8084_SUBTYPE: u32 = 0x06;
pub const PMI8962_SUBTYPE: u32 = 0x07;
pub const PMD9635_SUBTYPE: u32 = 0x08;
pub const PM8994_SUBTYPE: u32 = 0x09;
pub const PMI8994_SUBTYPE: u32 = 0x0a;
pub const PM8916_SUBTYPE: u32 = 0x0b;
pub const PM8004_SUBTYPE: u32 = 0x0c;
pub const PM8909_SUBTYPE: u32 = 0x0d;
pub const PM8028_SUBTYPE: u32 = 0x0e;
pub const PM8901_SUBTYPE: u32 = 0x0f;
pub const PM8950_SUBTYPE: u32 = 0x10;
pub const PMI8950_SUBTYPE: u32 = 0x11;
pub const PMK8001_SUBTYPE: u32 = 0x12;
pub const PMI8996_SUBTYPE: u32 = 0x13;
pub const PM8998_SUBTYPE: u32 = 0x14;
pub const PMI8998_SUBTYPE: u32 = 0x15;
pub const PM8005_SUBTYPE: u32 = 0x18;
pub const PM8937_SUBTYPE: u32 = 0x19;
pub const PM660L_SUBTYPE: u32 = 0x1a;
pub const PM660_SUBTYPE: u32 = 0x1b;
pub const PM8150_SUBTYPE: u32 = 0x1e;
pub const PM8150L_SUBTYPE: u32 = 0x1f;
pub const PM8150B_SUBTYPE: u32 = 0x20;
pub const PMK8002_SUBTYPE: u32 = 0x21;
pub const PM8009_SUBTYPE: u32 = 0x24;
pub const PMI632_SUBTYPE: u32 = 0x25;
pub const PM8150C_SUBTYPE: u32 = 0x26;
pub const PM6150_SUBTYPE: u32 = 0x28;
pub const SMB2351_SUBTYPE: u32 = 0x29;
pub const PM8008_SUBTYPE: u32 = 0x2c;
pub const PM6125_SUBTYPE: u32 = 0x2d;
pub const PM7250B_SUBTYPE: u32 = 0x2e;
pub const PMK8350_SUBTYPE: u32 = 0x2f;
pub const PMR735B_SUBTYPE: u32 = 0x34;
pub const PM6350_SUBTYPE: u32 = 0x36;
pub const PM4125_SUBTYPE: u32 = 0x37;
pub const PM8010_SUBTYPE: u32 = 0x41;
pub const PM8550VS_SUBTYPE: u32 = 0x45;
pub const PM8550VE_SUBTYPE: u32 = 0x46;
pub const PMR735D_SUBTYPE: u32 = 0x48;
pub const PM8550_SUBTYPE: u32 = 0x49;
pub const PMK8550_SUBTYPE: u32 = 0x4a;
pub const PMM8650AU_SUBTYPE: u32 = 0x4e;
pub const PMM8650AU_PSAIL_SUBTYPE: u32 = 0x4f;
pub const PM8750B_SUBTYPE: u32 = 0x56;
pub const PMD8028_SUBTYPE: u32 = 0x57;
pub const PMK8850_SUBTYPE: u32 = 0x5c;
pub const PMH0101_SUBTYPE: u32 = 0x5d;
pub const SMB2370_SUBTYPE: u32 = 0x5f;
pub const PMH0104_SUBTYPE: u32 = 0x60;
pub const PMH0110_SUBTYPE: u32 = 0x61;
pub const PMCX0102_SUBTYPE: u32 = 0x62;

pub const PMI8998_FAB_ID_SMIC: u32 = 0x11;
pub const PMI8998_FAB_ID_GF: u32 = 0x30;

pub const PM660_FAB_ID_GF: u32 = 0x0;
pub const PM660_FAB_ID_TSMC: u32 = 0x2;
pub const PM660_FAB_ID_MX: u32 = 0x3;

/// A PMIC's revision, `struct qcom_spmi_pmic`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QcomSpmiPmic {
    pub r#type: u32,
    pub subtype: u32,
    pub major: u32,
    pub minor: u32,
    pub rev2: u32,
    pub fab_id: u32,
    /// The compatible its node matched.
    pub name: &'static str,
}

/// The revision of each bound PMIC, by its node's path.
static PMIC_SPMI_REVID: Mutex<Vec<(String, QcomSpmiPmic)>> = Mutex::__new(Vec::new());

/// The bound PMICs and their revisions.
pub fn pmics() -> Vec<(String, QcomSpmiPmic)> {
    PMIC_SPMI_REVID.lock().clone()
}

// The number of slave IDs each PMIC answers on, and its name.
kernel::of_device_table!(
    PMIC_SPMI_ID_TABLE,
    (u32, &'static str),
    [
        (of::DeviceId::new(c"qcom,pm660"), (2, "qcom,pm660")),
        (of::DeviceId::new(c"qcom,pm660l"), (2, "qcom,pm660l")),
        (of::DeviceId::new(c"qcom,pm8004"), (2, "qcom,pm8004")),
        (of::DeviceId::new(c"qcom,pm8005"), (2, "qcom,pm8005")),
        (of::DeviceId::new(c"qcom,pm8019"), (2, "qcom,pm8019")),
        (of::DeviceId::new(c"qcom,pm8028"), (2, "qcom,pm8028")),
        (of::DeviceId::new(c"qcom,pm8110"), (2, "qcom,pm8110")),
        (of::DeviceId::new(c"qcom,pm8150"), (2, "qcom,pm8150")),
        (of::DeviceId::new(c"qcom,pm8150b"), (2, "qcom,pm8150b")),
        (of::DeviceId::new(c"qcom,pm8150c"), (2, "qcom,pm8150c")),
        (of::DeviceId::new(c"qcom,pm8150l"), (2, "qcom,pm8150l")),
        (of::DeviceId::new(c"qcom,pm8226"), (2, "qcom,pm8226")),
        (of::DeviceId::new(c"qcom,pm8841"), (2, "qcom,pm8841")),
        (of::DeviceId::new(c"qcom,pm8901"), (2, "qcom,pm8901")),
        (of::DeviceId::new(c"qcom,pm8909"), (2, "qcom,pm8909")),
        (of::DeviceId::new(c"qcom,pm8916"), (2, "qcom,pm8916")),
        (of::DeviceId::new(c"qcom,pm8937"), (2, "qcom,pm8937")),
        (of::DeviceId::new(c"qcom,pm8941"), (2, "qcom,pm8941")),
        (of::DeviceId::new(c"qcom,pm8950"), (2, "qcom,pm8950")),
        (of::DeviceId::new(c"qcom,pm8994"), (2, "qcom,pm8994")),
        (of::DeviceId::new(c"qcom,pm8998"), (2, "qcom,pm8998")),
        (of::DeviceId::new(c"qcom,pma8084"), (2, "qcom,pma8084")),
        (of::DeviceId::new(c"qcom,pmd9635"), (2, "qcom,pmd9635")),
        (of::DeviceId::new(c"qcom,pmi8950"), (2, "qcom,pmi8950")),
        (of::DeviceId::new(c"qcom,pmi8962"), (2, "qcom,pmi8962")),
        (of::DeviceId::new(c"qcom,pmi8994"), (2, "qcom,pmi8994")),
        (of::DeviceId::new(c"qcom,pmi8998"), (2, "qcom,pmi8998")),
        (of::DeviceId::new(c"qcom,pmk8002"), (2, "qcom,pmk8002")),
        (of::DeviceId::new(c"qcom,pmp8074"), (2, "qcom,pmp8074")),
        (of::DeviceId::new(c"qcom,smb2351"), (2, "qcom,smb2351")),
        (of::DeviceId::new(c"qcom,spmi-pmic"), (1, "qcom,spmi-pmic")),
    ]
);

/// The node of the PMIC's first slave ID, `qcom_pmic_get_base_usid`: a
/// PMIC can be represented by several SPMI devices, but only the base one
/// holds the revision. Only PMICs with one or two slave IDs are
/// supported.
fn qcom_pmic_get_base_usid(node: &FwNode, usid: u32, num_usids: u32) -> Result<FwNode> {
    // Quick return if the function device is already in the base USID.
    // This will always be hit for PMICs with only 1 USID.
    if usid.is_multiple_of(num_usids) {
        return Ok(node.clone());
    }
    // Walk through the list of PMICs until we find the sibling USID: for
    // a PMIC with 2 USIDs whose function device is under USID 3, the
    // device for USID 2.
    let spmi_bus = node.parent().ok_or(ENODATA)?;
    for child in spmi_bus.children() {
        let pmic_addr = child.node().cells("reg").next().ok_or(EINVAL)?;
        if pmic_addr == usid - (num_usids - 1) {
            return Ok((*child).clone());
        }
    }
    Err(ENODATA)
}

/// Copy the revision from the base device if it has probed and is still
/// bound to its driver, `pmic_spmi_get_base_revid`.
fn pmic_spmi_get_base_revid(node: &FwNode, usid: u32, num_usids: u32) -> Result<QcomSpmiPmic> {
    let base = qcom_pmic_get_base_usid(node, usid, num_usids)?;
    PMIC_SPMI_REVID
        .lock()
        .iter()
        .find(|(path, _)| path == base.path())
        .map(|(_, pmic)| *pmic)
        .ok_or(EPROBE_DEFER)
}

/// `pmic_spmi_load_revid`.
fn pmic_spmi_load_revid(map: &Regmap, dev: &Device, name: &'static str) -> Result<QcomSpmiPmic> {
    let mut pmic = QcomSpmiPmic {
        r#type: map.read(PMIC_TYPE)?,
        ..QcomSpmiPmic::default()
    };
    if pmic.r#type != PMIC_TYPE_VALUE {
        return Ok(pmic);
    }
    pmic.subtype = map.read(PMIC_SUBTYPE)?;
    pmic.name = name;
    pmic.rev2 = map.read(PMIC_REV2)?;
    pmic.minor = map.read(PMIC_REV3)?;
    pmic.major = map.read(PMIC_REV4)?;
    if pmic.subtype == PMI8998_SUBTYPE || pmic.subtype == PM660_SUBTYPE {
        pmic.fab_id = map.read(PMIC_FAB_ID)?;
    }
    // In early versions of PM8941 and PM8226, the major revision number
    // started incrementing from 0 (eg 0 = v1.0, 1 = v2.0). Increment the
    // major revision number here if the chip is an early version of
    // PM8941 or PM8226.
    if (pmic.subtype == PM8941_SUBTYPE || pmic.subtype == PM8226_SUBTYPE)
        && pmic.major < PMIC_REV4_V2
    {
        pmic.major += 1;
    }
    if pmic.subtype == PM8110_SUBTYPE {
        pmic.minor = pmic.rev2;
    }
    dev_dbg!(
        dev,
        "{:x}: {} v{}.{}\n",
        pmic.subtype,
        pmic.name,
        pmic.major,
        pmic.minor
    );
    Ok(pmic)
}

/// The revision of the PMIC whose function `dev` is, `qcom_pmic_get`.
/// `EINVAL` if `dev` is not a PMIC's function, `ENODEV` if the PMIC is
/// not bound.
pub fn qcom_pmic_get<Ctx: DeviceContext>(dev: &Device<Ctx>) -> Result<QcomSpmiPmic> {
    // Make sure the device is actually a child of a PMIC.
    let parent = dev.parent().ok_or(EINVAL)?;
    let node = parent.fwnode().ok_or(EINVAL)?;
    if of::match_node(&PMIC_SPMI_ID_TABLE, node).is_none() {
        return Err(EINVAL);
    }
    PMIC_SPMI_REVID
        .lock()
        .iter()
        .find(|(path, _)| path == node.path())
        .map(|(_, pmic)| *pmic)
        .ok_or(ENODEV)
}

/// A bound PMIC: its revision is listed until it is unbound
/// (`pmic_spmi_remove`).
pub struct PmicSpmi {
    node: String,
}

impl Drop for PmicSpmi {
    fn drop(&mut self) {
        PMIC_SPMI_REVID
            .lock()
            .retain(|(path, _)| *path != self.node);
    }
}

/// `pmic_spmi_probe`.
fn pmic_spmi_probe(
    sdev: &spmi::Device<Core<'_>>,
    info: Option<&(u32, &'static str)>,
) -> Result<PmicSpmi> {
    let &(num_usids, name) = info.ok_or(EINVAL)?;
    let dev = sdev.as_ref();
    let node = dev.fwnode().ok_or(ENODEV)?;
    let regmap = spmi::regmap_init_ext(sdev);
    let usid = u32::from(sdev.usid());
    // Only the first slave id for a PMIC contains this information.
    let pmic = if usid.is_multiple_of(num_usids) {
        pmic_spmi_load_revid(&regmap, dev, name)?
    } else {
        pmic_spmi_get_base_revid(node, usid, num_usids)?
    };
    let path = String::from(node.path());
    PMIC_SPMI_REVID.lock().push((path.clone(), pmic));
    let bound = PmicSpmi { node: path };
    regmap.register(dev);
    sdev.populate_children()?;
    Ok(bound)
}

struct PmicSpmiDriver;

impl spmi::Driver for PmicSpmiDriver {
    type IdInfo = (u32, &'static str);
    type Data<'bound> = PmicSpmi;
    const OF_ID_TABLE: Option<of::IdTable<Self::IdInfo>> = Some(&PMIC_SPMI_ID_TABLE);

    fn probe<'bound>(
        sdev: &'bound spmi::Device<Core<'_>>,
        info: Option<&'bound Self::IdInfo>,
    ) -> impl PinInit<PmicSpmi, Error> + 'bound {
        pmic_spmi_probe(sdev, info)
    }
}

kernel::module_spmi_driver! {
    type: PmicSpmiDriver,
    name: "pmic-spmi",
    authors: ["Josh Cartwright <joshc@codeaurora.org>", "Stanimir Varbanov <svarbanov@mm-sol.com>"],
    description: "Qualcomm SPMI PMIC driver",
    license: "GPL v2",
}
