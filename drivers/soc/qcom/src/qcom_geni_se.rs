// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2017-2018, The Linux Foundation. All rights reserved.
// Copyright (c) Qualcomm Technologies, Inc. and/or its subsidiaries.

// Translated from Linux 7.3.5's drivers/soc/qcom/qcom-geni-se.c and
// include/linux/soc/qcom/geni-se.h (GPL-2.0), onto kestrel-rfl.

//! Qualcomm's GENI serial engines: the QUP wrapper and what its serial
//! engines (SEs) share.
//!
//! An engine with an OPP table (`operating-points-v2`) sets its clock
//! through it, as Linux's `dev_pm_opp_set_rate` does: the table's
//! `required-opps` give the level of the CX rail the rate needs, voted
//! in the engine's power domain, and turning the resources off drops the
//! vote.
//!
//! A QUP wrapper (`qcom,geni-se-qup`) holds up to eight serial engines,
//! each loaded with the firmware of one protocol (I2C, UART, SPI). The
//! wrapper's driver gets the wrapper's AHB clocks and makes devices of its
//! child nodes; their protocol drivers (`i2c-qcom-geni`,
//! `qcom_geni_serial`) build a [`GeniSe`] and use its helpers to set the
//! engine up, configure FIFO packing, pick a clock rate and issue
//! commands.
//!
//! **An access to an engine whose clocks are off hangs the SoC.** Linux
//! leaves this to its drivers; here [`GeniSe`] refuses every register
//! access (`EIO`) unless [`GeniSe::resources_on`] succeeded and
//! [`GeniSe::resources_off`] has not run since, and an access never
//! overlaps turning the clocks off.
//!
//! The engine's own DMA (`GENI_SE_DMA`) reaches memory through the
//! wrapper's device, which has the `iommus`: the wrapper's driver keeps
//! its [`DmaDevice`] for the engines, and the `*_dma_prep` helpers copy
//! through a buffer allocated there (Linux maps the caller's buffer with
//! `dma_map_single` on `wrapper->dev`). Without an IOMMU that confines
//! the wrapper there is no DMA, and the helpers say `EINVAL`, as Linux's
//! do without a wrapper.
//!
//! Left out, with what they wait for: the GPI DMA mode (`GENI_GPI_DMA`),
//! which needs a driver for the GPI DMA engine, and is refused;
//! interconnect votes (`geni_icc_*`: no
//! interconnect framework yet, so the boot loader's votes stay, as in
//! Linux built without `CONFIG_INTERCONNECT`); pin sleep states
//! and runtime PM (an engine's resources stay on while its driver is
//! bound; SDM845's engines have no sleep pin states); loading engine
//! firmware (`geni_load_se_firmware`, for chips newer than SDM845, whose
//! firmware comes loaded); the SA8255P and I2C master hub variants;
//! ACPI.

use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::clk::{Clk, Hertz, OptionalClk};
use kernel::device::{Core, Device};
use kernel::dma::{Coherent, DmaAddress, DmaDevice};
use kernel::io::Io;
use kernel::io::mem::DevresIoMem;
use kernel::opp;
use kernel::prelude::*;
use kernel::sync::aref::ARef;
use kernel::sync::{Mutex, SpinLock};
use kernel::{of, platform};

/// How a serial engine moves data, Linux's `enum geni_se_xfer_mode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XferMode {
    /// The CPU fills and drains the FIFOs.
    Fifo,
    /// The engine's own DMA.
    Dma,
    /// The GPI DMA engine.
    GpiDma,
}

/// Protocols an engine's firmware implements, Linux's
/// `enum geni_se_protocol_type`.
pub const GENI_SE_NONE: u32 = 0;
pub const GENI_SE_SPI: u32 = 1;
pub const GENI_SE_UART: u32 = 2;
pub const GENI_SE_I2C: u32 = 3;
pub const GENI_SE_I3C: u32 = 4;
pub const GENI_SE_SPI_SLAVE: u32 = 5;
pub const GENI_SE_INVALID_PROTO: u32 = 255;

/// The wrapper's registers this driver maps.
const WRAPPER_SIZE: usize = 0x1000;
/// An engine's registers.
pub const GENI_SE_SIZE: usize = 0x4000;

// Common QUPV3 registers.
const QUPV3_HW_VER_REG: usize = 0x4;

// Common SE registers.
pub const GENI_GENERAL_CFG: usize = 0x10;
pub const GENI_FORCE_DEFAULT_REG: usize = 0x20;
pub const GENI_OUTPUT_CTRL: usize = 0x24;
pub const SE_GENI_CGC_CTRL: usize = 0x28;
pub const SE_GENI_STATUS: usize = 0x40;
pub const GENI_SER_M_CLK_CFG: usize = 0x48;
pub const GENI_SER_S_CLK_CFG: usize = 0x4c;
pub const GENI_CLK_CTRL_RO: usize = 0x60;
pub const GENI_IF_DISABLE_RO: usize = 0x64;
pub const GENI_FW_REVISION_RO: usize = 0x68;
pub const GENI_FW_MULTILOCK_MSA_RO: usize = 0x74;
pub const SE_GENI_CLK_SEL: usize = 0x7c;
pub const SE_GENI_CFG_SEQ_START: usize = 0x84;
pub const SE_GENI_BYTE_GRAN: usize = 0x254;
pub const SE_GENI_DMA_MODE_EN: usize = 0x258;
pub const SE_GENI_TX_PACKING_CFG0: usize = 0x260;
pub const SE_GENI_TX_PACKING_CFG1: usize = 0x264;
pub const SE_GENI_RX_PACKING_CFG0: usize = 0x284;
pub const SE_GENI_RX_PACKING_CFG1: usize = 0x288;
pub const SE_GENI_M_CMD0: usize = 0x600;
pub const SE_GENI_M_CMD_CTRL_REG: usize = 0x604;
pub const SE_GENI_M_IRQ_STATUS: usize = 0x610;
pub const SE_GENI_M_IRQ_EN: usize = 0x614;
pub const SE_GENI_M_IRQ_CLEAR: usize = 0x618;
pub const SE_GENI_M_IRQ_EN_SET: usize = 0x61c;
pub const SE_GENI_M_IRQ_EN_CLEAR: usize = 0x620;
pub const M_CMD_ERR_STATUS: usize = 0x624;
pub const M_FW_ERR_STATUS: usize = 0x628;
pub const SE_GENI_S_CMD0: usize = 0x630;
pub const SE_GENI_S_CMD_CTRL_REG: usize = 0x634;
pub const SE_GENI_S_IRQ_STATUS: usize = 0x640;
pub const SE_GENI_S_IRQ_EN: usize = 0x644;
pub const SE_GENI_S_IRQ_CLEAR: usize = 0x648;
pub const SE_GENI_S_IRQ_EN_SET: usize = 0x64c;
pub const SE_GENI_S_IRQ_EN_CLEAR: usize = 0x650;
pub const SE_GENI_TX_FIFON: usize = 0x700;
pub const SE_GENI_RX_FIFON: usize = 0x780;
pub const SE_GENI_TX_FIFO_STATUS: usize = 0x800;
pub const SE_GENI_RX_FIFO_STATUS: usize = 0x804;
pub const SE_GENI_TX_WATERMARK_REG: usize = 0x80c;
pub const SE_GENI_RX_WATERMARK_REG: usize = 0x810;
pub const SE_GENI_RX_RFR_WATERMARK_REG: usize = 0x814;
pub const SE_GENI_IOS: usize = 0x908;
pub const SE_GENI_M_GP_LENGTH: usize = 0x910;
pub const SE_GENI_S_GP_LENGTH: usize = 0x914;
pub const SE_DMA_TX_PTR_L: usize = 0xc30;
pub const SE_DMA_TX_PTR_H: usize = 0xc34;
pub const SE_DMA_TX_ATTR: usize = 0xc38;
pub const SE_DMA_TX_LEN: usize = 0xc3c;
pub const SE_DMA_TX_IRQ_STAT: usize = 0xc40;
pub const SE_DMA_TX_IRQ_CLR: usize = 0xc44;
pub const SE_DMA_TX_IRQ_EN_SET: usize = 0xc4c;
pub const SE_DMA_TX_IRQ_EN_CLR: usize = 0xc50;
pub const SE_DMA_TX_LEN_IN: usize = 0xc54;
pub const SE_DMA_TX_FSM_RST: usize = 0xc58;
pub const SE_DMA_RX_PTR_L: usize = 0xd30;
pub const SE_DMA_RX_PTR_H: usize = 0xd34;
pub const SE_DMA_RX_ATTR: usize = 0xd38;
pub const SE_DMA_RX_LEN: usize = 0xd3c;
pub const SE_DMA_RX_IRQ_STAT: usize = 0xd40;
pub const SE_DMA_RX_IRQ_CLR: usize = 0xd44;
pub const SE_DMA_RX_IRQ_EN_SET: usize = 0xd4c;
pub const SE_DMA_RX_IRQ_EN_CLR: usize = 0xd50;
pub const SE_DMA_RX_LEN_IN: usize = 0xd54;
pub const SE_DMA_RX_FSM_RST: usize = 0xd58;
pub const SE_GSI_EVENT_EN: usize = 0xe18;
pub const SE_IRQ_EN: usize = 0xe1c;
pub const SE_HW_PARAM_0: usize = 0xe24;
pub const SE_HW_PARAM_1: usize = 0xe28;
pub const SE_HW_PARAM_2: usize = 0xe2c;
pub const SE_DMA_GENERAL_CFG: usize = 0xe30;

// GENI_FORCE_DEFAULT_REG fields.
pub const FORCE_DEFAULT: u32 = 1 << 0;
// GENI_OUTPUT_CTRL fields.
pub const GENI_IO_MUX_0_EN: u32 = 1 << 0;
const DEFAULT_IO_OUTPUT_CTRL_MSK: u32 = 0x7f;
// GENI_CGC_CTRL fields.
const DEFAULT_CGC_EN: u32 = 0x7f;
// GENI_STATUS fields.
pub const M_GENI_CMD_ACTIVE: u32 = 1 << 0;
pub const S_GENI_CMD_ACTIVE: u32 = 1 << 12;
// GENI_SER_M_CLK_CFG / GENI_SER_S_CLK_CFG.
pub const SER_CLK_EN: u32 = 1 << 0;
pub const CLK_DIV_MSK: u32 = 0xfff << 4;
pub const CLK_DIV_SHFT: u32 = 4;
// GENI_IF_DISABLE_RO fields.
pub const FIFO_IF_DISABLE: u32 = 1 << 0;
// GENI_FW_REVISION_RO fields.
pub const FW_REV_PROTOCOL_MSK: u32 = 0xff << 8;
pub const FW_REV_PROTOCOL_SHFT: u32 = 8;
// GENI_CLK_SEL fields.
pub const CLK_SEL_MSK: u32 = 0x7;
// SE_GENI_CFG_SEQ_START fields.
pub const START_TRIGGER: u32 = 1 << 0;
// SE_GENI_DMA_MODE_EN.
pub const GENI_DMA_MODE_EN: u32 = 1 << 0;
// GENI_M_CMD0 fields.
pub const M_OPCODE_MSK: u32 = 0x1f << 27;
pub const M_OPCODE_SHFT: u32 = 27;
pub const M_PARAMS_MSK: u32 = 0x07ff_ffff;
// GENI_M_CMD_CTRL_REG.
pub const M_GENI_CMD_CANCEL: u32 = 1 << 2;
pub const M_GENI_CMD_ABORT: u32 = 1 << 1;
pub const M_GENI_DISABLE: u32 = 1 << 0;
// GENI_S_CMD0 fields.
pub const S_OPCODE_MSK: u32 = 0x1f << 27;
pub const S_OPCODE_SHFT: u32 = 27;
pub const S_PARAMS_MSK: u32 = 0x07ff_ffff;
// GENI_S_CMD_CTRL_REG.
pub const S_GENI_CMD_CANCEL: u32 = 1 << 2;
pub const S_GENI_CMD_ABORT: u32 = 1 << 1;
pub const S_GENI_DISABLE: u32 = 1 << 0;
// GENI_M_IRQ_EN fields.
pub const M_CMD_DONE_EN: u32 = 1 << 0;
pub const M_CMD_OVERRUN_EN: u32 = 1 << 1;
pub const M_ILLEGAL_CMD_EN: u32 = 1 << 2;
pub const M_CMD_FAILURE_EN: u32 = 1 << 3;
pub const M_CMD_CANCEL_EN: u32 = 1 << 4;
pub const M_CMD_ABORT_EN: u32 = 1 << 5;
pub const M_TIMESTAMP_EN: u32 = 1 << 6;
pub const M_RX_IRQ_EN: u32 = 1 << 7;
pub const M_GP_SYNC_IRQ_0_EN: u32 = 1 << 8;
pub const M_GP_IRQ_0_EN: u32 = 1 << 9;
pub const M_GP_IRQ_1_EN: u32 = 1 << 10;
pub const M_GP_IRQ_2_EN: u32 = 1 << 11;
pub const M_GP_IRQ_3_EN: u32 = 1 << 12;
pub const M_GP_IRQ_4_EN: u32 = 1 << 13;
pub const M_GP_IRQ_5_EN: u32 = 1 << 14;
pub const M_TX_FIFO_NOT_EMPTY_EN: u32 = 1 << 21;
pub const M_IO_DATA_DEASSERT_EN: u32 = 1 << 22;
pub const M_IO_DATA_ASSERT_EN: u32 = 1 << 23;
pub const M_RX_FIFO_RD_ERR_EN: u32 = 1 << 24;
pub const M_RX_FIFO_WR_ERR_EN: u32 = 1 << 25;
pub const M_RX_FIFO_WATERMARK_EN: u32 = 1 << 26;
pub const M_RX_FIFO_LAST_EN: u32 = 1 << 27;
pub const M_TX_FIFO_RD_ERR_EN: u32 = 1 << 28;
pub const M_TX_FIFO_WR_ERR_EN: u32 = 1 << 29;
pub const M_TX_FIFO_WATERMARK_EN: u32 = 1 << 30;
pub const M_SEC_IRQ_EN: u32 = 1 << 31;
pub const M_COMMON_GENI_M_IRQ_EN: u32 = (0x3f << 1)
    | M_IO_DATA_DEASSERT_EN
    | M_IO_DATA_ASSERT_EN
    | M_RX_FIFO_RD_ERR_EN
    | M_RX_FIFO_WR_ERR_EN
    | M_TX_FIFO_RD_ERR_EN
    | M_TX_FIFO_WR_ERR_EN;
// GENI_S_IRQ_EN fields.
pub const S_CMD_DONE_EN: u32 = 1 << 0;
pub const S_CMD_OVERRUN_EN: u32 = 1 << 1;
pub const S_ILLEGAL_CMD_EN: u32 = 1 << 2;
pub const S_CMD_FAILURE_EN: u32 = 1 << 3;
pub const S_CMD_CANCEL_EN: u32 = 1 << 4;
pub const S_CMD_ABORT_EN: u32 = 1 << 5;
pub const S_GP_SYNC_IRQ_0_EN: u32 = 1 << 8;
pub const S_GP_IRQ_0_EN: u32 = 1 << 9;
pub const S_GP_IRQ_1_EN: u32 = 1 << 10;
pub const S_GP_IRQ_2_EN: u32 = 1 << 11;
pub const S_GP_IRQ_3_EN: u32 = 1 << 12;
pub const S_GP_IRQ_4_EN: u32 = 1 << 13;
pub const S_GP_IRQ_5_EN: u32 = 1 << 14;
pub const S_IO_DATA_DEASSERT_EN: u32 = 1 << 22;
pub const S_IO_DATA_ASSERT_EN: u32 = 1 << 23;
pub const S_RX_FIFO_RD_ERR_EN: u32 = 1 << 24;
pub const S_RX_FIFO_WR_ERR_EN: u32 = 1 << 25;
pub const S_RX_FIFO_WATERMARK_EN: u32 = 1 << 26;
pub const S_RX_FIFO_LAST_EN: u32 = 1 << 27;
pub const S_COMMON_GENI_S_IRQ_EN: u32 =
    (0x1f << 1) | (0x1f << 9) | S_RX_FIFO_RD_ERR_EN | S_RX_FIFO_WR_ERR_EN;
// GENI_/TX/RX/RX_RFR/_WATERMARK_REG fields.
pub const WATERMARK_MSK: u32 = 0x3f;
// GENI_TX_FIFO_STATUS fields.
pub const TX_FIFO_WC: u32 = 0x0fff_ffff;
// GENI_RX_FIFO_STATUS fields.
pub const RX_LAST: u32 = 1 << 31;
pub const RX_LAST_BYTE_VALID_MSK: u32 = 0x7 << 28;
pub const RX_LAST_BYTE_VALID_SHFT: u32 = 28;
pub const RX_FIFO_WC_MSK: u32 = 0x01ff_ffff;
// SE_GENI_IOS fields.
pub const IO2_DATA_IN: u32 = 1 << 1;
pub const RX_DATA_IN: u32 = 1 << 0;
// SE_DMA_TX_IRQ_STAT fields.
pub const TX_DMA_DONE: u32 = 1 << 0;
pub const TX_EOT: u32 = 1 << 1;
pub const TX_SBE: u32 = 1 << 2;
pub const TX_RESET_DONE: u32 = 1 << 3;
// SE_DMA_RX_IRQ_STAT fields.
pub const RX_DMA_DONE: u32 = 1 << 0;
pub const RX_EOT: u32 = 1 << 1;
pub const RX_SBE: u32 = 1 << 2;
pub const RX_RESET_DONE: u32 = 1 << 3;
pub const RX_FLUSH_DONE: u32 = 1 << 4;
pub const RX_DMA_PARITY_ERR: u32 = 1 << 5;
pub const RX_DMA_BREAK: u32 = 3 << 7;
// SE_DMA_TX/RX_IRQ_EN_SET and _EN_CLR fields.
pub const GENI_SE_DMA_DONE_EN: u32 = 1 << 0;
pub const GENI_SE_DMA_EOT_EN: u32 = 1 << 1;
pub const GENI_SE_DMA_AHB_ERR_EN: u32 = 1 << 2;
// SE_DMA_TX_ATTR fields.
const GENI_SE_DMA_EOT_BUF: u32 = 1 << 0;
// SE_IRQ_EN fields.
const DMA_RX_IRQ_EN: u32 = 1 << 0;
const DMA_TX_IRQ_EN: u32 = 1 << 1;
const GENI_M_IRQ_EN: u32 = 1 << 2;
const GENI_S_IRQ_EN: u32 = 1 << 3;
// SE_DMA_GENERAL_CFG fields.
const DMA_RX_CLK_CGC_ON: u32 = 1 << 0;
const DMA_TX_CLK_CGC_ON: u32 = 1 << 1;
const DMA_AHB_SLV_CLK_CGC_ON: u32 = 1 << 2;
const AHB_SEC_SLV_CLK_CGC_ON: u32 = 1 << 3;
// SE_HW_PARAM_0 / SE_HW_PARAM_1 fields.
const TX_FIFO_WIDTH_MSK: u32 = 0x3f << 24;
const TX_FIFO_WIDTH_SHFT: u32 = 24;
const FIFO_DEPTH_MSK_256_BYTES: u32 = 0xff << 16;
const FIFO_DEPTH_MSK: u32 = 0x3f << 16;
const FIFO_DEPTH_SHFT: u32 = 16;

/// The highest number of clock performance levels.
const MAX_CLK_PERF_LEVEL: usize = 32;

/// The major, minor and step of a QUP hardware version.
pub const fn geni_se_version_major(version: u32) -> u32 {
    version >> 28
}
pub const fn geni_se_version_minor(version: u32) -> u32 {
    (version >> 16) & 0xfff
}
pub const fn geni_se_version_step(version: u32) -> u32 {
    version & 0xffff
}

/// A QUP wrapper, Linux's `struct geni_wrapper`: shared with its
/// engines' drivers.
pub struct GeniWrapper {
    base: DevresIoMem<WRAPPER_SIZE>,
    /// `m-ahb` and `s-ahb`, which every engine's register access needs.
    clks: Vec<Clk>,
    /// Where the engines' DMA buffers are allocated, if an IOMMU confines
    /// the wrapper.
    dma: Option<DmaDevice>,
}

impl GeniWrapper {
    fn clks_on(&self) -> Result {
        for (index, clk) in self.clks.iter().enumerate() {
            if let Err(error) = clk.prepare_enable() {
                for clk in &self.clks[..index] {
                    clk.disable_unprepare();
                }
                return Err(error);
            }
        }
        Ok(())
    }

    fn clks_off(&self) {
        for clk in self.clks.iter().rev() {
            clk.disable_unprepare();
        }
    }
}

/// A buffer the engine's DMA reads or writes: what Linux keeps as the
/// `dma_addr_t` of a `dma_map_single`.
pub struct GeniDma {
    buffer: Coherent<[u8]>,
}

impl GeniDma {
    /// Where the engine reaches it.
    pub fn iova(&self) -> DmaAddress {
        self.buffer.dma_address()
    }

    /// Its length in bytes.
    pub fn len(&self) -> usize {
        self.buffer.len()
    }

    /// Whether it is empty (it never is).
    pub fn is_empty(&self) -> bool {
        false
    }

    /// Copy what the engine received into `out`, up to `out.len()` bytes.
    pub fn copy_to(&self, out: &mut [u8]) -> Result {
        let len = out.len().min(self.buffer.len());
        self.buffer.read_slice(0, &mut out[..len])
    }
}

/// A serial engine, Linux's `struct geni_se`: its registers, its clocks,
/// and its wrapper's.
pub struct GeniSe {
    dev: ARef<Device>,
    base: DevresIoMem<GENI_SE_SIZE>,
    wrapper: Arc<GeniWrapper>,
    clk: Clk,
    core_clk: OptionalClk,
    /// The engine's OPP table and the configuration naming its clock, if
    /// the tree gives it one (Linux's `has_opp`). Dropped after the
    /// resources are off (see `Drop`).
    opp: Option<(opp::Table, opp::ConfigToken)>,
    /// The rates the engine's clock can run at (`clk_perf_tbl`).
    clk_perf_tbl: SpinLock<Option<Vec<u64>>>,
    /// Whether the clocks are on: held across every register access, so
    /// that none happens with them off.
    powered: SpinLock<bool>,
    /// Held while the clocks are turned on or off (which may sleep), so
    /// that two callers do not both turn them on.
    switching: Mutex<()>,
}

impl GeniSe {
    /// The engine `pdev` is: its registers (register range 0), the
    /// wrapper its parent's driver shares, and its clocks (`se`, and
    /// `core` if it has one; Linux's `geni_se_resources_init`). Touches
    /// no register.
    pub fn new(pdev: &platform::Device<Core<'_>>) -> Result<GeniSe> {
        let dev = pdev.as_ref();
        let wrapper = dev
            .parent()
            .and_then(|parent| parent.shared::<GeniWrapper>())
            .ok_or(ENODEV)?;
        let base = pdev
            .io_request_by_index(0)
            .ok_or(ENODEV)?
            .iomap_sized::<GENI_SE_SIZE>()?
            .into_devres()?;
        let core_clk = OptionalClk::get(dev, Some(c"core")).inspect_err(|error| {
            dev_err!(dev, "Failed to get optional core clk: {:?}\n", error);
        })?;
        let clk = Clk::get(dev, Some(c"se")).inspect_err(|error| {
            if *error != EPROBE_DEFER {
                dev_err!(dev, "Failed to get SE clk: {:?}\n", error);
            }
        })?;
        let config = opp::Config::<OppConfig>::new()
            .set_clk_names(kernel::kvec![CString::try_from_str("se")?]?)?
            .set(dev)?;
        let dev_ref: ARef<Device> = dev.into();
        let opp = match opp::Table::from_of(&dev_ref, 0) {
            Ok(table) => Some((table, config)),
            Err(error) if error == ENODEV => None,
            Err(error) => {
                dev_err!(dev, "Failed to add OPP table: {:?}\n", error);
                return Err(error);
            }
        };
        Ok(GeniSe {
            dev: dev_ref,
            base,
            wrapper,
            clk,
            core_clk,
            opp,
            clk_perf_tbl: SpinLock::__new(None),
            powered: SpinLock::__new(false),
            switching: Mutex::__new(()),
        })
    }

    /// The engine's device.
    pub fn dev(&self) -> &Device {
        &self.dev
    }

    /// The engine's clock.
    pub fn clk(&self) -> &Clk {
        &self.clk
    }

    /// Read register `offset`. `EIO` while the clocks are off, `ENXIO`
    /// once the driver is unbound.
    pub fn readl(&self, offset: usize) -> Result<u32> {
        let powered = self.powered.lock();
        if !*powered {
            return Err(EIO);
        }
        let base = self.base.try_access().ok_or(ENXIO)?;
        Ok((&*base).read32(offset))
    }

    /// Write register `offset`, under the same conditions.
    pub fn writel(&self, value: u32, offset: usize) -> Result {
        let powered = self.powered.lock();
        if !*powered {
            return Err(EIO);
        }
        let base = self.base.try_access().ok_or(ENXIO)?;
        (&*base).write32(value, offset);
        Ok(())
    }

    /// Set the bits `set` and clear the bits `clear` of register `offset`.
    fn modify(&self, offset: usize, clear: u32, set: u32) -> Result<(u32, u32)> {
        let old = self.readl(offset)?;
        let new = (old & !clear) | set;
        Ok((old, new))
    }

    /// The QUP's hardware version (`geni_se_get_qup_hw_version`), read
    /// from the wrapper, whose clocks are on while the engine's are.
    pub fn get_qup_hw_version(&self) -> Result<u32> {
        let powered = self.powered.lock();
        if !*powered {
            return Err(EIO);
        }
        let base = self.wrapper.base.try_access().ok_or(ENXIO)?;
        Ok((&*base).read32(QUPV3_HW_VER_REG))
    }

    /// The protocol the engine's firmware implements
    /// (`geni_se_read_proto`): `GENI_SE_I2C`, `GENI_SE_UART`, ...
    pub fn read_proto(&self) -> Result<u32> {
        Ok((self.readl(GENI_FW_REVISION_RO)? & FW_REV_PROTOCOL_MSK) >> FW_REV_PROTOCOL_SHFT)
    }

    /// Start a command on the primary sequencer (`geni_se_setup_m_cmd`).
    pub fn setup_m_cmd(&self, cmd: u32, params: u32) -> Result {
        self.writel(
            (cmd << M_OPCODE_SHFT) | (params & M_PARAMS_MSK),
            SE_GENI_M_CMD0,
        )
    }

    /// Start a command on the secondary sequencer (`geni_se_setup_s_cmd`).
    pub fn setup_s_cmd(&self, cmd: u32, params: u32) -> Result {
        let s_cmd = self.readl(SE_GENI_S_CMD0)? & !(S_OPCODE_MSK | S_PARAMS_MSK);
        self.writel(
            s_cmd | (cmd << S_OPCODE_SHFT) | (params & S_PARAMS_MSK),
            SE_GENI_S_CMD0,
        )
    }

    /// Cancel the primary sequencer's command (`geni_se_cancel_m_cmd`).
    pub fn cancel_m_cmd(&self) -> Result {
        self.writel(M_GENI_CMD_CANCEL, SE_GENI_M_CMD_CTRL_REG)
    }

    /// Cancel the secondary sequencer's command.
    pub fn cancel_s_cmd(&self) -> Result {
        self.writel(S_GENI_CMD_CANCEL, SE_GENI_S_CMD_CTRL_REG)
    }

    /// Abort the primary sequencer's command (`geni_se_abort_m_cmd`).
    pub fn abort_m_cmd(&self) -> Result {
        self.writel(M_GENI_CMD_ABORT, SE_GENI_M_CMD_CTRL_REG)
    }

    /// Abort the secondary sequencer's command.
    pub fn abort_s_cmd(&self) -> Result {
        self.writel(S_GENI_CMD_ABORT, SE_GENI_S_CMD_CTRL_REG)
    }

    /// The FIFO depth mask for this QUP's version.
    fn fifo_depth_mask(&self) -> Result<u32> {
        let version = self.get_qup_hw_version()?;
        let (major, minor) = (
            geni_se_version_major(version),
            geni_se_version_minor(version),
        );
        Ok(if (major == 3 && minor >= 10) || major > 3 {
            FIFO_DEPTH_MSK_256_BYTES
        } else {
            FIFO_DEPTH_MSK
        })
    }

    /// The transmit FIFO's depth in words (`geni_se_get_tx_fifo_depth`).
    pub fn get_tx_fifo_depth(&self) -> Result<u32> {
        let mask = self.fifo_depth_mask()?;
        Ok((self.readl(SE_HW_PARAM_0)? & mask) >> FIFO_DEPTH_SHFT)
    }

    /// The transmit FIFO's width in bits (`geni_se_get_tx_fifo_width`).
    pub fn get_tx_fifo_width(&self) -> Result<u32> {
        Ok((self.readl(SE_HW_PARAM_0)? & TX_FIFO_WIDTH_MSK) >> TX_FIFO_WIDTH_SHFT)
    }

    /// The receive FIFO's depth in words (`geni_se_get_rx_fifo_depth`).
    pub fn get_rx_fifo_depth(&self) -> Result<u32> {
        let mask = self.fifo_depth_mask()?;
        Ok((self.readl(SE_HW_PARAM_1)? & mask) >> FIFO_DEPTH_SHFT)
    }

    /// `geni_se_irq_clear`.
    fn irq_clear(&self) -> Result {
        self.writel(0, SE_GSI_EVENT_EN)?;
        self.writel(0xffff_ffff, SE_GENI_M_IRQ_CLEAR)?;
        self.writel(0xffff_ffff, SE_GENI_S_IRQ_CLEAR)?;
        self.writel(0xffff_ffff, SE_DMA_TX_IRQ_CLR)?;
        self.writel(0xffff_ffff, SE_DMA_RX_IRQ_CLR)?;
        self.writel(0xffff_ffff, SE_IRQ_EN)
    }

    /// `geni_se_io_init`.
    fn io_init(&self) -> Result {
        let (_, val) = self.modify(SE_GENI_CGC_CTRL, 0, DEFAULT_CGC_EN)?;
        self.writel(val, SE_GENI_CGC_CTRL)?;
        let (_, val) = self.modify(
            SE_DMA_GENERAL_CFG,
            0,
            AHB_SEC_SLV_CLK_CGC_ON | DMA_AHB_SLV_CLK_CGC_ON | DMA_TX_CLK_CGC_ON | DMA_RX_CLK_CGC_ON,
        )?;
        self.writel(val, SE_DMA_GENERAL_CFG)?;
        self.writel(DEFAULT_IO_OUTPUT_CTRL_MSK, GENI_OUTPUT_CTRL)?;
        self.writel(FORCE_DEFAULT, GENI_FORCE_DEFAULT_REG)
    }

    /// `geni_se_io_set_mode`.
    fn io_set_mode(&self) -> Result {
        let (_, val) = self.modify(
            SE_IRQ_EN,
            0,
            GENI_M_IRQ_EN | GENI_S_IRQ_EN | DMA_TX_IRQ_EN | DMA_RX_IRQ_EN,
        )?;
        self.writel(val, SE_IRQ_EN)?;
        let (_, val) = self.modify(SE_GENI_DMA_MODE_EN, GENI_DMA_MODE_EN, 0)?;
        self.writel(val, SE_GENI_DMA_MODE_EN)?;
        self.writel(0, SE_GSI_EVENT_EN)
    }

    /// Set the engine up (`geni_se_init`): interrupts cleared, clock
    /// gating and outputs to their defaults, FIFO mode, the receive
    /// watermark and ready-for-receive watermark (in FIFO words), and the
    /// common interrupts enabled.
    pub fn init(&self, rx_wm: u32, rx_rfr: u32) -> Result {
        self.irq_clear()?;
        self.io_init()?;
        self.io_set_mode()?;
        self.writel(rx_wm, SE_GENI_RX_WATERMARK_REG)?;
        self.writel(rx_rfr, SE_GENI_RX_RFR_WATERMARK_REG)?;
        let (_, val) = self.modify(SE_GENI_M_IRQ_EN, 0, M_COMMON_GENI_M_IRQ_EN)?;
        self.writel(val, SE_GENI_M_IRQ_EN)?;
        let (_, val) = self.modify(SE_GENI_S_IRQ_EN, 0, S_COMMON_GENI_S_IRQ_EN)?;
        self.writel(val, SE_GENI_S_IRQ_EN)
    }

    /// `geni_se_select_fifo_mode`.
    fn select_fifo_mode(&self) -> Result {
        let proto = self.read_proto()?;
        self.irq_clear()?;
        // The UART driver manages its interrupts itself; the others use
        // the primary sequencer alone.
        if proto != GENI_SE_UART {
            let (old, new) = self.modify(
                SE_GENI_M_IRQ_EN,
                0,
                M_CMD_DONE_EN | M_TX_FIFO_WATERMARK_EN | M_RX_FIFO_WATERMARK_EN | M_RX_FIFO_LAST_EN,
            )?;
            if new != old {
                self.writel(new, SE_GENI_M_IRQ_EN)?;
            }
        }
        let (old, new) = self.modify(SE_GENI_DMA_MODE_EN, GENI_DMA_MODE_EN, 0)?;
        if new != old {
            self.writel(new, SE_GENI_DMA_MODE_EN)?;
        }
        Ok(())
    }

    /// `geni_se_select_dma_mode`.
    fn select_dma_mode(&self) -> Result {
        let proto = self.read_proto()?;
        self.irq_clear()?;
        if proto != GENI_SE_UART {
            let (old, new) = self.modify(
                SE_GENI_M_IRQ_EN,
                M_CMD_DONE_EN | M_TX_FIFO_WATERMARK_EN | M_RX_FIFO_WATERMARK_EN | M_RX_FIFO_LAST_EN,
                0,
            )?;
            if new != old {
                self.writel(new, SE_GENI_M_IRQ_EN)?;
            }
        }
        let (old, new) = self.modify(SE_GENI_DMA_MODE_EN, 0, GENI_DMA_MODE_EN)?;
        if new != old {
            self.writel(new, SE_GENI_DMA_MODE_EN)?;
        }
        Ok(())
    }

    /// Select how the engine moves data (`geni_se_select_mode`). The GPI
    /// DMA mode needs a GPI DMA driver, which there is not yet
    /// (`EOPNOTSUPP`).
    pub fn select_mode(&self, mode: XferMode) -> Result {
        match mode {
            XferMode::Fifo => self.select_fifo_mode(),
            XferMode::Dma => self.select_dma_mode(),
            XferMode::GpiDma => Err(EOPNOTSUPP),
        }
    }

    /// Whether the engine can do DMA: an IOMMU confines its wrapper.
    pub fn dma_available(&self) -> bool {
        self.wrapper.dma.is_some()
    }

    /// Point the engine's transmit DMA at `len` bytes at `iova` and start
    /// it (`geni_se_tx_init_dma`).
    pub fn tx_init_dma(&self, iova: DmaAddress, len: usize) -> Result {
        self.writel(
            GENI_SE_DMA_DONE_EN | GENI_SE_DMA_EOT_EN | GENI_SE_DMA_AHB_ERR_EN,
            SE_DMA_TX_IRQ_EN_SET,
        )?;
        self.writel(iova as u32, SE_DMA_TX_PTR_L)?;
        self.writel((iova >> 32) as u32, SE_DMA_TX_PTR_H)?;
        self.writel(GENI_SE_DMA_EOT_BUF, SE_DMA_TX_ATTR)?;
        self.writel(u32::try_from(len).map_err(|_| EINVAL)?, SE_DMA_TX_LEN)
    }

    /// Copy `buf` where the engine reaches it and start sending it
    /// (`geni_se_tx_dma_prep`). `EINVAL` without DMA.
    pub fn tx_dma_prep(&self, buf: &[u8]) -> Result<GeniDma> {
        let dma = self.wrapper.dma.as_ref().ok_or(EINVAL)?;
        let buffer = dma.zeroed_slice::<u8>(buf.len()).map_err(|_| EIO)?;
        buffer.write_slice(0, buf)?;
        self.tx_init_dma(buffer.dma_address(), buf.len())?;
        Ok(GeniDma { buffer })
    }

    /// Point the engine's receive DMA at `len` bytes at `iova` and start
    /// it (`geni_se_rx_init_dma`).
    pub fn rx_init_dma(&self, iova: DmaAddress, len: usize) -> Result {
        self.writel(
            GENI_SE_DMA_DONE_EN | GENI_SE_DMA_EOT_EN | GENI_SE_DMA_AHB_ERR_EN,
            SE_DMA_RX_IRQ_EN_SET,
        )?;
        self.writel(iova as u32, SE_DMA_RX_PTR_L)?;
        self.writel((iova >> 32) as u32, SE_DMA_RX_PTR_H)?;
        // Receive has no end-of-transfer buffer type.
        self.writel(0, SE_DMA_RX_ATTR)?;
        self.writel(u32::try_from(len).map_err(|_| EINVAL)?, SE_DMA_RX_LEN)
    }

    /// Give the engine `len` bytes to receive into and start it
    /// (`geni_se_rx_dma_prep`); [`GeniDma::copy_to`] reads them once the
    /// transfer is over. `EINVAL` without DMA.
    pub fn rx_dma_prep(&self, len: usize) -> Result<GeniDma> {
        let dma = self.wrapper.dma.as_ref().ok_or(EINVAL)?;
        let buffer = dma.zeroed_slice::<u8>(len).map_err(|_| EIO)?;
        self.rx_init_dma(buffer.dma_address(), len)?;
        Ok(GeniDma { buffer })
    }

    /// `len` zeroed bytes where the engine's DMA reaches them, for a
    /// buffer kept and reused (Linux's `dma_map_single` of a buffer on
    /// `wrapper->dev`); touches no register. `EINVAL` without DMA.
    pub fn alloc_dma(&self, len: usize) -> Result<GeniDma> {
        let dma = self.wrapper.dma.as_ref().ok_or(EINVAL)?;
        let buffer = dma.zeroed_slice::<u8>(len).map_err(|_| EIO)?;
        Ok(GeniDma { buffer })
    }

    /// Let go of a transmit buffer (`geni_se_tx_dma_unprep`). The engine
    /// must be done with it; if it is not, its requests fault.
    pub fn tx_dma_unprep(&self, dma: GeniDma) {
        drop(dma);
    }

    /// Let go of a receive buffer (`geni_se_rx_dma_unprep`), as above.
    pub fn rx_dma_unprep(&self, dma: GeniDma) {
        drop(dma);
    }

    /// Configure how words are packed into FIFO entries
    /// (`geni_se_config_packing`): `bpw` bits per word, `pack_words`
    /// words per entry, most significant bit first or not, for transmit
    /// and/or receive. Bad combinations change nothing, as in Linux.
    pub fn config_packing(
        &self,
        bpw: u32,
        pack_words: u32,
        msb_to_lsb: bool,
        tx_cfg: bool,
        rx_cfg: bool,
    ) -> Result {
        let Some((cfg0, cfg1)) = packing_cfg(bpw, pack_words, msb_to_lsb) else {
            return Ok(());
        };
        if tx_cfg {
            self.writel(cfg0, SE_GENI_TX_PACKING_CFG0)?;
            self.writel(cfg1, SE_GENI_TX_PACKING_CFG1)?;
        }
        if rx_cfg {
            self.writel(cfg0, SE_GENI_RX_PACKING_CFG0)?;
            self.writel(cfg1, SE_GENI_RX_PACKING_CFG1)?;
        }
        // Words per FIFO entry: 0 is 4x8, 1 is 2x16, 2 is 1x32.
        if pack_words != 0 || bpw == 32 {
            self.writel(bpw / 16, SE_GENI_BYTE_GRAN)?;
        }
        Ok(())
    }

    /// Turn the engine's resources on (`geni_se_resources_on`): the
    /// wrapper's clocks, the engine's, and its core clock. Register
    /// access works from then on. Nothing happens if they are on.
    pub fn resources_on(&self) -> Result {
        let _switching = self.switching.lock();
        if *self.powered.lock() {
            return Ok(());
        }
        self.wrapper.clks_on()?;
        if let Err(error) = self.clk.prepare_enable() {
            self.wrapper.clks_off();
            return Err(error);
        }
        if let Err(error) = self.core_clk.prepare_enable() {
            self.clk.disable_unprepare();
            self.wrapper.clks_off();
            return Err(error);
        }
        *self.powered.lock() = true;
        Ok(())
    }

    /// Turn them off again (`geni_se_resources_off`): the performance
    /// vote first, then the clocks; register access is refused from then
    /// on. Nothing happens if they are off.
    pub fn resources_off(&self) {
        let _switching = self.switching.lock();
        {
            let mut powered = self.powered.lock();
            if !*powered {
                return;
            }
            // No access is under way: each holds this lock.
            *powered = false;
        }
        if let Some((table, _)) = &self.opp {
            let _ = table.set_rate(Hertz(0));
        }
        self.clk.disable_unprepare();
        self.wrapper.clks_off();
        self.core_clk.disable_unprepare();
    }

    /// The rates the engine's clock can run at, lowest first
    /// (`geni_se_clk_tbl_get`): the clock is asked to round each rate
    /// above the last.
    pub fn clk_tbl_get(&self) -> Vec<u64> {
        if let Some(table) = self.clk_perf_tbl.lock().as_ref() {
            return table.clone();
        }
        let mut table: Vec<u64> = Vec::new();
        let mut freq = 0u64;
        for index in 0..MAX_CLK_PERF_LEVEL {
            freq = self.clk.round_rate(Hertz((freq + 1) as _)).as_hz();
            if freq == 0 || (index > 0 && table.last() == Some(&freq)) {
                break;
            }
            table.push(freq);
        }
        *self.clk_perf_tbl.lock() = Some(table.clone());
        table
    }

    /// The clock level that serves `req_freq` best
    /// (`geni_se_clk_freq_match`): its index in [`clk_tbl_get`]'s table
    /// and its rate, which divided by a whole number gives `req_freq`
    /// exactly, or (unless `exact`, else `ENOKEY`) the closest rate below
    /// it.
    ///
    /// [`clk_tbl_get`]: GeniSe::clk_tbl_get
    pub fn clk_freq_match(&self, req_freq: u64, exact: bool) -> Result<(u32, u64)> {
        let table = self.clk_tbl_get();
        clk_freq_match(&table, req_freq, exact)
    }

    /// Whether the engine has an OPP table (Linux's `has_opp`).
    pub fn has_opp(&self) -> bool {
        self.opp.is_some()
    }

    /// Set the engine's clock to `rate` (`dev_pm_opp_set_rate`): through
    /// its OPP table if it has one, which votes for the CX rail's level
    /// the rate needs, else the clock alone.
    pub fn set_rate(&self, rate: u64) -> Result {
        match &self.opp {
            Some((table, _)) => table.set_rate(Hertz(rate as _)),
            None => self.clk.set_rate(Hertz(rate as _)),
        }
    }
}

impl Drop for GeniSe {
    fn drop(&mut self) {
        self.resources_off();
    }
}

/// The engines' OPP configuration: the clock's name, nothing else.
#[derive(Default)]
struct OppConfig;

#[vtable]
impl opp::ConfigOps for OppConfig {}

/// `geni_se_clk_freq_match` over `table`.
pub fn clk_freq_match(table: &[u64], req_freq: u64, exact: bool) -> Result<(u32, u64)> {
    if table.is_empty() || req_freq == 0 {
        return Err(EINVAL);
    }
    let mut best: Option<(u32, u64, u64)> = None;
    for (index, &rate) in table.iter().enumerate() {
        let divider = rate.div_ceil(req_freq);
        let delta = req_freq - rate / divider;
        if best.is_none_or(|(_, _, best_delta)| delta < best_delta) {
            if delta == 0 {
                return Ok((index as u32, rate));
            }
            best = Some((index as u32, rate, delta));
        }
    }
    match best {
        Some((index, rate, _)) if !exact => Ok((index, rate)),
        _ => Err(ENOKEY),
    }
}

/// The two packing configuration words for `bpw` bits per word,
/// `pack_words` words per FIFO entry, in the given bit order; `None` for
/// a combination that does not fit four packing vectors.
pub fn packing_cfg(bpw: u32, pack_words: u32, msb_to_lsb: bool) -> Option<(u32, u32)> {
    const NUM_PACKING_VECTORS: usize = 4;
    const PACKING_START_SHIFT: u32 = 5;
    const PACKING_DIR_SHIFT: u32 = 4;
    const PACKING_LEN_SHIFT: u32 = 1;
    const PACKING_STOP_BIT: u32 = 1;
    const PACKING_VECTOR_SHIFT: u32 = 10;
    const BITS_PER_BYTE: i32 = 8;

    let bpw = i32::try_from(bpw).ok()?;
    let pack_words = i32::try_from(pack_words).ok()?;
    let idx_start = if msb_to_lsb { bpw - 1 } else { 0 };
    let idx_delta = if msb_to_lsb {
        -BITS_PER_BYTE
    } else {
        BITS_PER_BYTE
    };
    let ceil_bpw = (bpw + BITS_PER_BYTE - 1) / BITS_PER_BYTE * BITS_PER_BYTE;
    let iter = ceil_bpw.checked_mul(pack_words)? / BITS_PER_BYTE;
    if iter <= 0 || iter as usize > NUM_PACKING_VECTORS || bpw <= 0 {
        return None;
    }
    let mut cfg = [0u32; NUM_PACKING_VECTORS];
    let mut temp_bpw = bpw;
    let mut idx = idx_start;
    for (i, vector) in cfg.iter_mut().enumerate().take(iter as usize) {
        let len = temp_bpw.min(BITS_PER_BYTE) - 1;
        *vector = (idx as u32) << PACKING_START_SHIFT
            | u32::from(msb_to_lsb) << PACKING_DIR_SHIFT
            | (len as u32) << PACKING_LEN_SHIFT;
        if temp_bpw <= BITS_PER_BYTE {
            idx = (i as i32 + 1) * BITS_PER_BYTE + idx_start;
            temp_bpw = bpw;
        } else {
            idx += idx_delta;
            temp_bpw -= BITS_PER_BYTE;
        }
    }
    cfg[iter as usize - 1] |= PACKING_STOP_BIT;
    Some((
        cfg[0] | cfg[1] << PACKING_VECTOR_SHIFT,
        cfg[2] | cfg[3] << PACKING_VECTOR_SHIFT,
    ))
}

/// The wrapper's driver.
struct GeniSeQup;

kernel::of_device_table!(
    GENI_SE_DT_MATCH,
    (),
    [(of::DeviceId::new(c"qcom,geni-se-qup"), ())]
);

impl platform::Driver for GeniSeQup {
    type IdInfo = ();
    type Data<'bound> = Arc<GeniWrapper>;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&GENI_SE_DT_MATCH);

    /// `geni_se_probe`: the registers and the clocks, shared with the
    /// engines, then a device for each engine.
    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<Arc<GeniWrapper>, Error> + 'bound {
        let dev = pdev.as_ref();
        let base = pdev
            .io_request_by_index(0)
            .ok_or(ENODEV)?
            .iomap_sized::<WRAPPER_SIZE>()?
            .into_devres()?;
        let mut clks = Vec::new();
        for name in [c"m-ahb", c"s-ahb"] {
            clks.push(Clk::get(dev, Some(name)).inspect_err(|error| {
                if *error != EPROBE_DEFER {
                    dev_err!(dev, "Err getting clks {:?}\n", error);
                }
            })?);
        }
        // Linux sets no mask: the default 32 bits.
        let dma = kernel::dma::DmaDevice::new(dev).ok();
        let wrapper = Arc::new(GeniWrapper { base, clks, dma });
        dev.share(wrapper.clone());
        pdev.populate_children()?;
        Ok(wrapper)
    }
}

kernel::module_platform_driver! {
    type: GeniSeQup,
    name: "geni_se_qup",
    authors: ["The Linux Foundation"],
    description: "GENI Serial Engine Driver",
    license: "GPL v2",
}
