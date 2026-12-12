// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2017-2018, The Linux Foundation. All rights reserved.

// Translated from Linux 7.3.5's drivers/i2c/busses/i2c-qcom-geni.c
// (GPL-2.0), onto kestrel-rfl.

//! The I2C controller of Qualcomm's QUP serial engines (`qcom,geni-i2c`).
//!
//! An engine loaded with the I2C firmware runs one message per command:
//! the driver writes the length and a read or write command with the
//! target's address, then moves the bytes through the engine's FIFOs from
//! its interrupt handler, four to a FIFO word, until the engine says the
//! command is done.
//!
//! Unlike Linux, the handler never touches the caller's buffers: it works
//! on a copy the current message owns, which goes back to the caller once
//! the message is done (the handler runs in a task of its own and cannot
//! borrow from the transfer).
//!
//! Messages of 32 bytes or more go through the engine's own DMA, as in
//! Linux, when an IOMMU confines the QUP wrapper; the rest, and all of
//! them without an IOMMU, through the FIFOs.
//!
//! Left out, with what they wait for: the GPI DMA mode (a GPI DMA
//! driver; an engine whose FIFO interface is disabled, which only GPI can
//! drive, is refused); runtime PM (the
//! engine's clocks stay on while it is bound) and system sleep; the
//! interconnect votes; `shutdown` (no device shutdown hooks yet); the
//! I2C master hub and SA8255P variants; ACPI.

use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use kernel::device::Core;
use kernel::i2c::{
    AdapterRegistration, Algorithm, I2C_FUNC_I2C, I2C_FUNC_SMBUS_EMUL, I2C_FUNC_SMBUS_QUICK,
    I2C_M_RD, I2C_MAX_FAST_MODE_FREQ, I2C_MAX_FAST_MODE_PLUS_FREQ, I2C_MAX_STANDARD_MODE_FREQ,
    I2cMsg,
};
use kernel::irq::{self, IrqReturn};
use kernel::prelude::*;
use kernel::sync::{Completion, SpinLock};
use kernel::time::Delta;
use kernel::{of, platform};
use kestrel_qcom_soc::qcom_geni_se::*;

const SE_I2C_TX_TRANS_LEN: usize = 0x26c;
const SE_I2C_RX_TRANS_LEN: usize = 0x270;
const SE_I2C_SCL_COUNTERS: usize = 0x278;

// M_CMD opcodes for I2C.
const I2C_WRITE: u32 = 0x1;
const I2C_READ: u32 = 0x2;
// M_CMD parameters for I2C.
const STOP_STRETCH: u32 = 1 << 2;
const SLV_ADDR_MSK: u32 = 0x7f << 9;
const SLV_ADDR_SHFT: u32 = 9;
// SE_I2C_SCL_COUNTERS fields.
const HIGH_COUNTER_SHFT: u32 = 20;
const LOW_COUNTER_SHFT: u32 = 10;

/// What went wrong, Linux's `enum geni_i2c_err_code`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ErrCode {
    GpIrq0,
    AddrNack,
    DataNack,
    BusProto,
    ArbLost,
    GeniOverrun,
    GeniIllegalCmd,
    GeniAbortDone,
    GeniTimeout,
}

impl ErrCode {
    /// The error a transfer returns for it, and the message Linux logs
    /// (`gi2c_log`).
    fn log(self) -> (Error, &'static str) {
        match self {
            ErrCode::GpIrq0 => (EIO, "Unknown I2C err GP_IRQ0"),
            ErrCode::AddrNack => (
                ENXIO,
                "NACK: target device unresponsive, check its power/reset-ln",
            ),
            ErrCode::DataNack => (EIO, "Data NACK: TX transfer NACK"),
            ErrCode::BusProto => (EPROTO, "Bus proto err, noisy/unexpected start/stop"),
            ErrCode::ArbLost => (EAGAIN, "Bus arbitration lost, clock line undriveable"),
            ErrCode::GeniOverrun => (EIO, "Cmd overrun, check GENI cmd-state machine"),
            ErrCode::GeniIllegalCmd => (EIO, "Illegal cmd, check GENI cmd-state machine"),
            ErrCode::GeniAbortDone => (ETIMEDOUT, "Abort after timeout successful"),
            ErrCode::GeniTimeout => (ETIMEDOUT, "I2C TXN timed out"),
        }
    }
}

/// The DMA engine's errors that end a message:
/// `(BIT(ADDR_NACK) | BIT(BUS_PROTO) | BIT(ARB_LOST)) << 5`.
const DM_I2C_CB_ERR: u32 = ((1 << 1) | (1 << 4) | (1 << 5)) << 5;
/// Messages shorter than this go through the FIFOs
/// (`i2c_get_dma_safe_msg_buf(msg, 32)`).
const DMA_THRESHOLD: usize = 32;

const XFER_TIMEOUT: Delta = Delta::from_secs(1);
/// Linux waits `HZ` jiffies for a DMA state machine reset.
const RST_TIMEOUT: Delta = Delta::from_secs(1);
const ABORT_TIMEOUT: Delta = Delta::from_secs(1);
/// Linux waits `msecs_to_jiffies(HZ)`: HZ milliseconds, 250 at arm64's
/// usual HZ.
const CANCEL_TIMEOUT: Delta = Delta::from_millis(250);

const GENI_SE_CLK_32MHZ: u64 = 32_000_000;
const GENI_SE_CLK_19P2MHZ: u64 = 19_200_000;

/// An SCL rate's divider and counters, Linux's `struct geni_i2c_clk_fld`.
///
/// The hardware times SCL as `t_high = t_high_cnt * clk_div /
/// source_clock`, likewise `t_low` and the full cycle `t_cycle`; the
/// firmware adds a few cycles, which keeps the periods within the
/// specification's limits.
#[derive(Debug, PartialEq, Eq)]
pub struct GeniI2cClkFld {
    pub clk_freq_out: u32,
    pub clk_div: u8,
    pub t_high_cnt: u8,
    pub t_low_cnt: u8,
    pub t_cycle_cnt: u8,
}

const fn fld(clk_freq_out: u32, clk_div: u8, high: u8, low: u8, cycle: u8) -> GeniI2cClkFld {
    GeniI2cClkFld {
        clk_freq_out,
        clk_div,
        t_high_cnt: high,
        t_low_cnt: low,
        t_cycle_cnt: cycle,
    }
}

/// With a 19.2 MHz source clock.
static GENI_I2C_CLK_MAP_19P2MHZ: [GeniI2cClkFld; 3] = [
    fld(I2C_MAX_STANDARD_MODE_FREQ, 7, 10, 12, 26),
    fld(I2C_MAX_FAST_MODE_FREQ, 2, 5, 11, 22),
    fld(I2C_MAX_FAST_MODE_PLUS_FREQ, 1, 2, 8, 18),
];

/// With a 32 MHz source clock.
static GENI_I2C_CLK_MAP_32MHZ: [GeniI2cClkFld; 3] = [
    fld(I2C_MAX_STANDARD_MODE_FREQ, 12, 9, 10, 26),
    fld(I2C_MAX_FAST_MODE_FREQ, 4, 3, 9, 19),
    fld(I2C_MAX_FAST_MODE_PLUS_FREQ, 2, 3, 5, 15),
];

/// The settings for an SCL rate of `clk_freq_out` from a source clock at
/// `source` Hz: 32 MHz if the clock already runs at it, else 19.2 MHz
/// (preferring 32 MHz merely because the clock can run at it breaks
/// transfers on some boards, Linux notes). `None` for a rate neither map
/// has.
pub fn clk_fld_for(source: u64, clk_freq_out: u32) -> (u64, Option<&'static GeniI2cClkFld>) {
    let (req_freq, map) = if source == GENI_SE_CLK_32MHZ {
        (GENI_SE_CLK_32MHZ, &GENI_I2C_CLK_MAP_32MHZ)
    } else {
        (GENI_SE_CLK_19P2MHZ, &GENI_I2C_CLK_MAP_19P2MHZ)
    };
    (
        req_freq,
        map.iter().find(|fld| fld.clk_freq_out == clk_freq_out),
    )
}

/// The message being transferred: a copy the interrupt handler fills or
/// drains.
struct CurMsg {
    flags: u16,
    buf: Vec<u8>,
    cur_wr: usize,
    cur_rd: usize,
}

/// What the transfer and the interrupt handler share.
struct XferState {
    cur: Option<CurMsg>,
    err: Option<Error>,
}

/// An I2C engine, Linux's `struct geni_i2c_dev`.
pub struct GeniI2cDev {
    se: GeniSe,
    tx_wm: u32,
    clk_freq_out: u32,
    clk_fld: &'static GeniI2cClkFld,
    clk_idx: u32,
    /// No DMA: no IOMMU confines the wrapper.
    no_dma: bool,
    lock: SpinLock<XferState>,
    done: Completion,
    abort_done: Completion,
    cancel_done: Completion,
    tx_reset_done: Completion,
    rx_reset_done: Completion,
}

impl GeniI2cDev {
    /// `geni_i2c_err`: record the first error of a message and log it.
    fn err(&self, state: &mut XferState, code: ErrCode) {
        let (error, msg) = code.log();
        if state.err.is_none() {
            state.err = Some(error);
        }
        let dev = self.se.dev();
        if let Some(cur) = &state.cur {
            dev_dbg!(dev, "len:{}, RD/WR:{}\n", cur.buf.len(), cur.flags);
        }
        match code {
            ErrCode::GeniAbortDone
            | ErrCode::AddrNack
            | ErrCode::DataNack
            | ErrCode::GeniTimeout => dev_dbg!(dev, "{}\n", msg),
            _ => {
                dev_err!(dev, "{}\n", msg);
                self.err_misc();
            }
        }
    }

    /// `geni_i2c_err_misc`: the engine's state, for debugging.
    fn err_misc(&self) {
        let read = |offset| self.se.readl(offset).unwrap_or(0);
        dev_dbg!(
            self.se.dev(),
            "tx_stat:{:#x}, rx_stat:{:#x}, irq-stat:{:#x}\n",
            read(SE_GENI_TX_FIFO_STATUS),
            read(SE_GENI_RX_FIFO_STATUS),
            read(SE_GENI_M_IRQ_STATUS)
        );
        dev_dbg!(
            self.se.dev(),
            "m_cmd:{:#x}, geni_status:{:#x}, geni_ios:{:#x}\n",
            read(SE_GENI_M_CMD0),
            read(SE_GENI_STATUS),
            read(SE_GENI_IOS)
        );
    }

    /// `geni_i2c_check_addr_data_nack`: nothing went out after a NACK if
    /// the address was refused.
    fn check_addr_data_nack(&self, state: &mut XferState) {
        if self.se.readl(SE_GENI_M_GP_LENGTH).unwrap_or(0) == 0 {
            self.err(state, ErrCode::AddrNack);
        } else if state
            .cur
            .as_ref()
            .is_some_and(|cur| cur.flags & I2C_M_RD == 0)
        {
            self.err(state, ErrCode::DataNack);
        }
    }

    /// Program the SCL rate (`qcom_geni_i2c_conf`).
    fn conf(&self) -> Result {
        let itr = self.clk_fld;
        self.se.writel(self.clk_idx, SE_GENI_CLK_SEL)?;
        let val = (u32::from(itr.clk_div) << CLK_DIV_SHFT) | SER_CLK_EN;
        self.se.writel(val, GENI_SER_M_CLK_CFG)?;
        let val = u32::from(itr.t_high_cnt) << HIGH_COUNTER_SHFT
            | u32::from(itr.t_low_cnt) << LOW_COUNTER_SHFT
            | u32::from(itr.t_cycle_cnt);
        self.se.writel(val, SE_I2C_SCL_COUNTERS)
    }

    /// `geni_i2c_abort_xfer`.
    fn abort_xfer(&self) {
        self.abort_done.reinit();
        {
            let _state = self.lock.lock();
            let _ = self.se.abort_m_cmd();
        }
        if !self.abort_done.wait_for_completion_timeout(ABORT_TIMEOUT) {
            dev_err!(self.se.dev(), "Timeout abort_m_cmd\n");
        }
    }

    /// `geni_i2c_cancel_xfer`: stop the command; abort it if it does not
    /// stop.
    fn cancel_xfer(&self) {
        self.cancel_done.reinit();
        {
            let mut state = self.lock.lock();
            if state.err.is_none() {
                self.err(&mut state, ErrCode::GeniTimeout);
            }
            state.cur = None;
            let _ = self.se.cancel_m_cmd();
        }
        if !self.cancel_done.wait_for_completion_timeout(CANCEL_TIMEOUT) {
            dev_err!(self.se.dev(), "Timeout cancel_m_cmd\n");
            self.abort_xfer();
        }
    }

    /// Wait for the message's command and give its error
    /// (`geni_i2c_rx_one_msg` and `geni_i2c_tx_one_msg` after the
    /// command is issued).
    fn wait_one_msg(&self) -> Result {
        let done = self.done.wait_for_completion_timeout(XFER_TIMEOUT);
        let err = self.lock.lock().err;
        if !done || err.is_some_and(|err| err != ENXIO) {
            self.cancel_xfer();
        }
        match self.lock.lock().err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// `geni_i2c_rx_fsm_rst`.
    fn rx_fsm_rst(&self) {
        self.rx_reset_done.reinit();
        let _ = self.se.writel(1, SE_DMA_RX_FSM_RST);
        if !self.rx_reset_done.wait_for_completion_timeout(RST_TIMEOUT) {
            dev_err!(self.se.dev(), "Timeout resetting RX_FSM\n");
        }
    }

    /// `geni_i2c_tx_fsm_rst`.
    fn tx_fsm_rst(&self) {
        self.tx_reset_done.reinit();
        let _ = self.se.writel(1, SE_DMA_TX_FSM_RST);
        if !self.tx_reset_done.wait_for_completion_timeout(RST_TIMEOUT) {
            dev_err!(self.se.dev(), "Timeout resetting TX_FSM\n");
        }
    }

    /// Whether a message of `len` bytes goes through DMA.
    fn use_dma(&self, len: usize) -> bool {
        !self.no_dma && len >= DMA_THRESHOLD
    }

    /// `geni_i2c_rx_one_msg`, with `geni_i2c_rx_msg_cleanup`. Returns what
    /// the DMA read, if the message went through DMA; otherwise the
    /// interrupt handler filled the current message's copy.
    fn rx_one_msg(&self, len: usize, m_param: u32) -> Result<Option<Vec<u8>>> {
        let dma = self.use_dma(len);
        self.se
            .select_mode(if dma { XferMode::Dma } else { XferMode::Fifo })?;
        self.se
            .writel(u32::try_from(len).map_err(|_| EINVAL)?, SE_I2C_RX_TRANS_LEN)?;
        self.se.setup_m_cmd(I2C_READ, m_param)?;
        let buffer = if dma {
            match self.se.rx_dma_prep(len) {
                Ok(buffer) => Some(buffer),
                Err(_) => {
                    self.se.select_mode(XferMode::Fifo)?;
                    None
                }
            }
        } else {
            None
        };
        let result = self.wait_one_msg();
        let Some(buffer) = buffer else {
            return result.map(|()| None);
        };
        if result.is_err_and(|err| err != ENXIO) {
            self.rx_fsm_rst();
        }
        let mut data = vec![0; len];
        if result.is_ok() {
            buffer.copy_to(&mut data)?;
        }
        self.se.rx_dma_unprep(buffer);
        result.map(|()| Some(data))
    }

    /// `geni_i2c_tx_one_msg`, with `geni_i2c_tx_msg_cleanup`.
    fn tx_one_msg(&self, data: &[u8], m_param: u32) -> Result {
        let dma = self.use_dma(data.len());
        self.se
            .select_mode(if dma { XferMode::Dma } else { XferMode::Fifo })?;
        self.se.writel(
            u32::try_from(data.len()).map_err(|_| EINVAL)?,
            SE_I2C_TX_TRANS_LEN,
        )?;
        self.se.setup_m_cmd(I2C_WRITE, m_param)?;
        let buffer = if dma {
            match self.se.tx_dma_prep(data) {
                Ok(buffer) => Some(buffer),
                Err(_) => {
                    self.se.select_mode(XferMode::Fifo)?;
                    None
                }
            }
        } else {
            None
        };
        if buffer.is_none() {
            // The transmit watermark interrupt asks for the bytes.
            self.se.writel(1, SE_GENI_TX_WATERMARK_REG)?;
        }
        let result = self.wait_one_msg();
        if let Some(buffer) = buffer {
            if result.is_err_and(|err| err != ENXIO) {
                self.tx_fsm_rst();
            }
            self.se.tx_dma_unprep(buffer);
        }
        result
    }

    /// `geni_i2c_fifo_xfer`: the messages one by one, each but the last
    /// ending with the bus held (a repeated start follows).
    fn fifo_xfer(&self, msgs: &mut [I2cMsg<'_>]) -> Result<usize> {
        let num = msgs.len();
        for (i, msg) in msgs.iter_mut().enumerate() {
            let mut m_param = if i < num - 1 { STOP_STRETCH } else { 0 };
            m_param |= (u32::from(msg.addr) << SLV_ADDR_SHFT) & SLV_ADDR_MSK;
            let read = msg.flags & I2C_M_RD != 0;
            let len = msg.data().len();
            {
                let mut state = self.lock.lock();
                state.cur = Some(CurMsg {
                    flags: msg.flags,
                    buf: if read {
                        vec![0; len]
                    } else {
                        msg.data().to_vec()
                    },
                    cur_wr: 0,
                    cur_rd: 0,
                });
                state.err = None;
            }
            self.done.reinit();
            let result = if read {
                self.rx_one_msg(len, m_param)
            } else {
                self.tx_one_msg(msg.data(), m_param).map(|()| None)
            };
            let cur = self.lock.lock().cur.take();
            let dma_read = result?;
            if read {
                match dma_read {
                    Some(data) => msg.data_mut().copy_from_slice(&data),
                    None => {
                        // A cancelled message took its copy with it, and
                        // failed.
                        let cur = cur.ok_or(ETIMEDOUT)?;
                        msg.data_mut().copy_from_slice(&cur.buf);
                    }
                }
            }
        }
        Ok(num)
    }
}

impl Algorithm for GeniI2cDev {
    /// `geni_i2c_xfer`.
    fn xfer(&self, msgs: &mut [I2cMsg<'_>]) -> Result<usize> {
        let result = self.conf().and_then(|()| self.fifo_xfer(msgs));
        let mut state = self.lock.lock();
        state.cur = None;
        state.err = None;
        result
    }

    /// `geni_i2c_func`.
    fn functionality(&self) -> u32 {
        I2C_FUNC_I2C | (I2C_FUNC_SMBUS_EMUL & !I2C_FUNC_SMBUS_QUICK)
    }
}

/// The engine's interrupt handler.
struct GeniI2cIrq(Arc<GeniI2cDev>);

impl irq::Handler for GeniI2cIrq {
    fn handle(&self) -> IrqReturn {
        self.0.irq()
    }
}

impl GeniI2cDev {
    /// `geni_i2c_irq`.
    fn irq(&self) -> IrqReturn {
        let mut state = self.lock.lock();
        let Ok(m_stat) = self.se.readl(SE_GENI_M_IRQ_STATUS) else {
            // The engine is off: not its interrupt.
            return IrqReturn::None;
        };
        let rx_st = self.se.readl(SE_GENI_RX_FIFO_STATUS).unwrap_or(0);
        let dm_tx_st = self.se.readl(SE_DMA_TX_IRQ_STAT).unwrap_or(0);
        let dm_rx_st = self.se.readl(SE_DMA_RX_IRQ_STAT).unwrap_or(0);
        let dma = self.se.readl(SE_GENI_DMA_MODE_EN).unwrap_or(0) != 0;

        if state.cur.is_none()
            || m_stat & (M_CMD_FAILURE_EN | M_CMD_ABORT_EN) != 0
            || dm_rx_st & DM_I2C_CB_ERR != 0
        {
            if m_stat & M_GP_IRQ_1_EN != 0 {
                self.check_addr_data_nack(&mut state);
            }
            if m_stat & M_GP_IRQ_3_EN != 0 {
                self.err(&mut state, ErrCode::BusProto);
            }
            if m_stat & M_GP_IRQ_4_EN != 0 {
                self.err(&mut state, ErrCode::ArbLost);
            }
            if m_stat & M_CMD_OVERRUN_EN != 0 {
                self.err(&mut state, ErrCode::GeniOverrun);
            }
            if m_stat & M_ILLEGAL_CMD_EN != 0 {
                self.err(&mut state, ErrCode::GeniIllegalCmd);
            }
            if m_stat & M_CMD_ABORT_EN != 0 {
                self.err(&mut state, ErrCode::GeniAbortDone);
            }
            if m_stat & M_GP_IRQ_0_EN != 0 {
                self.err(&mut state, ErrCode::GpIrq0);
            }
            // Disable the TX watermark interrupt to stop TX.
            if !dma {
                let _ = self.se.writel(0, SE_GENI_TX_WATERMARK_REG);
            }
        } else if dma {
            dev_dbg!(
                self.se.dev(),
                "i2c dma tx:{:#x}, dma rx:{:#x}\n",
                dm_tx_st,
                dm_rx_st
            );
        } else if let Some(cur) = state.cur.as_mut() {
            if cur.flags & I2C_M_RD != 0
                && m_stat & (M_RX_FIFO_WATERMARK_EN | M_RX_FIFO_LAST_EN) != 0
            {
                let rxcnt = rx_st & RX_FIFO_WC_MSK;
                for _ in 0..rxcnt {
                    let Ok(val) = self.se.readl(SE_GENI_RX_FIFON) else {
                        break;
                    };
                    for byte in val.to_le_bytes() {
                        if cur.cur_rd == cur.buf.len() {
                            break;
                        }
                        cur.buf[cur.cur_rd] = byte;
                        cur.cur_rd += 1;
                    }
                    if cur.cur_rd == cur.buf.len() {
                        break;
                    }
                }
            } else if cur.flags & I2C_M_RD == 0 && m_stat & M_TX_FIFO_WATERMARK_EN != 0 {
                for _ in 0..self.tx_wm {
                    let mut word = [0u8; 4];
                    for byte in &mut word {
                        if cur.cur_wr == cur.buf.len() {
                            break;
                        }
                        *byte = cur.buf[cur.cur_wr];
                        cur.cur_wr += 1;
                    }
                    let _ = self.se.writel(u32::from_le_bytes(word), SE_GENI_TX_FIFON);
                    // All of it is in the FIFO: no more watermark
                    // interrupts.
                    if cur.cur_wr == cur.buf.len() {
                        let _ = self.se.writel(0, SE_GENI_TX_WATERMARK_REG);
                        break;
                    }
                }
            }
        }

        if m_stat != 0 {
            let _ = self.se.writel(m_stat, SE_GENI_M_IRQ_CLEAR);
        }
        if dma && dm_tx_st != 0 {
            let _ = self.se.writel(dm_tx_st, SE_DMA_TX_IRQ_CLR);
        }
        if dma && dm_rx_st != 0 {
            let _ = self.se.writel(dm_rx_st, SE_DMA_RX_IRQ_CLR);
        }
        // An error without the done bit is handled through the timeout.
        if m_stat & M_CMD_DONE_EN != 0 || dm_tx_st & TX_DMA_DONE != 0 || dm_rx_st & RX_DMA_DONE != 0
        {
            self.done.complete();
        }
        if m_stat & M_CMD_CANCEL_EN != 0 {
            self.cancel_done.complete();
        }
        if m_stat & M_CMD_ABORT_EN != 0 {
            self.abort_done.complete();
        }
        if dm_tx_st & TX_RESET_DONE != 0 {
            self.tx_reset_done.complete();
        }
        if dm_rx_st & RX_RESET_DONE != 0 {
            self.rx_reset_done.complete();
        }
        IrqReturn::Handled
    }
}

/// What the driver keeps while bound. Dropped in Linux's order: the
/// adapter (and its clients), the interrupt, then the clocks.
pub struct GeniI2c<'bound> {
    adapter: Option<AdapterRegistration>,
    irq: Option<irq::Registration<'bound, GeniI2cIrq>>,
    gi2c: Arc<GeniI2cDev>,
}

impl Drop for GeniI2c<'_> {
    fn drop(&mut self) {
        self.adapter = None;
        self.irq = None;
        // A client that still holds the adapter gets EIO from now on.
        self.gi2c.se.resources_off();
    }
}

/// `geni_i2c_clk_map_idx`: the source clock's level and the SCL settings.
fn clk_map_idx(se: &GeniSe, clk_freq_out: u32) -> Result<(u32, &'static GeniI2cClkFld)> {
    let dev = se.dev();
    let (req_freq, clk_fld) = clk_fld_for(se.clk().rate().as_hz(), clk_freq_out);
    let (clk_idx, res_freq) = se.clk_freq_match(req_freq, true).inspect_err(|error| {
        dev_err!(
            dev,
            "Failed to find SE source clock {} Hz: {:?}\n",
            req_freq,
            error
        );
    })?;
    if res_freq != req_freq {
        dev_err!(dev, "Unsupported SE source clock {} Hz\n", res_freq);
        return Err(EINVAL);
    }
    let Some(clk_fld) = clk_fld else {
        dev_err!(
            dev,
            "Unsupported I2C output frequency {} Hz\n",
            clk_freq_out
        );
        return Err(EINVAL);
    };
    dev_dbg!(
        dev,
        "I2C clk selected: freq: {} Hz, clk_idx: {}\n",
        clk_freq_out,
        clk_idx
    );
    Ok((clk_idx, clk_fld))
}

/// `geni_i2c_init`: check the engine runs the I2C firmware with its FIFOs
/// on, and set it up. Returns the transmit watermark.
fn geni_i2c_init(se: &GeniSe) -> Result<u32> {
    let dev = se.dev();
    se.resources_on().inspect_err(|error| {
        dev_err!(dev, "error turning on device :{:?}\n", error);
    })?;
    let proto = se.read_proto()?;
    if proto == GENI_SE_INVALID_PROTO {
        dev_err!(dev, "no firmware loaded, and loading it is not supported\n");
        return Err(ENXIO);
    } else if proto != GENI_SE_I2C {
        dev_err!(dev, "Invalid proto {}\n", proto);
        return Err(ENXIO);
    }
    if se.readl(GENI_IF_DISABLE_RO)? & FIFO_IF_DISABLE != 0 {
        dev_err!(dev, "FIFO disabled: GPI DMA mode is not supported\n");
        return Err(EOPNOTSUPP);
    }
    let tx_depth = se.get_tx_fifo_depth()?;
    if tx_depth == 0 {
        dev_err!(dev, "Invalid TX FIFO depth\n");
        return Err(EINVAL);
    }
    let tx_wm = tx_depth - 1;
    se.init(tx_wm, tx_depth)?;
    se.config_packing(8, 4, true, true, true)?;
    dev_dbg!(dev, "i2c fifo mode. fifo depth:{}\n", tx_depth);
    Ok(tx_wm)
}

struct GeniI2cDriver;

kernel::of_device_table!(
    GENI_I2C_DT_MATCH,
    (),
    [(of::DeviceId::new(c"qcom,geni-i2c"), ())]
);

impl platform::Driver for GeniI2cDriver {
    type IdInfo = ();
    type Data<'bound> = GeniI2c<'bound>;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&GENI_I2C_DT_MATCH);

    /// `geni_i2c_probe`.
    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<GeniI2c<'bound>, Error> + 'bound {
        let dev = pdev.as_ref();
        let se = GeniSe::new(pdev)?;
        let node = dev.fwnode().ok_or(ENODEV)?;
        let clk_freq_out = match node.property_read::<u32>(c"clock-frequency").optional() {
            Some(freq) => freq,
            None => {
                dev_info!(dev, "Bus frequency not specified, default to 100kHz.\n");
                I2C_MAX_STANDARD_MODE_FREQ
            }
        };
        let (clk_idx, clk_fld) = clk_map_idx(&se, clk_freq_out)?;
        // On from here to unbind: no runtime PM.
        let tx_wm = geni_i2c_init(&se)?;
        let no_dma = !se.dma_available();
        let gi2c = Arc::new(GeniI2cDev {
            se,
            no_dma,
            tx_wm,
            clk_freq_out,
            clk_fld,
            clk_idx,
            lock: SpinLock::__new(XferState {
                cur: None,
                err: None,
            }),
            done: Completion::new_value(),
            abort_done: Completion::new_value(),
            cancel_done: Completion::new_value(),
            tx_reset_done: Completion::new_value(),
            rx_reset_done: Completion::new_value(),
        });
        let irq = pdev
            .request_irq_by_index(
                irq::Flags::TRIGGER_NONE,
                0,
                c"geni_i2c",
                GeniI2cIrq(gi2c.clone()),
            )
            .__pinned_init()?;
        let adapter =
            AdapterRegistration::add(dev, c"Geni-I2C", gi2c.clone()).inspect_err(|error| {
                dev_err!(dev, "Error adding i2c adapter {:?}\n", error);
            })?;
        dev_dbg!(
            dev,
            "Geni-I2C adaptor successfully added ({} Hz)\n",
            gi2c.clk_freq_out
        );
        Ok(GeniI2c {
            adapter: Some(adapter),
            irq: Some(irq),
            gi2c,
        })
    }
}

kernel::module_platform_driver! {
    type: GeniI2cDriver,
    name: "geni_i2c",
    authors: ["The Linux Foundation"],
    description: "I2C Controller Driver for GENI based QUP cores",
    license: "GPL v2",
}
