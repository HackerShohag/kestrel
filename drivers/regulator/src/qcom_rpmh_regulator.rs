// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2018-2021, The Linux Foundation. All rights reserved.
// Copyright (c) Qualcomm Technologies, Inc. and/or its subsidiaries.

// Translated from Linux 7.3.5's drivers/regulator/qcom-rpmh-regulator.c
// (GPL-2.0), onto kestrel-rfl.

//! The regulators of the PMICs that RPMh runs: the processor votes for a
//! regulator's state (on, voltage, mode) and RPMh sets the PMIC to what
//! all its subsystems voted for.
//!
//! A VRM regulator (LDO, SMPS, BOB) takes votes on its enable state,
//! voltage and mode; an XOB one (a load switch) only on its enable state.
//! Each regulator's RPMh address comes from Command DB by its resource
//! name (`ldoa2`, `smpc3`). As in Linux, a voltage set before the
//! regulator was first switched is only cached, and sent with the first
//! enable or disable vote.
//!
//! Only the SDM845's PMICs (PM8998, PMI8998 and PM8005) are translated.

use alloc::format;
use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::device::property::FwNode;
use kernel::device::{Core, Device};
use kernel::prelude::*;
use kernel::regulator::driver::{
    self, LinearRange, REGULATOR_MODE_FAST, REGULATOR_MODE_IDLE, REGULATOR_MODE_INVALID,
    REGULATOR_MODE_NORMAL, REGULATOR_MODE_STANDBY, Registration, RegulatorConfig, RegulatorDesc,
    RegulatorOps, regulator_linear_range,
};
use kernel::sync::Mutex;
use kernel::{of, platform};
use kestrel_qcom_soc::rpmh_rsc::{RpmhState, TcsCmd};
use kestrel_qcom_soc::{cmd_db, rpmh};

const RPMH_REGULATOR_REG_VRM_VOLTAGE: u32 = 0x0;
const RPMH_REGULATOR_VOLTAGE_MASK: u32 = 0x1fff;

const RPMH_REGULATOR_REG_ENABLE: u32 = 0x4;
const RPMH_REGULATOR_ENABLE_MASK: u32 = 1;

const RPMH_REGULATOR_REG_VRM_MODE: u32 = 0x8;
const RPMH_REGULATOR_MODE_MASK: u32 = 0x7;

const PMIC4_LDO_MODE_RETENTION: u32 = 4;
const PMIC4_LDO_MODE_LPM: u32 = 5;
const PMIC4_LDO_MODE_HPM: u32 = 7;

const PMIC4_SMPS_MODE_RETENTION: u32 = 4;
const PMIC4_SMPS_MODE_PFM: u32 = 5;
const PMIC4_SMPS_MODE_AUTO: u32 = 6;
const PMIC4_SMPS_MODE_PWM: u32 = 7;

const PMIC4_BOB_MODE_PASS: u32 = 0;
const PMIC4_BOB_MODE_PFM: u32 = 1;
const PMIC4_BOB_MODE_AUTO: u32 = 2;
const PMIC4_BOB_MODE_PWM: u32 = 3;

// include/dt-bindings/regulator/qcom,rpmh-regulator.h
const RPMH_REGULATOR_MODE_RET: u32 = 0;
const RPMH_REGULATOR_MODE_LPM: u32 = 1;
const RPMH_REGULATOR_MODE_AUTO: u32 = 2;
const RPMH_REGULATOR_MODE_HPM: u32 = 3;

const PMIC_ID_LEN: usize = 4;

/// The RPMh accelerator that manages a regulator.
#[derive(Clone, Copy, PartialEq, Eq)]
enum RpmhRegulatorType {
    /// Votes on enable state, voltage and mode of LDO, SMPS and BOB
    /// regulators.
    Vrm,
    /// Votes on the enable state only.
    Xob,
}

/// The kind of regulator, which names its resource.
#[derive(Clone, Copy)]
enum RegulatorHwType {
    Smps,
    Ldo,
    Bob,
    Vs,
}

impl RegulatorHwType {
    /// The resource name: `S1_E0` style for PMICs whose id has `_E` in
    /// it, `smpa1` style for the others (Linux's `vreg_rsc_name_lookup`).
    fn rsc_name(self, pmic_id: &str, index: u32) -> alloc::string::String {
        let id: &str = pmic_id.get(..PMIC_ID_LEN).unwrap_or(pmic_id);
        if id.len() > 1 && id.contains("_E") {
            let prefix = match self {
                RegulatorHwType::Smps => "S",
                RegulatorHwType::Ldo => "L",
                RegulatorHwType::Bob => "B",
                RegulatorHwType::Vs => "VS",
            };
            format!("{prefix}{index}{pmic_id}")
        } else {
            let prefix = match self {
                RegulatorHwType::Smps => "smp",
                RegulatorHwType::Ldo => "ldo",
                RegulatorHwType::Bob => "bob",
                RegulatorHwType::Vs => "vs",
            };
            format!("{prefix}{pmic_id}{index}")
        }
    }
}

/// Which operations a kind of regulator has (Linux's four `regulator_ops`
/// tables).
#[derive(Clone, Copy, PartialEq, Eq)]
enum OpsKind {
    Vrm,
    VrmDrms,
    VrmBypass,
    Xob,
}

/// A PMIC mode for each framework mode, indexed by `REGULATOR_MODE_*`
/// (up to `REGULATOR_MODE_STANDBY`); `None` where the hardware has none.
type PmicModeMap = [Option<u32>; REGULATOR_MODE_STANDBY as usize + 1];

/// The hardware of a kind of PMIC regulator, Linux's
/// `struct rpmh_vreg_hw_data`.
pub struct RpmhVregHwData {
    regulator_type: RpmhRegulatorType,
    ops: OpsKind,
    voltage_ranges: &'static [LinearRange],
    n_voltages: u32,
    /// The load from which an LDO needs high power mode.
    hpm_min_load_ua: i32,
    pmic_bypass_mode: u32,
    pmic_mode_map: PmicModeMap,
    of_map_mode: Option<fn(u32) -> u32>,
}

const fn mode_map(
    fast: Option<u32>,
    normal: Option<u32>,
    idle: Option<u32>,
    standby: Option<u32>,
) -> PmicModeMap {
    let mut map = [None; REGULATOR_MODE_STANDBY as usize + 1];
    map[REGULATOR_MODE_FAST as usize] = fast;
    map[REGULATOR_MODE_NORMAL as usize] = normal;
    map[REGULATOR_MODE_IDLE as usize] = idle;
    map[REGULATOR_MODE_STANDBY as usize] = standby;
    map
}

const PMIC_MODE_MAP_PMIC4_LDO: PmicModeMap = mode_map(
    None,
    Some(PMIC4_LDO_MODE_HPM),
    Some(PMIC4_LDO_MODE_LPM),
    Some(PMIC4_LDO_MODE_RETENTION),
);

const PMIC_MODE_MAP_PMIC4_SMPS: PmicModeMap = mode_map(
    Some(PMIC4_SMPS_MODE_PWM),
    Some(PMIC4_SMPS_MODE_AUTO),
    Some(PMIC4_SMPS_MODE_PFM),
    Some(PMIC4_SMPS_MODE_RETENTION),
);

const PMIC_MODE_MAP_PMIC4_BOB: PmicModeMap = mode_map(
    Some(PMIC4_BOB_MODE_PWM),
    Some(PMIC4_BOB_MODE_AUTO),
    Some(PMIC4_BOB_MODE_PFM),
    None,
);

fn rpmh_regulator_pmic4_ldo_of_map_mode(rpmh_mode: u32) -> u32 {
    match rpmh_mode {
        RPMH_REGULATOR_MODE_HPM => REGULATOR_MODE_NORMAL,
        RPMH_REGULATOR_MODE_LPM => REGULATOR_MODE_IDLE,
        RPMH_REGULATOR_MODE_RET => REGULATOR_MODE_STANDBY,
        _ => REGULATOR_MODE_INVALID,
    }
}

fn rpmh_regulator_pmic4_smps_of_map_mode(rpmh_mode: u32) -> u32 {
    match rpmh_mode {
        RPMH_REGULATOR_MODE_HPM => REGULATOR_MODE_FAST,
        RPMH_REGULATOR_MODE_AUTO => REGULATOR_MODE_NORMAL,
        RPMH_REGULATOR_MODE_LPM => REGULATOR_MODE_IDLE,
        RPMH_REGULATOR_MODE_RET => REGULATOR_MODE_STANDBY,
        _ => REGULATOR_MODE_INVALID,
    }
}

fn rpmh_regulator_pmic4_bob_of_map_mode(rpmh_mode: u32) -> u32 {
    match rpmh_mode {
        RPMH_REGULATOR_MODE_HPM => REGULATOR_MODE_FAST,
        RPMH_REGULATOR_MODE_AUTO => REGULATOR_MODE_NORMAL,
        RPMH_REGULATOR_MODE_LPM => REGULATOR_MODE_IDLE,
        _ => REGULATOR_MODE_INVALID,
    }
}

const fn vrm(
    ops: OpsKind,
    voltage_ranges: &'static [LinearRange],
    n_voltages: u32,
    pmic_mode_map: PmicModeMap,
    of_map_mode: fn(u32) -> u32,
) -> RpmhVregHwData {
    RpmhVregHwData {
        regulator_type: RpmhRegulatorType::Vrm,
        ops,
        voltage_ranges,
        n_voltages,
        hpm_min_load_ua: 0,
        pmic_bypass_mode: 0,
        pmic_mode_map,
        of_map_mode: Some(of_map_mode),
    }
}

static PMIC4_PLDO: RpmhVregHwData = RpmhVregHwData {
    hpm_min_load_ua: 10000,
    ..vrm(
        OpsKind::VrmDrms,
        &[regulator_linear_range(1664000, 0, 255, 8000)],
        256,
        PMIC_MODE_MAP_PMIC4_LDO,
        rpmh_regulator_pmic4_ldo_of_map_mode,
    )
};

static PMIC4_PLDO_LV: RpmhVregHwData = RpmhVregHwData {
    hpm_min_load_ua: 10000,
    ..vrm(
        OpsKind::VrmDrms,
        &[regulator_linear_range(1256000, 0, 127, 8000)],
        128,
        PMIC_MODE_MAP_PMIC4_LDO,
        rpmh_regulator_pmic4_ldo_of_map_mode,
    )
};

static PMIC4_NLDO: RpmhVregHwData = RpmhVregHwData {
    hpm_min_load_ua: 30000,
    ..vrm(
        OpsKind::VrmDrms,
        &[regulator_linear_range(312000, 0, 127, 8000)],
        128,
        PMIC_MODE_MAP_PMIC4_LDO,
        rpmh_regulator_pmic4_ldo_of_map_mode,
    )
};

static PMIC4_HFSMPS3: RpmhVregHwData = vrm(
    OpsKind::Vrm,
    &[regulator_linear_range(320000, 0, 215, 8000)],
    216,
    PMIC_MODE_MAP_PMIC4_SMPS,
    rpmh_regulator_pmic4_smps_of_map_mode,
);

static PMIC4_FTSMPS426: RpmhVregHwData = vrm(
    OpsKind::Vrm,
    &[regulator_linear_range(320000, 0, 258, 4000)],
    259,
    PMIC_MODE_MAP_PMIC4_SMPS,
    rpmh_regulator_pmic4_smps_of_map_mode,
);

static PMIC4_BOB: RpmhVregHwData = RpmhVregHwData {
    pmic_bypass_mode: PMIC4_BOB_MODE_PASS,
    ..vrm(
        OpsKind::VrmBypass,
        &[regulator_linear_range(1824000, 0, 83, 32000)],
        84,
        PMIC_MODE_MAP_PMIC4_BOB,
        rpmh_regulator_pmic4_bob_of_map_mode,
    )
};

/// LVS hardware does not support voltage or mode configuration.
static PMIC4_LVS: RpmhVregHwData = RpmhVregHwData {
    regulator_type: RpmhRegulatorType::Xob,
    ops: OpsKind::Xob,
    voltage_ranges: &[],
    n_voltages: 0,
    hpm_min_load_ua: 0,
    pmic_bypass_mode: 0,
    pmic_mode_map: [None; REGULATOR_MODE_STANDBY as usize + 1],
    of_map_mode: None,
};

/// One regulator of a PMIC, Linux's `struct rpmh_vreg_init_data`: its
/// node name, kind, number on the PMIC, hardware and supply.
pub struct RpmhVregInitData {
    name: &'static str,
    vreg_hw_type: RegulatorHwType,
    index: u32,
    hw_data: &'static RpmhVregHwData,
    supply_name: &'static str,
}

const fn rpmh_vreg(
    name: &'static str,
    vreg_hw_type: RegulatorHwType,
    index: u32,
    hw_data: &'static RpmhVregHwData,
    supply_name: &'static str,
) -> RpmhVregInitData {
    RpmhVregInitData {
        name,
        vreg_hw_type,
        index,
        hw_data,
        supply_name,
    }
}

use RegulatorHwType::{Bob as BOB, Ldo as LDO, Smps as SMPS, Vs as VS};

static PM8998_VREG_DATA: [RpmhVregInitData; 43] = [
    rpmh_vreg("smps1", SMPS, 1, &PMIC4_FTSMPS426, "vdd-s1"),
    rpmh_vreg("smps2", SMPS, 2, &PMIC4_FTSMPS426, "vdd-s2"),
    rpmh_vreg("smps3", SMPS, 3, &PMIC4_HFSMPS3, "vdd-s3"),
    rpmh_vreg("smps4", SMPS, 4, &PMIC4_HFSMPS3, "vdd-s4"),
    rpmh_vreg("smps5", SMPS, 5, &PMIC4_HFSMPS3, "vdd-s5"),
    rpmh_vreg("smps6", SMPS, 6, &PMIC4_FTSMPS426, "vdd-s6"),
    rpmh_vreg("smps7", SMPS, 7, &PMIC4_FTSMPS426, "vdd-s7"),
    rpmh_vreg("smps8", SMPS, 8, &PMIC4_FTSMPS426, "vdd-s8"),
    rpmh_vreg("smps9", SMPS, 9, &PMIC4_FTSMPS426, "vdd-s9"),
    rpmh_vreg("smps10", SMPS, 10, &PMIC4_FTSMPS426, "vdd-s10"),
    rpmh_vreg("smps11", SMPS, 11, &PMIC4_FTSMPS426, "vdd-s11"),
    rpmh_vreg("smps12", SMPS, 12, &PMIC4_FTSMPS426, "vdd-s12"),
    rpmh_vreg("smps13", SMPS, 13, &PMIC4_FTSMPS426, "vdd-s13"),
    rpmh_vreg("ldo1", LDO, 1, &PMIC4_NLDO, "vdd-l1-l27"),
    rpmh_vreg("ldo2", LDO, 2, &PMIC4_NLDO, "vdd-l2-l8-l17"),
    rpmh_vreg("ldo3", LDO, 3, &PMIC4_NLDO, "vdd-l3-l11"),
    rpmh_vreg("ldo4", LDO, 4, &PMIC4_NLDO, "vdd-l4-l5"),
    rpmh_vreg("ldo5", LDO, 5, &PMIC4_NLDO, "vdd-l4-l5"),
    rpmh_vreg("ldo6", LDO, 6, &PMIC4_PLDO, "vdd-l6"),
    rpmh_vreg("ldo7", LDO, 7, &PMIC4_PLDO_LV, "vdd-l7-l12-l14-l15"),
    rpmh_vreg("ldo8", LDO, 8, &PMIC4_NLDO, "vdd-l2-l8-l17"),
    rpmh_vreg("ldo9", LDO, 9, &PMIC4_PLDO, "vdd-l9"),
    rpmh_vreg("ldo10", LDO, 10, &PMIC4_PLDO, "vdd-l10-l23-l25"),
    rpmh_vreg("ldo11", LDO, 11, &PMIC4_NLDO, "vdd-l3-l11"),
    rpmh_vreg("ldo12", LDO, 12, &PMIC4_PLDO_LV, "vdd-l7-l12-l14-l15"),
    rpmh_vreg("ldo13", LDO, 13, &PMIC4_PLDO, "vdd-l13-l19-l21"),
    rpmh_vreg("ldo14", LDO, 14, &PMIC4_PLDO_LV, "vdd-l7-l12-l14-l15"),
    rpmh_vreg("ldo15", LDO, 15, &PMIC4_PLDO_LV, "vdd-l7-l12-l14-l15"),
    rpmh_vreg("ldo16", LDO, 16, &PMIC4_PLDO, "vdd-l16-l28"),
    rpmh_vreg("ldo17", LDO, 17, &PMIC4_NLDO, "vdd-l2-l8-l17"),
    rpmh_vreg("ldo18", LDO, 18, &PMIC4_PLDO, "vdd-l18-l22"),
    rpmh_vreg("ldo19", LDO, 19, &PMIC4_PLDO, "vdd-l13-l19-l21"),
    rpmh_vreg("ldo20", LDO, 20, &PMIC4_PLDO, "vdd-l20-l24"),
    rpmh_vreg("ldo21", LDO, 21, &PMIC4_PLDO, "vdd-l13-l19-l21"),
    rpmh_vreg("ldo22", LDO, 22, &PMIC4_PLDO, "vdd-l18-l22"),
    rpmh_vreg("ldo23", LDO, 23, &PMIC4_PLDO, "vdd-l10-l23-l25"),
    rpmh_vreg("ldo24", LDO, 24, &PMIC4_PLDO, "vdd-l20-l24"),
    rpmh_vreg("ldo25", LDO, 25, &PMIC4_PLDO, "vdd-l10-l23-l25"),
    rpmh_vreg("ldo26", LDO, 26, &PMIC4_NLDO, "vdd-l26"),
    rpmh_vreg("ldo27", LDO, 27, &PMIC4_NLDO, "vdd-l1-l27"),
    rpmh_vreg("ldo28", LDO, 28, &PMIC4_PLDO, "vdd-l16-l28"),
    rpmh_vreg("lvs1", VS, 1, &PMIC4_LVS, "vin-lvs-1-2"),
    rpmh_vreg("lvs2", VS, 2, &PMIC4_LVS, "vin-lvs-1-2"),
];

static PMI8998_VREG_DATA: [RpmhVregInitData; 1] = [rpmh_vreg("bob", BOB, 1, &PMIC4_BOB, "vdd-bob")];

static PM8005_VREG_DATA: [RpmhVregInitData; 4] = [
    rpmh_vreg("smps1", SMPS, 1, &PMIC4_FTSMPS426, "vdd-s1"),
    rpmh_vreg("smps2", SMPS, 2, &PMIC4_FTSMPS426, "vdd-s2"),
    rpmh_vreg("smps3", SMPS, 3, &PMIC4_FTSMPS426, "vdd-s3"),
    rpmh_vreg("smps4", SMPS, 4, &PMIC4_FTSMPS426, "vdd-s4"),
];

/// What changes in a regulator, Linux's fields of `struct rpmh_vreg`.
struct VregState {
    /// On or off, or `None` before the first vote: then it is not known.
    enabled: Option<bool>,
    bypassed: bool,
    /// The voltage selector, `None` while not known.
    voltage_selector: Option<u32>,
    /// Set when the voltage was read and fit no selector: reported as
    /// Linux reports the error it then stores in the selector.
    voltage_unmappable: bool,
    mode: u32,
}

/// One RPMh regulator, Linux's `struct rpmh_vreg`.
struct RpmhVreg {
    /// The PMIC's device: RPMh requests go to its parent's controller.
    dev: Device,
    addr: u32,
    desc: RegulatorDesc,
    hw_data: &'static RpmhVregHwData,
    /// Always wait for RPMh's acknowledgement, even when lowering.
    always_wait_for_ack: bool,
    state: Mutex<VregState>,
}

impl RpmhVreg {
    /// `rpmh_regulator_send_request`.
    fn send_request(&self, cmd: TcsCmd, wait_for_ack: bool) -> Result {
        if wait_for_ack || self.always_wait_for_ack {
            rpmh::rpmh_write(&self.dev, RpmhState::ActiveOnly, &[cmd])
        } else {
            rpmh::rpmh_write_async(&self.dev, RpmhState::ActiveOnly, &[cmd])
        }
    }

    /// `_rpmh_regulator_vrm_set_voltage_sel`: the VRM voltage control
    /// register is set with voltage in millivolts.
    fn send_voltage_sel(&self, state: &mut VregState, selector: u32, wait_for_ack: bool) -> Result {
        let uv = self.desc.list_voltage_linear_range(selector)?;
        let cmd = TcsCmd {
            addr: self.addr + RPMH_REGULATOR_REG_VRM_VOLTAGE,
            data: (uv as u32).div_ceil(1000),
            wait: false,
        };
        self.send_request(cmd, wait_for_ack)?;
        state.voltage_selector = Some(selector);
        state.voltage_unmappable = false;
        Ok(())
    }

    /// `_rpmh_regulator_vrm_get_voltage`.
    fn read_voltage(&self) -> Result<i32> {
        let mut cmd = TcsCmd {
            addr: self.addr + RPMH_REGULATOR_REG_VRM_VOLTAGE,
            data: 0,
            wait: false,
        };
        rpmh::rpmh_read(&self.dev, &mut cmd).inspect_err(|error| {
            dev_err!(self.dev, "failed to read VOLTAGE ret = {:?}\n", error)
        })?;
        Ok(((cmd.data & RPMH_REGULATOR_VOLTAGE_MASK) * 1000) as i32)
    }

    /// `rpmh_regulator_set_enable_state`.
    fn set_enable_state(&self, enable: bool) -> Result {
        let mut state = self.state.lock();
        if state.enabled.is_none()
            && let Some(selector) = state.voltage_selector
        {
            self.send_voltage_sel(&mut state, selector, true)?;
        }
        let cmd = TcsCmd {
            addr: self.addr + RPMH_REGULATOR_REG_ENABLE,
            data: u32::from(enable),
            wait: false,
        };
        self.send_request(cmd, enable)?;
        state.enabled = Some(enable);
        Ok(())
    }

    /// `rpmh_regulator_vrm_set_mode_bypass`.
    fn set_mode_bypass(&self, mode: u32, bypassed: bool) -> Result {
        let pmic_mode = self
            .hw_data
            .pmic_mode_map
            .get(mode as usize)
            .copied()
            .flatten()
            .ok_or(EINVAL)?;
        let data = if bypassed {
            self.hw_data.pmic_bypass_mode
        } else {
            pmic_mode
        };
        let cmd = TcsCmd {
            addr: self.addr + RPMH_REGULATOR_REG_VRM_MODE,
            data,
            wait: false,
        };
        self.send_request(cmd, true)
    }

    /// `rpmh_regulator_vrm_get_pmic_mode`.
    fn get_pmic_mode(&self) -> Result<u32> {
        let mut cmd = TcsCmd {
            addr: self.addr + RPMH_REGULATOR_REG_VRM_MODE,
            data: 0,
            wait: false,
        };
        rpmh::rpmh_read(&self.dev, &mut cmd).map_err(|_| EINVAL)?;
        Ok(cmd.data & RPMH_REGULATOR_MODE_MASK)
    }

    /// The modes from standby down to fast, the order Linux searches.
    fn modes_downwards() -> impl Iterator<Item = u32> {
        [
            REGULATOR_MODE_STANDBY,
            REGULATOR_MODE_IDLE,
            REGULATOR_MODE_NORMAL,
            REGULATOR_MODE_FAST,
        ]
        .into_iter()
    }

    /// `rpmh_regulator_determine_initial_mode`: what the boot loader left.
    fn determine_initial_mode(&self) -> Result {
        let mut cmd = TcsCmd {
            addr: self.addr + RPMH_REGULATOR_REG_ENABLE,
            data: 0,
            wait: false,
        };
        rpmh::rpmh_read(&self.dev, &mut cmd).inspect_err(|error| {
            dev_err!(self.dev, "failed to read ENABLE status ret = {:?}\n", error)
        })?;

        let sts = cmd.data & RPMH_REGULATOR_ENABLE_MASK;
        if sts == 0 {
            return Ok(());
        }

        if self.hw_data.regulator_type == RpmhRegulatorType::Xob {
            return Ok(());
        }

        let pmic_mode = match self.get_pmic_mode() {
            Ok(mode) => mode,
            Err(error) => {
                self.state.lock().mode = REGULATOR_MODE_INVALID;
                dev_err!(self.dev, "failed to read pmic_mode ret = {:?}\n", error);
                return Err(error);
            }
        };

        let map = &self.hw_data.pmic_mode_map;
        let mut state = self.state.lock();
        // NOTE: Since BOB4 BYPASS_MODE value = 0 we cannot confirm if that
        // BOB regulator has been sent into bypass mode by bootloader or if
        // bootloader just has not requested for any mode voting. Due this
        // limitation, we must check if the read pmic_mode value is non-zero
        // before comparing it to bypass mode value. This also is needed to
        // avoid setting BYPASS status for LDOs which dont support bypass
        // mode, and have the pmic_bypass_mode uninitialized value as zero
        // in the vreg hw data. For such cases assume lowest mode, if
        // pmic_mode is zero, to allow for mode voting.
        if pmic_mode == 0 {
            if let Some(mode) = Self::modes_downwards().find(|&mode| map[mode as usize].is_some()) {
                state.mode = mode;
            }
            return Ok(());
        }

        if self.hw_data.pmic_bypass_mode == pmic_mode {
            state.bypassed = true;
            return Ok(());
        }

        if let Some(mode) =
            Self::modes_downwards().find(|&mode| map[mode as usize] == Some(pmic_mode))
        {
            state.mode = mode;
        }
        Ok(())
    }

    fn is_vrm(&self) -> Result {
        if self.hw_data.ops == OpsKind::Xob {
            Err(ENOTSUPP)
        } else {
            Ok(())
        }
    }
}

impl RegulatorOps for RpmhVreg {
    fn enable(&self) -> Result {
        self.set_enable_state(true)
    }

    fn disable(&self) -> Result {
        self.set_enable_state(false)
    }

    fn is_enabled(&self) -> Result<bool> {
        self.state.lock().enabled.ok_or(EINVAL)
    }

    fn set_voltage_sel(&self, selector: u32) -> Result {
        self.is_vrm()?;
        let mut state = self.state.lock();
        if state.enabled.is_none() {
            // Cache the voltage and send it later when the regulator is
            // enabled or disabled.
            state.voltage_selector = Some(selector);
            state.voltage_unmappable = false;
            return Ok(());
        }
        let raising = state
            .voltage_selector
            .is_none_or(|current| selector > current);
        self.send_voltage_sel(&mut state, selector, raising)
    }

    fn get_voltage_sel(&self) -> Result<u32> {
        self.is_vrm()?;
        let known = {
            let state = self.state.lock();
            if state.voltage_unmappable {
                return Err(EINVAL);
            }
            state.voltage_selector
        };
        if let Some(selector) = known {
            return Ok(selector);
        }
        if let Ok(uv) = self.read_voltage()
            && uv != 0
        {
            let mut state = self.state.lock();
            match self.desc.map_voltage_linear_range(uv, i32::MAX) {
                Ok(selector) => state.voltage_selector = Some(selector),
                Err(error) => {
                    state.voltage_unmappable = true;
                    return Err(error);
                }
            }
        }
        self.state.lock().voltage_selector.ok_or(ENOTRECOVERABLE)
    }

    fn set_mode(&self, mode: u32) -> Result {
        self.is_vrm()?;
        let (current, bypassed) = {
            let state = self.state.lock();
            (state.mode, state.bypassed)
        };
        if mode == current {
            return Ok(());
        }
        self.set_mode_bypass(mode, bypassed)?;
        self.state.lock().mode = mode;
        Ok(())
    }

    fn get_mode(&self) -> Result<u32> {
        self.is_vrm()?;
        Ok(self.state.lock().mode)
    }

    fn get_optimum_mode(&self, _input_uv: i32, _output_uv: i32, load_ua: i32) -> Result<u32> {
        if self.hw_data.ops != OpsKind::VrmDrms {
            return Err(ENOTSUPP);
        }
        if load_ua >= self.hw_data.hpm_min_load_ua {
            Ok(REGULATOR_MODE_NORMAL)
        } else {
            Ok(REGULATOR_MODE_IDLE)
        }
    }

    fn set_bypass(&self, enable: bool) -> Result {
        if self.hw_data.ops != OpsKind::VrmBypass {
            return Err(ENOTSUPP);
        }
        let (mode, bypassed) = {
            let state = self.state.lock();
            (state.mode, state.bypassed)
        };
        if bypassed == enable {
            return Ok(());
        }
        self.set_mode_bypass(mode, enable)?;
        self.state.lock().bypassed = enable;
        Ok(())
    }

    fn get_bypass(&self) -> Result<bool> {
        if self.hw_data.ops != OpsKind::VrmBypass {
            return Err(ENOTSUPP);
        }
        Ok(self.state.lock().bypassed)
    }
}

/// `rpmh_regulator_init_vreg`: register the regulator of node `node`.
fn rpmh_regulator_init_vreg(
    dev: &Device,
    dev_node: &FwNode,
    node: &FwNode,
    pmic_id: &str,
    pmic_rpmh_data: &'static [RpmhVregInitData],
) -> Result<(Arc<RpmhVreg>, Registration)> {
    let node_name = node.path().rsplit('/').next().unwrap_or("");
    let node_name = node_name.split('@').next().unwrap_or(node_name);
    let Some(rpmh_data) = pmic_rpmh_data.iter().find(|data| data.name == node_name) else {
        dev_err!(dev, "Unknown regulator {}\n", node_name);
        return Err(EINVAL);
    };

    let rpmh_resource_name = rpmh_data.vreg_hw_type.rsc_name(pmic_id, rpmh_data.index);
    let addr = cmd_db::cmd_db_read_addr(&rpmh_resource_name);
    if addr == 0 {
        dev_err!(
            dev,
            "{}: could not find RPMh address for resource {}\n",
            node_name,
            rpmh_resource_name
        );
        return Err(ENODEV);
    }

    let hw_data = rpmh_data.hw_data;
    let mut desc = RegulatorDesc::new(CString::try_from_str(rpmh_data.name)?);
    desc.supply_name = Some(CString::try_from_str(rpmh_data.supply_name)?);
    if hw_data.n_voltages != 0 {
        desc.linear_ranges = hw_data.voltage_ranges;
        desc.n_voltages = hw_data.n_voltages;
    }
    desc.of_map_mode = hw_data.of_map_mode;

    let always_wait_for_ack = node.property_read_bool(c"qcom,always-wait-for-ack");

    let constraints = driver::of_get_regulator_init_data(node, &desc);

    if hw_data.regulator_type == RpmhRegulatorType::Xob
        && constraints.min_uv != 0
        && constraints.min_uv == constraints.max_uv
    {
        desc.fixed_uv = constraints.min_uv as u32;
        desc.n_voltages = 1;
    }

    let vreg = Arc::new(RpmhVreg {
        dev: dev.clone(),
        addr,
        desc: desc.clone(),
        hw_data,
        always_wait_for_ack,
        state: Mutex::__new(VregState {
            enabled: None,
            bypassed: false,
            voltage_selector: None,
            voltage_unmappable: false,
            mode: REGULATOR_MODE_INVALID,
        }),
    });

    let config = RegulatorConfig {
        node: Some(node.clone()),
        dev_node: Some(dev_node.clone()),
        constraints,
        ena_gpiod: None,
    };
    let registration = driver::register(desc, vreg.clone(), config).inspect_err(|error| {
        dev_err!(
            dev,
            "{}: devm_regulator_register() failed, ret={:?}\n",
            node_name,
            error
        )
    })?;

    dev_dbg!(
        dev,
        "{} regulator registered for RPMh resource {} @ {:#07x}\n",
        node_name,
        rpmh_resource_name,
        addr
    );
    Ok((vreg, registration))
}

/// The regulators of a bound PMIC, unregistered at unbind.
pub struct RpmhRegulators {
    _regulators: Vec<Registration>,
}

struct RpmhRegulatorDriver;

kernel::of_device_table!(
    RPMH_REGULATOR_MATCH_TABLE,
    &'static [RpmhVregInitData],
    [
        (
            of::DeviceId::new(c"qcom,pm8005-rpmh-regulators"),
            &PM8005_VREG_DATA as &[RpmhVregInitData]
        ),
        (
            of::DeviceId::new(c"qcom,pm8998-rpmh-regulators"),
            &PM8998_VREG_DATA as &[RpmhVregInitData]
        ),
        (
            of::DeviceId::new(c"qcom,pmi8998-rpmh-regulators"),
            &PMI8998_VREG_DATA as &[RpmhVregInitData]
        ),
    ]
);

impl platform::Driver for RpmhRegulatorDriver {
    type IdInfo = &'static [RpmhVregInitData];
    type Data<'bound> = RpmhRegulators;
    const OF_ID_TABLE: Option<of::IdTable<Self::IdInfo>> = Some(&RPMH_REGULATOR_MATCH_TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        id_info: Option<&'bound Self::IdInfo>,
    ) -> impl PinInit<RpmhRegulators, Error> + 'bound {
        let dev = pdev.as_ref();
        let vreg_data: &'static [RpmhVregInitData] = id_info.ok_or(ENODEV)?;
        let node = dev.fwnode().ok_or(ENODEV)?.clone();

        let Some(pmic_id) = node.property_read::<CString>(c"qcom,pmic-id").optional() else {
            dev_err!(dev, "qcom,pmic-id missing in DT node\n");
            return Err(EINVAL);
        };
        let pmic_id = pmic_id.to_str().map_err(|_| EINVAL)?;

        let mut regulators = Vec::new();
        for child in node.children().filter(|child| child.is_available()) {
            let (vreg, registration) =
                rpmh_regulator_init_vreg(dev, &node, &child, pmic_id, vreg_data)?;
            regulators.push(registration);

            if vreg.determine_initial_mode().is_err() {
                dev_err!(
                    dev,
                    "failed to read initial mode for {}\n",
                    vreg.desc.name.to_str().unwrap_or("?")
                );
            }
        }

        Ok(RpmhRegulators {
            _regulators: regulators,
        })
    }
}

kernel::module_platform_driver! {
    type: RpmhRegulatorDriver,
    name: "qcom-rpmh-regulator",
    authors: ["The Linux Foundation"],
    description: "Qualcomm RPMh regulator driver",
    license: "GPL v2",
}
