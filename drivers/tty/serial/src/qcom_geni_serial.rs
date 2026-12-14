// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2017-2018, The Linux foundation. All rights reserved.
// Copyright (c) Qualcomm Technologies, Inc. and/or its subsidiaries.

// Translated from Linux 7.3.5's drivers/tty/serial/qcom_geni_serial.c
// (GPL-2.0), onto kestrel-rfl.

//! The UART of Qualcomm's QUP serial engines: `qcom,geni-debug-uart`
//! (the debug port, `ttyMSM0`) and `qcom,geni-uart` (`ttyHSn`).
//!
//! An engine loaded with the UART firmware sends with one command per
//! batch of bytes on its main sequencer and receives with one long-running
//! command on its secondary sequencer. The driver moves bytes four to a
//! FIFO word from its interrupt handler: the transmit FIFO's watermark
//! interrupt asks for more, and the receive FIFO's watermark and "last"
//! (stale) interrupts say bytes arrived.
//!
//! As in Linux, a `qcom,geni-uart` port moves its bytes by the engine's
//! DMA instead, when an IOMMU confines the QUP wrapper (otherwise it runs
//! in FIFO mode too): a receive buffer kept for the port is re-armed after
//! each burst, and what is waiting to be sent goes out one DMA transfer at
//! a time. Unlike Linux, a transfer takes its bytes out of the transmit
//! buffer when it starts, not when it is done (Kestrel's terminals have
//! no `flush_buffer` that would need them back). The engine's clocks are on while the port is
//! open (Linux's runtime PM does the same through `startup` and
//! `shutdown`), and the engine's interrupts are masked at probe, which
//! stands in for Linux's `IRQ_NOAUTOEN`.
//!
//! Left out, with what they wait for: the kernel console, earlycon,
//! polling and SysRq (the phone's console is the USB serial one; the debug
//! port has no connector); RS-485; the interconnect
//! votes and OPP's CX vote; the wake-up interrupt and system sleep; the
//! panic notifier and `shutdown` (no device shutdown hooks yet); loading
//! the engine's firmware (an engine without it is refused); a Bluetooth
//! chip on the port (`serdev`): the port is a plain terminal; the SA8255P
//! variants.

use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::device::Core;
use kernel::irq::{self, IrqReturn};
use kernel::prelude::*;
use kernel::serial::{
    self, CRTSCTS, CSTOPB, Ktermios, PARENB, PARODD, PortRegistration, TIOCM_CAR, TIOCM_CTS,
    TIOCM_DSR, TIOCM_LOOP, TIOCM_RTS, UartDriver, UartOps, UartPort,
};
use kernel::sync::SpinLock;
use kernel::time::Delta;
use kernel::time::delay::udelay;
use kernel::{of, platform};
use kestrel_qcom_soc::qcom_geni_se::*;

// UART-specific registers.
pub const SE_UART_LOOPBACK_CFG: usize = 0x22c;
pub const SE_UART_IO_MACRO_CTRL: usize = 0x240;
pub const SE_UART_TX_TRANS_CFG: usize = 0x25c;
pub const SE_UART_TX_WORD_LEN: usize = 0x268;
pub const SE_UART_TX_STOP_BIT_LEN: usize = 0x26c;
pub const SE_UART_TX_TRANS_LEN: usize = 0x270;
pub const SE_UART_RX_TRANS_CFG: usize = 0x280;
pub const SE_UART_RX_WORD_LEN: usize = 0x28c;
pub const SE_UART_RX_STALE_CNT: usize = 0x294;
pub const SE_UART_TX_PARITY_CFG: usize = 0x2a4;
pub const SE_UART_RX_PARITY_CFG: usize = 0x2a8;
pub const SE_UART_MANUAL_RFR: usize = 0x2ac;

// SE_UART_TX_TRANS_CFG.
pub const UART_TX_PAR_EN: u32 = 1 << 0;
pub const UART_CTS_MASK: u32 = 1 << 1;
// SE_UART_TX_STOP_BIT_LEN.
pub const TX_STOP_BIT_LEN_1: u32 = 0;
pub const TX_STOP_BIT_LEN_2: u32 = 2;
// SE_UART_RX_TRANS_CFG.
pub const UART_RX_PAR_EN: u32 = 1 << 4;
// SE_UART_TX_PARITY_CFG and SE_UART_RX_PARITY_CFG.
pub const PAR_CALC_EN: u32 = 1 << 0;
pub const PAR_EVEN: u32 = 0x00;
pub const PAR_ODD: u32 = 0x01;
pub const PAR_SPACE: u32 = 0x10;
// SE_UART_MANUAL_RFR.
pub const UART_MANUAL_RFR_EN: u32 = 1 << 31;
pub const UART_RFR_NOT_READY: u32 = 1 << 1;

// The commands' opcodes.
pub const UART_START_TX: u32 = 0x1;
pub const UART_START_READ: u32 = 0x1;

const UART_OVERSAMPLING: u32 = 32;
const STALE_TIMEOUT: u32 = 16;
const DEFAULT_BITS_PER_CHAR: u32 = 10;
const GENI_UART_CONS_PORTS: u32 = 1;
/// Linux's `CONFIG_SERIAL_QCOM_GENI_UART_PORTS`, at its default.
const GENI_UART_PORTS: u32 = 8;
const DEF_FIFO_DEPTH_WORDS: u32 = 16;
pub const DEF_TX_WM: u32 = 2;
const DEF_FIFO_WIDTH_BITS: u32 = 32;
pub const UART_RX_WM: u32 = 2;

// SE_UART_LOOPBACK_CFG: receive what is sent, and the flow control
// lines' likewise.
const RX_TX_SORTED: u32 = 1 << 0;
const CTS_RTS_SORTED: u32 = 1 << 1;
pub const RX_TX_CTS_RTS_SORTED: u32 = RX_TX_SORTED | CTS_RTS_SORTED;

// SE_UART_IO_MACRO_CTRL.
const DEFAULT_IO_MACRO_IO0_IO1_MASK: u32 = 0xf;
const IO_MACRO_IO0_SEL: u32 = 0x3;
const DEFAULT_IO_MACRO_IO2_IO3_MASK: u32 = 0xfff0;
const IO_MACRO_IO2_IO3_SWAP: u32 = 0x4640;

const BYTES_PER_FIFO_WORD: u32 = 4;

/// From QUP 2.5 on, the engine samples each bit half as often.
const QUP_SE_VERSION_2_5: u32 = 0x2005_0000;

/// How long a sequencer gets to stop before Linux gives up on it, until
/// the settings give a better figure.
const DEFAULT_POLL_TIMEOUT_US: u64 = 20_000;

/// The debug port's family: `ttyMSM0` only.
pub static QCOM_GENI_CONSOLE_DRIVER: UartDriver = UartDriver {
    driver_name: "qcom_geni_console",
    dev_name: "ttyMSM",
    nr: GENI_UART_CONS_PORTS,
};

/// The other ports': `ttyHS0` to `ttyHS7`.
pub static QCOM_GENI_UART_DRIVER: UartDriver = UartDriver {
    driver_name: "qcom_geni_uart",
    dev_name: "ttyHS",
    nr: GENI_UART_PORTS,
};

/// What a compatible says about its ports (`struct
/// qcom_geni_device_data`).
pub struct DeviceData {
    console: bool,
    mode: XferMode,
}

static CONSOLE_DATA: DeviceData = DeviceData {
    console: true,
    mode: XferMode::Fifo,
};
static UART_DATA: DeviceData = DeviceData {
    console: false,
    mode: XferMode::Dma,
};

/// The receive DMA buffer's size.
pub const DMA_RX_BUF_SIZE: usize = 2048;
/// `UART_START_READ`'s parameter: ready for receive from the start.
const UART_PARAM_RFR_OPEN: u32 = 1 << 7;

/// What changes while the port runs, under one lock with the interrupt
/// handler (Linux's port lock).
struct PortState {
    /// Whether the port is open: the handler leaves the engine alone
    /// otherwise.
    started: bool,
    /// Whether [`GeniSerialPort::port_setup`] ran.
    setup: bool,
    tx_fifo_depth: u32,
    tx_fifo_width: u32,
    rx_fifo_depth: u32,
    poll_timeout_us: u64,
    loopback: u32,
    /// Bytes of the current transmit command not yet in the FIFO.
    tx_remaining: u32,
    /// Whether RFR is the driver's to set (no `CRTSCTS`).
    manual_flow: bool,
    /// The transmit DMA transfer under way (Linux's `tx_dma_addr`).
    tx_dma: Option<GeniDma>,
}

/// A port: the engine and its state (`struct qcom_geni_serial_port`).
pub struct GeniSerialPort {
    se: GeniSe,
    /// FIFO, or DMA for a `qcom,geni-uart` port behind an IOMMU.
    mode: XferMode,
    /// The receive buffer, in DMA mode (Linux's `rx_buf` and
    /// `rx_dma_addr`).
    rx_dma: Option<GeniDma>,
    rx_tx_swap: bool,
    cts_rts_swap: bool,
    state: SpinLock<PortState>,
    /// The registered port, for the interrupt handler.
    uport: SpinLock<Option<Arc<UartPort>>>,
    /// The engine's clock rate last set (`clk_rate`), set again when the
    /// port starts, as Linux's runtime resume does.
    clk_rate: core::sync::atomic::AtomicU64,
}

/// The number of bytes a frame of `cflag` takes on the wire, start and
/// stop bits and parity included (`tty_get_frame_size`).
fn frame_size(cflag: u32) -> u32 {
    let mut bits = 1 + serial::tty_get_char_size(cflag) + 1;
    if cflag & CSTOPB != 0 {
        bits += 1;
    }
    if cflag & PARENB != 0 {
        bits += 1;
    }
    bits
}

/// How long a sequencer may take to drain: the FIFO's worth of frames
/// at `baud` plus Linux's margins (`uart_fifo_timeout`, plus three FIFO
/// words for the intermediate and shift registers).
pub fn poll_timeout_us(cflag: u32, baud: u32, tx_fifo_depth: u32, tx_fifo_width: u32) -> u64 {
    let frame_ns = (u64::from(frame_size(cflag)) * 1_000_000_000).div_ceil(u64::from(baud));
    let fifosize = u64::from(tx_fifo_depth * tx_fifo_width / 8);
    let timeout = (frame_ns * fifosize + 20_000_000).div_ceil(1000);
    timeout + 3 * timeout / u64::from(tx_fifo_depth.max(1))
}

impl GeniSerialPort {
    fn readl(&self, offset: usize) -> u32 {
        // An access to an engine that is off is refused, and reads as 0.
        self.se.readl(offset).unwrap_or(0)
    }

    fn writel(&self, value: u32, offset: usize) {
        let _ = self.se.writel(value, offset);
    }

    fn main_active(&self) -> bool {
        self.readl(SE_GENI_STATUS) & M_GENI_CMD_ACTIVE != 0
    }

    fn secondary_active(&self) -> bool {
        self.readl(SE_GENI_STATUS) & S_GENI_CMD_ACTIVE != 0
    }

    /// Wait for `offset`'s `field` to read `val`, ten microseconds at a
    /// time (`qcom_geni_serial_poll_bitfield`).
    fn poll_bitfield(&self, state: &PortState, offset: usize, field: u32, val: u32) -> bool {
        let mut left = state.poll_timeout_us.div_ceil(10) * 10;
        while left > 0 {
            match self.se.readl(offset) {
                Ok(reg) if reg & field == val => return true,
                Err(_) => return false,
                Ok(_) => {}
            }
            udelay(Delta::from_micros(10));
            left -= 10;
        }
        false
    }

    fn poll_bit(&self, state: &PortState, offset: usize, field: u32, set: bool) -> bool {
        self.poll_bitfield(state, offset, field, if set { field } else { 0 })
    }

    /// Start a transmit command for `xmit_size` bytes.
    fn setup_tx(&self, xmit_size: u32) {
        self.writel(xmit_size, SE_UART_TX_TRANS_LEN);
        self.writel(UART_START_TX << M_OPCODE_SHFT, SE_GENI_M_CMD0);
    }

    fn abort_rx(&self, state: &PortState) {
        self.writel(S_GENI_CMD_ABORT, SE_GENI_S_CMD_CTRL_REG);
        self.poll_bit(state, SE_GENI_S_CMD_CTRL_REG, S_GENI_CMD_ABORT, false);
        self.writel(S_CMD_DONE_EN | S_CMD_ABORT_EN, SE_GENI_S_IRQ_CLEAR);
        self.writel(FORCE_DEFAULT, GENI_FORCE_DEFAULT_REG);
    }

    fn tx_fifo_empty(&self) -> bool {
        self.readl(SE_GENI_TX_FIFO_STATUS) == 0
    }

    /// `qcom_geni_serial_start_tx_fifo`.
    fn start_tx_fifo(&self, port: &UartPort) {
        // A cancelled command may have left bytes in the FIFO, which keep
        // the watermark interrupt from coming: a new command flushes them
        // (they are lost).
        if !self.main_active() && !self.tx_fifo_empty() {
            let mut byte = [0u8];
            if port.fifo_out(&mut byte) == 1 {
                self.writel(M_CMD_DONE_EN, SE_GENI_M_IRQ_CLEAR);
                self.setup_tx(1);
                self.writel(u32::from(byte[0]), SE_GENI_TX_FIFON);
            }
        }
        let irq_en = self.readl(SE_GENI_M_IRQ_EN) | M_TX_FIFO_WATERMARK_EN | M_CMD_DONE_EN;
        self.writel(DEF_TX_WM, SE_GENI_TX_WATERMARK_REG);
        self.writel(irq_en, SE_GENI_M_IRQ_EN);
    }

    /// `qcom_geni_serial_stop_tx_fifo`.
    fn stop_tx_fifo(&self) {
        let irq_en = self.readl(SE_GENI_M_IRQ_EN) & !(M_CMD_DONE_EN | M_TX_FIFO_WATERMARK_EN);
        self.writel(0, SE_GENI_TX_WATERMARK_REG);
        self.writel(irq_en, SE_GENI_M_IRQ_EN);
    }

    /// Cancel the transmit command, aborting it if it will not stop.
    fn cancel_tx_cmd(&self, state: &mut PortState) {
        if !self.main_active() {
            return;
        }
        let _ = self.se.cancel_m_cmd();
        if !self.poll_bit(state, SE_GENI_M_IRQ_STATUS, M_CMD_CANCEL_EN, true) {
            let _ = self.se.abort_m_cmd();
            self.poll_bit(state, SE_GENI_M_IRQ_STATUS, M_CMD_ABORT_EN, true);
            self.writel(M_CMD_ABORT_EN, SE_GENI_M_IRQ_CLEAR);
        }
        self.writel(M_CMD_CANCEL_EN, SE_GENI_M_IRQ_CLEAR);
        state.tx_remaining = 0;
    }

    /// `qcom_geni_serial_stop_rx_fifo`.
    fn stop_rx_fifo(&self, state: &PortState) {
        let irq_en = self.readl(SE_GENI_S_IRQ_EN) & !(S_RX_FIFO_WATERMARK_EN | S_RX_FIFO_LAST_EN);
        self.writel(irq_en, SE_GENI_S_IRQ_EN);
        if !self.secondary_active() {
            return;
        }
        let _ = self.se.cancel_s_cmd();
        self.poll_bit(state, SE_GENI_S_IRQ_STATUS, S_CMD_CANCEL_EN, true);
        let s_irq_status = self.readl(SE_GENI_S_IRQ_STATUS);
        // What the cancel flushed out of the receiver is dropped.
        if s_irq_status & S_RX_FIFO_LAST_EN != 0 {
            self.handle_rx_fifo(true);
        }
        self.writel(s_irq_status, SE_GENI_S_IRQ_CLEAR);
        if self.secondary_active() {
            self.abort_rx(state);
        }
    }

    /// `qcom_geni_serial_start_rx_fifo`.
    fn start_rx_fifo(&self, state: &PortState) {
        if self.secondary_active() {
            self.stop_rx_fifo(state);
        }
        let _ = self.se.setup_s_cmd(UART_START_READ, 0);
        let irq_en = self.readl(SE_GENI_S_IRQ_EN) | S_RX_FIFO_WATERMARK_EN | S_RX_FIFO_LAST_EN;
        self.writel(irq_en, SE_GENI_S_IRQ_EN);
    }

    /// Read what the receive FIFO holds (`qcom_geni_serial_handle_rx_fifo`
    /// and `handle_rx_console`); nothing if `drop`.
    fn handle_rx_fifo(&self, drop: bool) -> Vec<u8> {
        let status = self.readl(SE_GENI_RX_FIFO_STATUS);
        let word_cnt = status & RX_FIFO_WC_MSK;
        let last_word_partial = status & RX_LAST != 0;
        let last_word_byte_cnt = (status & RX_LAST_BYTE_VALID_MSK) >> RX_LAST_BYTE_VALID_SHFT;
        if word_cnt == 0 {
            return Vec::new();
        }
        let mut total_bytes = BYTES_PER_FIFO_WORD * (word_cnt - 1);
        if last_word_partial && last_word_byte_cnt != 0 {
            total_bytes += last_word_byte_cnt;
        } else {
            total_bytes += BYTES_PER_FIFO_WORD;
        }
        let mut bytes = Vec::with_capacity(if drop { 0 } else { total_bytes as usize });
        let mut i = 0;
        while i < total_bytes {
            let chunk = (total_bytes - i).min(BYTES_PER_FIFO_WORD) as usize;
            let word = self.readl(SE_GENI_RX_FIFON);
            i += BYTES_PER_FIFO_WORD;
            if !drop {
                bytes.extend_from_slice(&word.to_le_bytes()[..chunk]);
            }
        }
        bytes
    }

    /// Put `chunk` bytes of the transmit buffer into the FIFO.
    fn send_chunk_fifo(&self, state: &mut PortState, port: &UartPort, chunk: u32) {
        let mut remaining = chunk;
        while remaining > 0 {
            let tx_bytes = remaining.min(BYTES_PER_FIFO_WORD);
            let mut buf = [0u8; BYTES_PER_FIFO_WORD as usize];
            port.fifo_out(&mut buf[..tx_bytes as usize]);
            self.writel(u32::from_le_bytes(buf), SE_GENI_TX_FIFON);
            remaining -= tx_bytes;
            state.tx_remaining -= tx_bytes;
        }
    }

    /// `qcom_geni_serial_handle_tx_fifo`: the command is `done`, or the
    /// FIFO wants more; whether writers should be woken.
    fn handle_tx_fifo(&self, state: &mut PortState, port: &UartPort, done: bool, active: bool) {
        let status = self.readl(SE_GENI_TX_FIFO_STATUS);
        // The current command's bytes first; then a new command for what
        // was written meanwhile.
        let pending = if active {
            state.tx_remaining
        } else {
            port.fifo_len() as u32
        };
        if pending == 0 && done {
            self.stop_tx_fifo();
        } else {
            let avail = if active {
                state.tx_fifo_depth.saturating_sub(status & TX_FIFO_WC)
            } else {
                state.tx_fifo_depth
            } * BYTES_PER_FIFO_WORD;
            let chunk = avail.min(pending);
            if chunk > 0 {
                if !active {
                    self.setup_tx(pending);
                    state.tx_remaining = pending;
                    let irq_en = self.readl(SE_GENI_M_IRQ_EN);
                    if irq_en & M_TX_FIFO_WATERMARK_EN == 0 {
                        self.writel(irq_en | M_TX_FIFO_WATERMARK_EN, SE_GENI_M_IRQ_EN);
                    }
                }
                self.send_chunk_fifo(state, port, chunk);
                // The watermark interrupt is level-triggered and latched:
                // it came back while the FIFO was being filled.
                self.writel(M_TX_FIFO_WATERMARK_EN, SE_GENI_M_IRQ_CLEAR);
            }
        }
        if state.tx_remaining == 0 {
            let irq_en = self.readl(SE_GENI_M_IRQ_EN);
            if irq_en & M_TX_FIFO_WATERMARK_EN != 0 {
                self.writel(irq_en & !M_TX_FIFO_WATERMARK_EN, SE_GENI_M_IRQ_EN);
            }
        }
    }

    /// `qcom_geni_serial_stop_tx_dma`.
    fn stop_tx_dma(&self, state: &mut PortState) {
        if self.main_active() {
            self.cancel_tx_cmd(state);
        }
        if let Some(dma) = state.tx_dma.take() {
            self.writel(1, SE_DMA_TX_FSM_RST);
            if !self.poll_bit(state, SE_DMA_TX_IRQ_STAT, TX_RESET_DONE, true) {
                dev_err!(self.se.dev(), "TX DMA reset failed");
            }
            self.writel(TX_RESET_DONE | TX_DMA_DONE, SE_DMA_TX_IRQ_CLR);
            self.se.tx_dma_unprep(dma);
        }
    }

    /// `qcom_geni_serial_start_tx_dma`: what is waiting goes out in one
    /// transfer, unless one is under way.
    fn start_tx_dma(&self, state: &mut PortState, port: &UartPort) {
        if state.tx_dma.is_some() || port.fifo_len() == 0 {
            return;
        }
        let mut bytes = alloc::vec![0u8; port.fifo_len().min(serial::UART_XMIT_SIZE)];
        let xmit_size = port.fifo_out(&mut bytes);
        bytes.truncate(xmit_size);
        self.setup_tx(xmit_size as u32);
        match self.se.tx_dma_prep(&bytes) {
            Ok(dma) => {
                state.tx_dma = Some(dma);
                state.tx_remaining = xmit_size as u32;
            }
            Err(error) => {
                dev_err!(self.se.dev(), "unable to start TX SE DMA: {:?}\n", error);
                self.stop_tx_dma(state);
            }
        }
    }

    /// `qcom_geni_serial_handle_tx_dma`: the transfer is done; the next.
    fn handle_tx_dma(&self, state: &mut PortState, port: &UartPort) {
        if let Some(dma) = state.tx_dma.take() {
            self.se.tx_dma_unprep(dma);
        }
        state.tx_remaining = 0;
        if port.fifo_len() != 0 {
            self.start_tx_dma(state, port);
        }
    }

    /// `qcom_geni_serial_stop_rx_dma`.
    fn stop_rx_dma(&self, state: &PortState) {
        if !self.secondary_active() {
            return;
        }
        let _ = self.se.cancel_s_cmd();
        if self.poll_bit(state, SE_DMA_RX_IRQ_STAT, RX_EOT, true) {
            self.writel(RX_EOT | RX_DMA_DONE, SE_DMA_RX_IRQ_CLR);
        } else {
            self.abort_rx(state);
            self.writel(1, SE_DMA_RX_FSM_RST);
            self.poll_bit(state, SE_DMA_RX_IRQ_STAT, RX_RESET_DONE, true);
            self.writel(RX_RESET_DONE | RX_DMA_DONE, SE_DMA_RX_IRQ_CLR);
        }
    }

    /// `qcom_geni_serial_start_rx_dma`.
    fn start_rx_dma(&self, state: &PortState) {
        if self.secondary_active() {
            self.stop_rx_dma(state);
        }
        let _ = self.se.setup_s_cmd(UART_START_READ, UART_PARAM_RFR_OPEN);
        let Some(dma) = &self.rx_dma else {
            dev_err!(self.se.dev(), "RX DMA buffer not mapped\n");
            return;
        };
        let _ = self.se.rx_init_dma(dma.iova(), DMA_RX_BUF_SIZE);
    }

    /// `qcom_geni_serial_handle_rx_dma`: what arrived, nothing if `drop`;
    /// the buffer is armed again.
    fn handle_rx_dma(&self, drop: bool) -> Vec<u8> {
        let Some(dma) = &self.rx_dma else {
            return Vec::new();
        };
        if !self.secondary_active() {
            return Vec::new();
        }
        let rx_in = (self.readl(SE_DMA_RX_LEN_IN) as usize).min(DMA_RX_BUF_SIZE);
        let mut bytes = Vec::new();
        if rx_in == 0 {
            dev_warn!(self.se.dev(), "serial engine reports 0 RX bytes in!\n");
        } else if !drop {
            bytes.resize(rx_in, 0);
            if dma.copy_to(&mut bytes).is_err() {
                bytes.clear();
            }
        }
        let _ = self.se.rx_init_dma(dma.iova(), DMA_RX_BUF_SIZE);
        bytes
    }

    /// `qcom_geni_serial_isr`.
    fn isr(&self) -> IrqReturn {
        let Some(port) = self.uport.lock().clone() else {
            return IrqReturn::None;
        };
        let mut state = self.state.lock();
        if !state.started {
            return IrqReturn::None;
        }
        let Ok(s_irq_status) = self.se.readl(SE_GENI_S_IRQ_STATUS) else {
            return IrqReturn::None;
        };
        let dma_rx_status = self.readl(SE_DMA_RX_IRQ_STAT);
        self.writel(s_irq_status, SE_GENI_S_IRQ_CLEAR);
        self.writel(dma_rx_status, SE_DMA_RX_IRQ_CLR);
        // A parity or framing error spoils what was received. Overruns
        // and breaks are only counted by Linux (and break ends SysRq's
        // wait), which Kestrel's terminals have no use for.
        let mut drop_rx = s_irq_status & (S_GP_IRQ_0_EN | S_GP_IRQ_1_EN) != 0;

        let m_irq_status = self.readl(SE_GENI_M_IRQ_STATUS);
        let dma_tx_status = self.readl(SE_DMA_TX_IRQ_STAT);
        let geni_status = self.readl(SE_GENI_STATUS);
        let dma = self.readl(SE_GENI_DMA_MODE_EN) != 0;
        let m_irq_en = self.readl(SE_GENI_M_IRQ_EN);
        self.writel(m_irq_status, SE_GENI_M_IRQ_CLEAR);
        self.writel(dma_tx_status, SE_DMA_TX_IRQ_CLR);

        if m_irq_status & M_ILLEGAL_CMD_EN != 0 {
            dev_warn!(self.se.dev(), "illegal command\n");
        } else if dma {
            if dma_tx_status & TX_DMA_DONE != 0 {
                self.handle_tx_dma(&mut state, &port);
            }
        } else if m_irq_status & m_irq_en & (M_TX_FIFO_WATERMARK_EN | M_CMD_DONE_EN) != 0 {
            self.handle_tx_fifo(
                &mut state,
                &port,
                m_irq_status & M_CMD_DONE_EN != 0,
                geni_status & M_GENI_CMD_ACTIVE != 0,
            );
        }
        let received = if dma {
            if dma_rx_status & RX_DMA_PARITY_ERR != 0 {
                drop_rx = true;
            }
            if dma_rx_status & RX_RESET_DONE == 0 && dma_rx_status & (RX_DMA_DONE | RX_EOT) != 0 {
                self.handle_rx_dma(drop_rx)
            } else {
                Vec::new()
            }
        } else if s_irq_status & (S_RX_FIFO_WATERMARK_EN | S_RX_FIFO_LAST_EN) != 0 {
            self.handle_rx_fifo(drop_rx)
        } else {
            Vec::new()
        };
        drop(state);

        // Outside the lock: the terminal may write back (its echo).
        if !received.is_empty() {
            port.push_rx(&received);
        }
        if port.fifo_len() < serial::WAKEUP_CHARS {
            port.write_wakeup();
        }
        IrqReturn::Handled
    }

    /// Stop receiving, in the port's mode (`qcom_geni_serial_stop_rx`).
    fn stop_rx_any(&self, state: &PortState) {
        match self.mode {
            XferMode::Dma => self.stop_rx_dma(state),
            _ => self.stop_rx_fifo(state),
        }
    }

    /// `qcom_geni_serial_port_setup`: check the firmware and set the
    /// engine up for the port's mode.
    fn port_setup(&self, state: &mut PortState) -> Result {
        let dev = self.se.dev();
        let proto = self.se.read_proto()?;
        if proto == GENI_SE_INVALID_PROTO {
            dev_err!(dev, "no firmware loaded, and loading it is not supported\n");
            return Err(ENXIO);
        } else if proto != GENI_SE_UART {
            dev_err!(dev, "Invalid FW loaded, proto: {}\n", proto);
            return Err(ENXIO);
        }
        self.stop_rx_any(state);

        // setup_fifos.
        state.tx_fifo_depth = self.se.get_tx_fifo_depth()?;
        state.tx_fifo_width = self.se.get_tx_fifo_width()?;
        state.rx_fifo_depth = self.se.get_rx_fifo_depth()?;
        if state.tx_fifo_depth == 0 || state.rx_fifo_depth < 2 {
            dev_err!(dev, "Invalid FIFO depth\n");
            return Err(EINVAL);
        }

        self.writel(DEFAULT_BITS_PER_CHAR * STALE_TIMEOUT, SE_UART_RX_STALE_CNT);
        let mut pin_swap = self.readl(SE_UART_IO_MACRO_CTRL);
        if self.rx_tx_swap {
            pin_swap &= !DEFAULT_IO_MACRO_IO2_IO3_MASK;
            pin_swap |= IO_MACRO_IO2_IO3_SWAP;
        }
        if self.cts_rts_swap {
            pin_swap &= !DEFAULT_IO_MACRO_IO0_IO1_MASK;
            pin_swap |= IO_MACRO_IO0_SEL;
        }
        if self.rx_tx_swap || self.cts_rts_swap {
            self.writel(pin_swap, SE_UART_IO_MACRO_CTRL);
        }
        self.se
            .config_packing(8, BYTES_PER_FIFO_WORD, false, true, true)?;
        self.se.init(UART_RX_WM, state.rx_fifo_depth - 2)?;
        self.se.select_mode(self.mode)?;
        state.setup = true;
        Ok(())
    }

    /// `geni_serial_set_rate`: the engine's clock and divider for `baud`.
    fn set_rate(&self, baud: u32) -> Result {
        let dev = self.se.dev();
        let mut sampling_rate = UART_OVERSAMPLING;
        if self.se.get_qup_hw_version()? >= QUP_SE_VERSION_2_5 {
            sampling_rate /= 2;
        }
        let req = u64::from(baud) * u64::from(sampling_rate);
        let (clk_idx, clk_rate) = self.se.clk_freq_match(req, false).inspect_err(|error| {
            dev_err!(
                dev,
                "Failed to find src clk for baud rate: {} ret: {:?}\n",
                baud,
                error
            );
        })?;
        let clk_div = clk_rate.div_ceil(req);
        if clk_div > u64::from(CLK_DIV_MSK >> CLK_DIV_SHFT) {
            dev_err!(
                dev,
                "Calculated clock divider {} exceeds maximum\n",
                clk_div
            );
            return Err(EINVAL);
        }
        self.se.set_rate(clk_rate)?;
        self.clk_rate
            .store(clk_rate, core::sync::atomic::Ordering::Relaxed);
        let ser_clk_cfg = SER_CLK_EN | ((clk_div as u32) << CLK_DIV_SHFT);
        self.se.writel(ser_clk_cfg, GENI_SER_M_CLK_CFG)?;
        self.se.writel(ser_clk_cfg, GENI_SER_S_CLK_CFG)?;
        self.se.writel(clk_idx & CLK_SEL_MSK, SE_GENI_CLK_SEL)
    }
}

impl UartOps for GeniSerialPort {
    fn tx_empty(&self, _port: &UartPort) -> bool {
        self.tx_fifo_empty()
    }

    fn set_mctrl(&self, _port: &UartPort, mctrl: u32) {
        let mut state = self.state.lock();
        // As in Linux, loopback is never turned off again, and takes
        // effect with the next settings.
        if mctrl & TIOCM_LOOP != 0 {
            state.loopback = RX_TX_CTS_RTS_SORTED;
        }
        let uart_manual_rfr = if state.manual_flow && mctrl & TIOCM_RTS == 0 {
            UART_MANUAL_RFR_EN | UART_RFR_NOT_READY
        } else {
            0
        };
        self.writel(uart_manual_rfr, SE_UART_MANUAL_RFR);
    }

    fn get_mctrl(&self, _port: &UartPort) -> u32 {
        let mut mctrl = TIOCM_DSR | TIOCM_CAR;
        if let Ok(geni_ios) = self.se.readl(SE_GENI_IOS)
            && geni_ios & IO2_DATA_IN == 0
        {
            mctrl |= TIOCM_CTS;
        }
        mctrl
    }

    fn start_tx(&self, port: &UartPort) {
        let mut state = self.state.lock();
        if state.started {
            match self.mode {
                XferMode::Dma => self.start_tx_dma(&mut state, port),
                _ => self.start_tx_fifo(port),
            }
        }
    }

    fn stop_tx(&self, _port: &UartPort) {
        let mut state = self.state.lock();
        match self.mode {
            XferMode::Dma => self.stop_tx_dma(&mut state),
            _ => self.stop_tx_fifo(),
        }
    }

    fn stop_rx(&self, _port: &UartPort) {
        let state = self.state.lock();
        self.stop_rx_any(&state);
    }

    /// `qcom_geni_serial_startup`: the clocks on, the engine set up the
    /// first time, and the receive command started.
    fn startup(&self, _port: &UartPort) -> Result {
        let dev = self.se.dev();
        self.se.resources_on().inspect_err(|error| {
            dev_err!(dev, "Failed to resume and get {:?}\n", error);
        })?;
        // `qcom_geni_serial_runtime_resume`: the rate's performance vote
        // went with the resources.
        let clk_rate = self.clk_rate.load(core::sync::atomic::Ordering::Relaxed);
        if self.se.has_opp()
            && clk_rate != 0
            && let Err(error) = self.se.set_rate(clk_rate)
        {
            self.se.resources_off();
            return Err(error);
        }
        let mut state = self.state.lock();
        if !state.setup
            && let Err(error) = self.port_setup(&mut state)
        {
            drop(state);
            self.se.resources_off();
            return Err(error);
        }
        match self.mode {
            XferMode::Dma => self.start_rx_dma(&state),
            _ => self.start_rx_fifo(&state),
        }
        state.started = true;
        Ok(())
    }

    /// `qcom_geni_serial_shutdown`: both sequencers stopped and the
    /// clocks off.
    fn shutdown(&self, _port: &UartPort) {
        let mut state = self.state.lock();
        state.started = false;
        match self.mode {
            XferMode::Dma => {
                self.stop_tx_dma(&mut state);
                self.stop_rx_dma(&state);
            }
            _ => {
                self.stop_tx_fifo();
                self.stop_rx_fifo(&state);
            }
        }
        self.cancel_tx_cmd(&mut state);
        drop(state);
        self.se.resources_off();
    }

    /// `qcom_geni_serial_set_termios`.
    fn set_termios(&self, _port: &UartPort, termios: &mut Ktermios) {
        let baud = serial::uart_get_baud_rate(termios, 300, 8_000_000);
        // The clock may sleep: outside the lock.
        if self.set_rate(baud).is_err() {
            return;
        }
        let cflag = termios.c_cflag;
        let mut state = self.state.lock();

        let mut tx_trans_cfg = self.readl(SE_UART_TX_TRANS_CFG);
        let mut tx_parity_cfg = self.readl(SE_UART_TX_PARITY_CFG);
        let mut rx_trans_cfg = self.readl(SE_UART_RX_TRANS_CFG);
        let mut rx_parity_cfg = self.readl(SE_UART_RX_PARITY_CFG);
        if cflag & PARENB != 0 {
            tx_trans_cfg |= UART_TX_PAR_EN;
            rx_trans_cfg |= UART_RX_PAR_EN;
            tx_parity_cfg |= PAR_CALC_EN;
            rx_parity_cfg |= PAR_CALC_EN;
            let parity = if cflag & PARODD != 0 {
                PAR_ODD
            } else if cflag & serial::CMSPAR != 0 {
                PAR_SPACE
            } else {
                PAR_EVEN
            };
            tx_parity_cfg |= parity;
            rx_parity_cfg |= parity;
        } else {
            tx_trans_cfg &= !UART_TX_PAR_EN;
            rx_trans_cfg &= !UART_RX_PAR_EN;
            tx_parity_cfg &= !PAR_CALC_EN;
            rx_parity_cfg &= !PAR_CALC_EN;
        }
        let bits_per_char = serial::tty_get_char_size(cflag);
        let stop_bit_len = if cflag & CSTOPB != 0 {
            TX_STOP_BIT_LEN_2
        } else {
            TX_STOP_BIT_LEN_1
        };
        // With CRTSCTS the hardware drives RTS from the FIFO's level and
        // waits for CTS; without, CTS is ignored and RTS is the driver's.
        if cflag & CRTSCTS != 0 {
            tx_trans_cfg &= !UART_CTS_MASK;
            state.manual_flow = false;
        } else {
            tx_trans_cfg |= UART_CTS_MASK;
            state.manual_flow = true;
        }
        if baud != 0 {
            state.poll_timeout_us =
                poll_timeout_us(cflag, baud, state.tx_fifo_depth, state.tx_fifo_width);
        }

        self.writel(state.loopback, SE_UART_LOOPBACK_CFG);
        self.writel(tx_trans_cfg, SE_UART_TX_TRANS_CFG);
        self.writel(tx_parity_cfg, SE_UART_TX_PARITY_CFG);
        self.writel(rx_trans_cfg, SE_UART_RX_TRANS_CFG);
        self.writel(rx_parity_cfg, SE_UART_RX_PARITY_CFG);
        self.writel(bits_per_char, SE_UART_TX_WORD_LEN);
        self.writel(bits_per_char, SE_UART_RX_WORD_LEN);
        self.writel(stop_bit_len, SE_UART_TX_STOP_BIT_LEN);
    }

    fn port_type(&self) -> &'static str {
        "MSM"
    }
}

/// The interrupt handler: the port it serves.
pub struct GeniSerialIrq(Arc<GeniSerialPort>);

impl irq::Handler for GeniSerialIrq {
    fn handle(&self) -> IrqReturn {
        self.0.isr()
    }
}

/// What the driver keeps while bound. Dropped in Linux's order: the port
/// (shut down if open), then the interrupt.
pub struct GeniSerial<'bound> {
    port: Option<PortRegistration>,
    irq: Option<irq::Registration<'bound, GeniSerialIrq>>,
    gport: Arc<GeniSerialPort>,
}

impl Drop for GeniSerial<'_> {
    fn drop(&mut self) {
        self.port = None;
        *self.gport.uport.lock() = None;
        self.irq = None;
    }
}

/// Register `ops` as the first free port of `driver` from `first` on
/// (Linux takes the line from an IDA; a taken line is one already
/// registered).
fn add_port(
    driver: &'static UartDriver,
    first: u32,
    ops: Arc<GeniSerialPort>,
) -> Result<PortRegistration> {
    for line in first..driver.nr {
        match serial::add_one_port(driver, line, ops.clone()) {
            Err(error) if error == EBUSY => continue,
            result => return result,
        }
    }
    Err(ENXIO)
}

struct GeniSerialDriver;

kernel::of_device_table!(
    GENI_SERIAL_MATCH_TABLE,
    &'static DeviceData,
    [
        (of::DeviceId::new(c"qcom,geni-debug-uart"), &CONSOLE_DATA),
        (of::DeviceId::new(c"qcom,geni-uart"), &UART_DATA),
    ]
);

impl platform::Driver for GeniSerialDriver {
    type IdInfo = &'static DeviceData;
    type Data<'bound> = GeniSerial<'bound>;
    const OF_ID_TABLE: Option<of::IdTable<&'static DeviceData>> = Some(&GENI_SERIAL_MATCH_TABLE);

    /// `qcom_geni_serial_probe`.
    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        info: Option<&'bound &'static DeviceData>,
    ) -> impl PinInit<GeniSerial<'bound>, Error> + 'bound {
        let dev = pdev.as_ref();
        let data = *info.ok_or(EINVAL)?;
        let node = dev.fwnode().ok_or(ENODEV)?;

        // The line: the debug port must be serial0; the others take their
        // alias's number if it is free, or the first free one after.
        let (driver, first) = if data.console {
            match of::alias_get_id(node, "serial") {
                Some(line) if line < GENI_UART_CONS_PORTS => (&QCOM_GENI_CONSOLE_DRIVER, line),
                line => {
                    dev_err!(dev, "Invalid line {:?}\n", line);
                    return Err(ENXIO);
                }
            }
        } else {
            let line =
                of::alias_get_id(node, "serial").or_else(|| of::alias_get_id(node, "hsuart"));
            let first = match line {
                Some(line) if line < GENI_UART_PORTS => line,
                _ => of::alias_get_highest_id(node, "serial").map_or(0, |id| id + 1),
            };
            (&QCOM_GENI_UART_DRIVER, first)
        };

        let se = GeniSe::new(pdev)?;
        // Nothing may interrupt before the port is opened: mask what the
        // boot loader left enabled, with the clocks on just for that.
        se.resources_on()?;
        let masked = se
            .writel(0, SE_GENI_M_IRQ_EN)
            .and_then(|()| se.writel(0, SE_GENI_S_IRQ_EN))
            .and_then(|()| se.writel(u32::MAX, SE_GENI_M_IRQ_CLEAR))
            .and_then(|()| se.writel(u32::MAX, SE_GENI_S_IRQ_CLEAR));
        se.resources_off();
        masked?;

        // A DMA port's receive buffer, mapped on the wrapper; without an
        // IOMMU the port runs in FIFO mode.
        let (mode, rx_dma) = match data.mode {
            XferMode::Dma => match se.alloc_dma(DMA_RX_BUF_SIZE) {
                Ok(buffer) => (XferMode::Dma, Some(buffer)),
                Err(_) => (XferMode::Fifo, None),
            },
            mode => (mode, None),
        };
        let gport = Arc::new(GeniSerialPort {
            se,
            mode,
            rx_dma,
            rx_tx_swap: node.property_read_bool(c"rx-tx-swap"),
            cts_rts_swap: node.property_read_bool(c"cts-rts-swap"),
            clk_rate: core::sync::atomic::AtomicU64::new(0),
            state: SpinLock::__new(PortState {
                started: false,
                setup: false,
                tx_fifo_depth: DEF_FIFO_DEPTH_WORDS,
                tx_fifo_width: DEF_FIFO_WIDTH_BITS,
                rx_fifo_depth: DEF_FIFO_DEPTH_WORDS,
                poll_timeout_us: DEFAULT_POLL_TIMEOUT_US,
                loopback: 0,
                tx_remaining: 0,
                manual_flow: false,
                tx_dma: None,
            }),
            uport: SpinLock::__new(None),
        });
        let irq = pdev
            .request_irq_by_index(
                irq::Flags::TRIGGER_HIGH,
                0,
                c"qcom_geni_serial",
                GeniSerialIrq(gport.clone()),
            )
            .__pinned_init()
            .inspect_err(|error| {
                dev_err!(dev, "Failed to get IRQ ret {:?}\n", error);
            })?;
        let port = add_port(driver, first, gport.clone())?;
        *gport.uport.lock() = Some(port.port().clone());
        dev_dbg!(dev, "{} registered\n", port.port().name());
        Ok(GeniSerial {
            port: Some(port),
            irq: Some(irq),
            gport,
        })
    }
}

kernel::module_platform_driver! {
    type: GeniSerialDriver,
    name: "qcom_geni_serial",
    authors: ["The Linux Foundation"],
    description: "Serial driver for GENI based QUP cores",
    license: "GPL v2",
}
