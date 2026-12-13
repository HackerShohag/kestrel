// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2017, The Linux Foundation. All rights reserved.

// Translated in part from Linux 7.3.5's
// drivers/phy/qualcomm/phy-qcom-qmp-ufs.c, phy-qcom-qmp-common.h and the
// register offsets of phy-qcom-qmp-qserdes-com-v3.h,
// phy-qcom-qmp-qserdes-txrx-v3.h and phy-qcom-qmp-pcs-ufs-v3.h, which are
// GPL-2.0. Only the SDM845 configuration is translated.

//! The Qualcomm QMP UFS PHY: the two M-PHY lanes of a UFS host controller.
//!
//! The PHY is programmed from tables (the SerDes PLL, each lane's
//! transmitter and receiver, the PCS) while the host holds it in reset;
//! that reset is a bit in the UFS host's own registers, which the host
//! driver offers as a reset controller (`ufs_qcom`). The PHY gets it only
//! at its first [`Phy::init`], as Linux does, since the host also needs
//! the PHY to probe.
//!
//! Left out: the symbol clocks Linux registers for the PHY's outputs
//! (Kestrel's GCC gives the clocks fed by them no parent, and the device
//! tree names none), the gear overlay tables (SDM845 has none) and the
//! legacy binding with a child node per lane.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::clk::{self, Clk};
use kernel::device::Core;
use kernel::device::property::FwNode;
use kernel::io::Io;
use kernel::io::mem::DevresIoMem;
use kernel::io::poll::read_poll_timeout;
use kernel::of;
use kernel::phy::{self, Phy, PhyMode, PhyOps};
use kernel::platform;
use kernel::prelude::*;
use kernel::regulator::{Disabled, Enabled, Regulator};
use kernel::reset::ResetControl;
use kernel::str::CStr;
use kernel::sync::Mutex;
use kernel::time::Delta;
use kestrel_core::sync::SpinLock;

/// `phy-qcom-qmp-qserdes-com-v3.h`.
pub mod qserdes_v3_com {
    pub const BG_TIMER: usize = 0x00c;
    pub const BIAS_EN_CLKBUFLR_EN: usize = 0x034;
    pub const SYS_CLK_CTRL: usize = 0x03c;
    pub const PLL_IVCO: usize = 0x048;
    pub const CP_CTRL_MODE0: usize = 0x060;
    pub const CP_CTRL_MODE1: usize = 0x064;
    pub const PLL_RCTRL_MODE0: usize = 0x068;
    pub const PLL_RCTRL_MODE1: usize = 0x06c;
    pub const PLL_CCTRL_MODE0: usize = 0x070;
    pub const PLL_CCTRL_MODE1: usize = 0x074;
    pub const SYSCLK_EN_SEL: usize = 0x080;
    pub const RESETSM_CNTRL: usize = 0x088;
    pub const LOCK_CMP_EN: usize = 0x090;
    pub const LOCK_CMP1_MODE0: usize = 0x098;
    pub const LOCK_CMP2_MODE0: usize = 0x09c;
    pub const LOCK_CMP1_MODE1: usize = 0x0a4;
    pub const LOCK_CMP2_MODE1: usize = 0x0a8;
    pub const DEC_START_MODE0: usize = 0x0b0;
    pub const DEC_START_MODE1: usize = 0x0b4;
    pub const INTEGLOOP_GAIN0_MODE0: usize = 0x0d8;
    pub const INTEGLOOP_GAIN1_MODE0: usize = 0x0dc;
    pub const INTEGLOOP_GAIN0_MODE1: usize = 0x0e0;
    pub const INTEGLOOP_GAIN1_MODE1: usize = 0x0e4;
    pub const VCO_TUNE_CTRL: usize = 0x0ec;
    pub const VCO_TUNE_MAP: usize = 0x0f0;
    pub const VCO_TUNE1_MODE0: usize = 0x0f4;
    pub const VCO_TUNE2_MODE0: usize = 0x0f8;
    pub const VCO_TUNE1_MODE1: usize = 0x0fc;
    pub const VCO_TUNE2_MODE1: usize = 0x100;
    pub const VCO_TUNE_INITVAL1: usize = 0x104;
    pub const VCO_TUNE_INITVAL2: usize = 0x108;
    pub const CLK_SELECT: usize = 0x138;
    pub const HSCLK_SEL: usize = 0x13c;
    pub const CORE_CLK_EN: usize = 0x154;
    pub const CMN_CONFIG: usize = 0x15c;
    pub const SVS_MODE_CLK_SEL: usize = 0x164;
}

/// `phy-qcom-qmp-qserdes-txrx-v3.h`.
pub mod qserdes_v3_txrx {
    pub const TX_RES_CODE_LANE_OFFSET_TX: usize = 0x044;
    pub const TX_RES_CODE_LANE_OFFSET_RX: usize = 0x048;
    pub const TX_LANE_MODE_1: usize = 0x08c;
    pub const RX_UCDR_SVS_SO_GAIN_HALF: usize = 0x024;
    pub const RX_UCDR_SVS_SO_GAIN_QUARTER: usize = 0x028;
    pub const RX_UCDR_SVS_SO_GAIN: usize = 0x02c;
    pub const RX_UCDR_FASTLOCK_FO_GAIN: usize = 0x030;
    pub const RX_UCDR_SO_SATURATION_AND_ENABLE: usize = 0x034;
    pub const RX_UCDR_FASTLOCK_COUNT_LOW: usize = 0x03c;
    pub const RX_UCDR_PI_CONTROLS: usize = 0x044;
    pub const RX_RX_TERM_BW: usize = 0x07c;
    pub const RX_RX_EQU_ADAPTOR_CNTRL2: usize = 0x0d4;
    pub const RX_RX_EQU_ADAPTOR_CNTRL3: usize = 0x0d8;
    pub const RX_RX_EQU_ADAPTOR_CNTRL4: usize = 0x0dc;
    pub const RX_SIGDET_CNTRL: usize = 0x104;
    pub const RX_SIGDET_LVL: usize = 0x108;
    pub const RX_SIGDET_DEGLITCH_CNTRL: usize = 0x10c;
    pub const RX_RX_INTERFACE_MODE: usize = 0x11c;
    pub const RX_RX_MODE_00: usize = 0x164;
}

/// `phy-qcom-qmp-pcs-ufs-v3.h`.
pub mod qphy_v3_pcs_ufs {
    pub const PHY_START: usize = 0x000;
    pub const POWER_DOWN_CONTROL: usize = 0x004;
    pub const TX_LARGE_AMP_DRV_LVL: usize = 0x02c;
    pub const TX_SMALL_AMP_DRV_LVL: usize = 0x034;
    pub const RX_SYM_RESYNC_CTRL: usize = 0x134;
    pub const RX_MIN_HIBERN8_TIME: usize = 0x138;
    pub const RX_SIGDET_CTRL1: usize = 0x13c;
    pub const RX_SIGDET_CTRL2: usize = 0x140;
    pub const READY_STATUS: usize = 0x160;
    pub const TX_MID_TERM_CTRL1: usize = 0x1bc;
    pub const MULTI_LANE_CTRL1: usize = 0x1c4;
}

use qphy_v3_pcs_ufs as pcs;
use qserdes_v3_com as com;
use qserdes_v3_txrx as txrx;

/// `phy-qcom-qmp.h`: in SW_RESET, START_CTRL and POWER_DOWN_CONTROL.
const SW_RESET: u32 = 1 << 0;
const SERDES_START: u32 = 1 << 0;
const SW_PWRDN: u32 = 1 << 0;

const PCS_READY: u32 = 1 << 0;
const PHY_INIT_COMPLETE_TIMEOUT_US: i64 = 10_000;

/// The registers of a QMP PHY, as the driver maps them. Accesses fail
/// once the driver is unbound.
pub trait Regs: Send + Sync {
    fn readl(&self, offset: usize) -> Result<u32>;
    fn writel(&self, value: u32, offset: usize) -> Result;
}

/// One register write of an initialisation table, for the lanes in
/// `lane_mask` (Linux's `struct qmp_phy_init_tbl`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InitTbl {
    pub offset: usize,
    pub val: u32,
    pub lane_mask: u8,
}

/// `QMP_PHY_INIT_CFG`: a write for every lane.
const fn cfg(offset: usize, val: u32) -> InitTbl {
    InitTbl {
        offset,
        val,
        lane_mask: 0xff,
    }
}

/// The tables of one configuration (`struct qmp_phy_cfg_tbls`).
pub struct CfgTbls {
    pub serdes: &'static [InitTbl],
    pub tx: &'static [InitTbl],
    pub rx: &'static [InitTbl],
    pub pcs: &'static [InitTbl],
}

/// Where each block is in the PHY's registers (`struct qmp_ufs_offsets`).
pub struct Offsets {
    pub serdes: usize,
    pub pcs: usize,
    pub tx: usize,
    pub rx: usize,
    pub tx2: usize,
    pub rx2: usize,
}

/// The PCS registers the driver uses, by role (Linux's
/// `ufsphy_v*_regs_layout`).
pub struct RegsLayout {
    pub sw_reset: usize,
    pub start_ctrl: usize,
    pub pcs_ready_status: usize,
    pub pcs_power_down_control: usize,
}

/// A supply and the load it is set to (Linux's
/// `struct regulator_bulk_data` with `init_load_uA`).
pub struct VregData {
    pub supply: &'static CStr,
    pub init_load_ua: i32,
}

/// One SoC's PHY (`struct qmp_phy_cfg`).
pub struct QmpPhyCfg {
    pub lanes: u32,
    pub offsets: &'static Offsets,
    pub max_supported_gear: u32,
    pub tbls: CfgTbls,
    pub tbls_hs_b: CfgTbls,
    pub vreg_list: &'static [VregData],
    pub regs: &'static RegsLayout,
    pub no_pcs_sw_reset: bool,
}

static SDM845_UFSPHY_SERDES: [InitTbl; 36] = [
    cfg(com::SYS_CLK_CTRL, 0x02),
    cfg(com::BIAS_EN_CLKBUFLR_EN, 0x04),
    cfg(com::BG_TIMER, 0x0a),
    cfg(com::PLL_IVCO, 0x07),
    cfg(com::CMN_CONFIG, 0x06),
    cfg(com::SYSCLK_EN_SEL, 0xd5),
    cfg(com::RESETSM_CNTRL, 0x20),
    cfg(com::CLK_SELECT, 0x30),
    cfg(com::HSCLK_SEL, 0x00),
    cfg(com::LOCK_CMP_EN, 0x01),
    cfg(com::VCO_TUNE_CTRL, 0x00),
    cfg(com::CORE_CLK_EN, 0x00),
    cfg(com::VCO_TUNE_MAP, 0x04),
    cfg(com::SVS_MODE_CLK_SEL, 0x05),
    cfg(com::VCO_TUNE_INITVAL1, 0xff),
    cfg(com::VCO_TUNE_INITVAL2, 0x00),
    cfg(com::DEC_START_MODE0, 0x82),
    cfg(com::CP_CTRL_MODE0, 0x06),
    cfg(com::PLL_RCTRL_MODE0, 0x16),
    cfg(com::PLL_CCTRL_MODE0, 0x36),
    cfg(com::INTEGLOOP_GAIN0_MODE0, 0x3f),
    cfg(com::INTEGLOOP_GAIN1_MODE0, 0x00),
    cfg(com::VCO_TUNE1_MODE0, 0xda),
    cfg(com::VCO_TUNE2_MODE0, 0x01),
    cfg(com::LOCK_CMP1_MODE0, 0xff),
    cfg(com::LOCK_CMP2_MODE0, 0x0c),
    cfg(com::DEC_START_MODE1, 0x98),
    cfg(com::CP_CTRL_MODE1, 0x06),
    cfg(com::PLL_RCTRL_MODE1, 0x16),
    cfg(com::PLL_CCTRL_MODE1, 0x36),
    cfg(com::INTEGLOOP_GAIN0_MODE1, 0x3f),
    cfg(com::INTEGLOOP_GAIN1_MODE1, 0x00),
    cfg(com::VCO_TUNE1_MODE1, 0xc1),
    cfg(com::VCO_TUNE2_MODE1, 0x00),
    cfg(com::LOCK_CMP1_MODE1, 0x32),
    cfg(com::LOCK_CMP2_MODE1, 0x0f),
];

static SDM845_UFSPHY_HS_B_SERDES: [InitTbl; 1] = [cfg(com::VCO_TUNE_MAP, 0x44)];

static SDM845_UFSPHY_TX: [InitTbl; 3] = [
    cfg(txrx::TX_LANE_MODE_1, 0x06),
    cfg(txrx::TX_RES_CODE_LANE_OFFSET_TX, 0x04),
    cfg(txrx::TX_RES_CODE_LANE_OFFSET_RX, 0x07),
];

static SDM845_UFSPHY_RX: [InitTbl; 16] = [
    cfg(txrx::RX_SIGDET_LVL, 0x24),
    cfg(txrx::RX_SIGDET_CNTRL, 0x0f),
    cfg(txrx::RX_SIGDET_DEGLITCH_CNTRL, 0x1e),
    cfg(txrx::RX_RX_INTERFACE_MODE, 0x40),
    cfg(txrx::RX_UCDR_FASTLOCK_FO_GAIN, 0x0b),
    cfg(txrx::RX_RX_TERM_BW, 0x5b),
    cfg(txrx::RX_RX_EQU_ADAPTOR_CNTRL2, 0x06),
    cfg(txrx::RX_RX_EQU_ADAPTOR_CNTRL3, 0x04),
    cfg(txrx::RX_RX_EQU_ADAPTOR_CNTRL4, 0x1b),
    cfg(txrx::RX_UCDR_SVS_SO_GAIN_HALF, 0x04),
    cfg(txrx::RX_UCDR_SVS_SO_GAIN_QUARTER, 0x04),
    cfg(txrx::RX_UCDR_SVS_SO_GAIN, 0x04),
    cfg(txrx::RX_UCDR_SO_SATURATION_AND_ENABLE, 0x4b),
    cfg(txrx::RX_UCDR_PI_CONTROLS, 0x81),
    cfg(txrx::RX_UCDR_FASTLOCK_COUNT_LOW, 0x80),
    cfg(txrx::RX_RX_MODE_00, 0x59),
];

static SDM845_UFSPHY_PCS: [InitTbl; 8] = [
    cfg(pcs::RX_SIGDET_CTRL2, 0x6e),
    cfg(pcs::TX_LARGE_AMP_DRV_LVL, 0x0a),
    cfg(pcs::TX_SMALL_AMP_DRV_LVL, 0x02),
    cfg(pcs::RX_SYM_RESYNC_CTRL, 0x03),
    cfg(pcs::TX_MID_TERM_CTRL1, 0x43),
    cfg(pcs::RX_SIGDET_CTRL1, 0x0f),
    cfg(pcs::RX_MIN_HIBERN8_TIME, 0x9a),
    cfg(pcs::MULTI_LANE_CTRL1, 0x02),
];

static UFSPHY_V3_REGS_LAYOUT: RegsLayout = RegsLayout {
    // v3 has no PCS software reset (`no_pcs_sw_reset`).
    sw_reset: 0,
    start_ctrl: pcs::PHY_START,
    pcs_ready_status: pcs::READY_STATUS,
    pcs_power_down_control: pcs::POWER_DOWN_CONTROL,
};

static QMP_UFS_OFFSETS: Offsets = Offsets {
    serdes: 0,
    pcs: 0xc00,
    tx: 0x400,
    rx: 0x600,
    tx2: 0x800,
    rx2: 0xa00,
};

static SDM845_UFSPHY_VREG_L: [VregData; 2] = [
    VregData {
        supply: c"vdda-phy",
        init_load_ua: 51400,
    },
    VregData {
        supply: c"vdda-pll",
        init_load_ua: 14600,
    },
];

/// UFS HS-G3, the fastest gear the SDM845 PHY runs.
const UFS_HS_G3: u32 = 3;

pub static SDM845_UFSPHY_CFG: QmpPhyCfg = QmpPhyCfg {
    lanes: 2,
    offsets: &QMP_UFS_OFFSETS,
    max_supported_gear: UFS_HS_G3,
    tbls: CfgTbls {
        serdes: &SDM845_UFSPHY_SERDES,
        tx: &SDM845_UFSPHY_TX,
        rx: &SDM845_UFSPHY_RX,
        pcs: &SDM845_UFSPHY_PCS,
    },
    tbls_hs_b: CfgTbls {
        serdes: &SDM845_UFSPHY_HS_B_SERDES,
        tx: &[],
        rx: &[],
        pcs: &[],
    },
    vreg_list: &SDM845_UFSPHY_VREG_L,
    regs: &UFSPHY_V3_REGS_LAYOUT,
    no_pcs_sw_reset: true,
};

/// A supply, on or off (the handle changes type when it is switched).
enum Supply {
    Off(Regulator<Disabled>),
    On(Regulator<Enabled>),
}

/// Linux's `regulator_bulk_enable`: all on, or none of those this turned
/// on.
fn bulk_enable(supplies: &mut [Option<Supply>]) -> Result {
    for index in 0..supplies.len() {
        let result = match supplies[index].take() {
            Some(Supply::Off(regulator)) => match regulator.try_into_enabled() {
                Ok(on) => {
                    supplies[index] = Some(Supply::On(on));
                    Ok(())
                }
                Err(error) => {
                    supplies[index] = Some(Supply::Off(error.regulator));
                    Err(error.error)
                }
            },
            other => {
                supplies[index] = other;
                Ok(())
            }
        };
        if let Err(error) = result {
            bulk_disable(&mut supplies[..index]);
            return Err(error);
        }
    }
    Ok(())
}

/// Linux's `regulator_bulk_disable`.
fn bulk_disable(supplies: &mut [Option<Supply>]) {
    for supply in supplies.iter_mut().rev() {
        *supply = match supply.take() {
            Some(Supply::On(regulator)) => match regulator.try_into_disabled() {
                Ok(off) => Some(Supply::Off(off)),
                Err(error) => Some(Supply::On(error.regulator)),
            },
            other => other,
        };
    }
}

/// A QMP UFS PHY (Linux's `struct qmp_ufs`).
pub struct QmpUfs {
    name: String,
    cfg: &'static QmpPhyCfg,
    regs: Arc<dyn Regs>,
    /// The PHY's node, which names its reset.
    node: FwNode,
    clks: Vec<Clk>,
    /// A mutex: switching a supply may sleep (RPMh waits for its
    /// controller).
    vregs: Mutex<Vec<Option<Supply>>>,
    /// The reset the UFS host offers, got at the first init.
    ufs_reset: Mutex<Option<ResetControl>>,
    mode: SpinLock<(PhyMode, u32)>,
}

impl QmpUfs {
    /// A PHY of configuration `cfg` at `regs`, with the clocks and
    /// supplies its node names (the probe gets them).
    pub fn new(
        name: String,
        cfg: &'static QmpPhyCfg,
        regs: Arc<dyn Regs>,
        node: FwNode,
        clks: Vec<Clk>,
        vregs: Vec<Regulator<Disabled>>,
    ) -> QmpUfs {
        QmpUfs {
            name,
            cfg,
            regs,
            node,
            clks,
            vregs: Mutex::__new(
                vregs
                    .into_iter()
                    .map(|vreg| Some(Supply::Off(vreg)))
                    .collect(),
            ),
            ufs_reset: Mutex::__new(None),
            mode: SpinLock::new((PhyMode::Invalid, 0)),
        }
    }

    fn setbits(&self, offset: usize, bits: u32) -> Result {
        let value = self.regs.readl(offset)?;
        self.regs.writel(value | bits, offset)?;
        // Make sure that the write has gone out.
        self.regs.readl(offset).map(|_| ())
    }

    fn clrbits(&self, offset: usize, bits: u32) -> Result {
        let value = self.regs.readl(offset)?;
        self.regs.writel(value & !bits, offset)?;
        self.regs.readl(offset).map(|_| ())
    }

    /// `qmp_configure_lane`: the writes of `table` for `lane_mask`.
    fn configure_lane(&self, base: usize, table: &[InitTbl], lane_mask: u8) -> Result {
        for entry in table
            .iter()
            .filter(|entry| entry.lane_mask & lane_mask != 0)
        {
            self.regs.writel(entry.val, base + entry.offset)?;
        }
        Ok(())
    }

    /// `qmp_ufs_init_all`: SerDes, then the lanes, then the PCS.
    fn init_all(&self, tbls: &CfgTbls) -> Result {
        let offsets = self.cfg.offsets;
        self.configure_lane(offsets.serdes, tbls.serdes, 0xff)?;
        self.configure_lane(offsets.tx, tbls.tx, 1)?;
        self.configure_lane(offsets.rx, tbls.rx, 1)?;
        if self.cfg.lanes >= 2 {
            self.configure_lane(offsets.tx2, tbls.tx, 2)?;
            self.configure_lane(offsets.rx2, tbls.rx, 2)?;
        }
        self.configure_lane(offsets.pcs, tbls.pcs, 0xff)
    }

    /// `qmp_ufs_init_registers`.
    fn init_registers(&self) -> Result {
        self.init_all(&self.cfg.tbls)?;
        if self.mode.lock().0 == PhyMode::UfsHsB {
            self.init_all(&self.cfg.tbls_hs_b)?;
        }
        Ok(())
    }

    fn pcs(&self, register: usize) -> usize {
        self.cfg.offsets.pcs + register
    }
}

impl PhyOps for QmpUfs {
    /// `qmp_ufs_phy_init`: get the UFS host's reset, which waits until now
    /// because the host needs its PHY to probe.
    fn init(&self) -> Result {
        if !self.cfg.no_pcs_sw_reset {
            return Ok(());
        }
        let mut reset = self.ufs_reset.lock();
        if reset.is_none() {
            *reset = Some(
                ResetControl::of_get(&self.node, Some(c"ufsphy")).inspect_err(|error| {
                    pr_err!("{}: failed to get PHY reset: {error:?}\n", self.name)
                })?,
            );
        }
        Ok(())
    }

    /// `qmp_ufs_power_on`.
    fn power_on(&self) -> Result {
        bulk_enable(&mut self.vregs.lock()).inspect_err(|error| {
            pr_err!(
                "{}: failed to enable regulators, err={error:?}\n",
                self.name
            )
        })?;
        if let Err(error) = clk::bulk_prepare_enable(&self.clks) {
            bulk_disable(&mut self.vregs.lock());
            return Err(error);
        }
        self.setbits(self.pcs(self.cfg.regs.pcs_power_down_control), SW_PWRDN)
    }

    /// `qmp_ufs_power_off`: power down (the bit is active low), then the
    /// clocks and supplies.
    fn power_off(&self) -> Result {
        let result = self.clrbits(self.pcs(self.cfg.regs.pcs_power_down_control), SW_PWRDN);
        clk::bulk_disable_unprepare(&self.clks);
        bulk_disable(&mut self.vregs.lock());
        result
    }

    /// `qmp_ufs_set_mode`: the submode is the gear.
    fn set_mode(&self, mode: PhyMode, submode: u32) -> Result {
        if submode > self.cfg.max_supported_gear || submode == 0 {
            pr_err!("{}: Invalid PHY submode {submode}\n", self.name);
            return Err(EINVAL);
        }
        *self.mode.lock() = (mode, submode);
        Ok(())
    }

    /// `qmp_ufs_phy_calibrate`: program the tables in reset, then start
    /// the SerDes and wait for the PCS.
    fn calibrate(&self) -> Result {
        let reset = self.ufs_reset.lock();
        if let Some(reset) = reset.as_ref() {
            reset.assert()?;
        }
        self.init_registers()?;
        if let Some(reset) = reset.as_ref() {
            reset.deassert()?;
        }
        drop(reset);
        // Pull PHY out of reset state.
        if !self.cfg.no_pcs_sw_reset {
            self.clrbits(self.pcs(self.cfg.regs.sw_reset), SW_RESET)?;
        }
        self.setbits(self.pcs(self.cfg.regs.start_ctrl), SERDES_START)?;
        let status = self.pcs(self.cfg.regs.pcs_ready_status);
        read_poll_timeout(
            || self.regs.readl(status),
            |value| value & PCS_READY != 0,
            Delta::from_micros(200),
            Delta::from_micros(PHY_INIT_COMPLETE_TIMEOUT_US),
        )
        .inspect_err(|_| pr_err!("{}: phy initialization timed-out\n", self.name))
        .map(|_| ())
    }
}

/// The registers the driver uses, all inside the PHY's 4 KiB.
const SIZE: usize = 0x1000;

struct MmioRegs(Arc<DevresIoMem<SIZE>>);

impl Regs for MmioRegs {
    fn readl(&self, offset: usize) -> Result<u32> {
        let io = self.0.try_access().ok_or(ENODEV)?;
        (&*io).try_read32(offset)
    }

    fn writel(&self, value: u32, offset: usize) -> Result {
        let io = self.0.try_access().ok_or(ENODEV)?;
        (&*io).try_write32(value, offset)
    }
}

pub struct QmpUfsDriver;

/// A bound PHY: offered to its host until unbind.
pub struct QmpUfsData {
    node: FwNode,
}

impl Drop for QmpUfsData {
    fn drop(&mut self) {
        phy::del_provider(&self.node);
    }
}

kernel::of_device_table!(
    QMP_UFS_OF_MATCH_TABLE,
    <QmpUfsDriver as platform::Driver>::IdInfo,
    [(
        of::DeviceId::new(c"qcom,sdm845-qmp-ufs-phy"),
        &SDM845_UFSPHY_CFG
    )]
);

impl platform::Driver for QmpUfsDriver {
    type IdInfo = &'static QmpPhyCfg;
    type Data<'bound> = QmpUfsData;
    const OF_ID_TABLE: Option<of::IdTable<Self::IdInfo>> = Some(&QMP_UFS_OF_MATCH_TABLE);

    /// `qmp_ufs_probe`.
    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        info: Option<&'bound Self::IdInfo>,
    ) -> impl PinInit<QmpUfsData, Error> + 'bound {
        let dev = pdev.as_ref();
        let cfg: &'static QmpPhyCfg = info.ok_or(EINVAL)?;
        let node = dev.fwnode().ok_or(ENODEV)?.clone();
        let clks = clk::bulk_get_all(dev)?;
        let mut vregs = Vec::new();
        for vreg in cfg.vreg_list {
            let regulator = Regulator::<Disabled>::get(dev, vreg.supply)?;
            regulator.set_load(vreg.init_load_ua)?;
            vregs.push(regulator);
        }
        let io = pdev
            .io_request_by_index(0)
            .ok_or(ENODEV)?
            .iomap_sized::<SIZE>()?
            .into_devres()?;
        let name = String::from(dev.name().to_str().map_err(|_| EINVAL)?);
        let qmp = QmpUfs::new(
            name,
            cfg,
            Arc::new(MmioRegs(Arc::new(io))),
            node.clone(),
            clks,
            vregs,
        );
        phy::add_provider(&node, Phy::new(Arc::new(qmp)));
        Ok(QmpUfsData { node })
    }
}

kernel::module_platform_driver! {
    type: QmpUfsDriver,
    name: "qcom-qmp-ufs-phy",
    authors: ["Vivek Gautam <vivek.gautam@codeaurora.org>"],
    description: "Qualcomm QMP UFS PHY driver",
    license: "GPL v2",
}

#[cfg(test)]
mod tests;
