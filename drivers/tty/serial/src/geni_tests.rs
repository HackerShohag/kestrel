// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the GENI UART driver against a simulated QUP whose
//! engine runs the UART firmware: what it sends leaves at once, and comes
//! back to its receiver in internal loopback mode.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use kernel::platform::Bus;
use kernel::serial::{
    self, BOTHER, CBAUD, CMSPAR, CRTSCTS, CS7, CS8, CSIZE, CSTOPB, Ktermios, PARENB, PARODD,
    TIOCM_CTS, TIOCM_LOOP, UartPort,
};
use kestrel_qcom_soc::qcom_geni_se::*;
use kestrel_qcom_soc::testing::qup::{self, FIFO_DEPTH, FakeQup};

use crate::qcom_geni_serial::*;

/// The simulated QUP is global: one test at a time.
static SERIAL: Mutex<()> = Mutex::new(());

/// The engine running the UART firmware.
#[derive(Default)]
struct Engine {
    m_status: u32,
    s_status: u32,
    /// Whether the transmit command and the receive command run.
    m_active: bool,
    s_active: bool,
    /// Bytes the transmit command still expects.
    tx_len: u32,
    /// Everything sent, as it left the transmitter.
    wire: Vec<u8>,
    /// The receive FIFO: words and how many of their bytes are valid. A
    /// word with fewer than four ends what the receiver hands over at
    /// once, as the stale timer would.
    rx_fifo: VecDeque<(u32, u32)>,
    /// Commands run: transmit commands with their length.
    tx_commands: Vec<u32>,
    /// The DMA status registers.
    dm_tx: u32,
    dm_rx: u32,
    /// Whether the receive DMA has a buffer to fill.
    rx_armed: bool,
    /// What the last receive DMA burst wrote (`SE_DMA_RX_LEN_IN`).
    rx_len_in: u32,
    /// Bytes received while the receive DMA had no buffer.
    rx_waiting: Vec<u8>,
    /// Transmit DMA transfers.
    tx_dma: u32,
}

fn dma_mode(region: &kernel::io::fake::Region) -> bool {
    region.get(SE_GENI_DMA_MODE_EN, 4) as u32 & GENI_DMA_MODE_EN != 0
}

fn pointer(region: &kernel::io::fake::Region, low: usize) -> u64 {
    region.get(low, 4) | region.get(low + 4, 4) << 32
}

impl Engine {
    /// Hand what waits to the receive DMA, if it has a buffer: one burst.
    fn deliver(&mut self, region: &kernel::io::fake::Region) {
        if !self.rx_armed || self.rx_waiting.is_empty() {
            return;
        }
        let len = (region.get(SE_DMA_RX_LEN, 4) as usize).min(self.rx_waiting.len());
        let burst: Vec<u8> = self.rx_waiting.drain(..len).collect();
        assert!(
            kernel::dma::fake::device_write(pointer(region, SE_DMA_RX_PTR_L), &burst),
            "the IOMMU let the engine write"
        );
        self.rx_len_in = len as u32;
        self.rx_armed = false;
        self.dm_rx |= RX_DMA_DONE;
    }

    /// The words the driver may read now: up to the first partial one.
    fn rx_group(&self) -> (u32, u32) {
        let mut count = 0;
        for &(_, valid) in &self.rx_fifo {
            count += 1;
            if valid < 4 {
                return (count, valid);
            }
        }
        (count, 4)
    }
}

/// Raise the engine's interrupt from another thread, as the hardware
/// would: never inside the register access that caused it.
fn raise() {
    std::thread::spawn(|| kernel::irq::fake::raise(qup::ENGINE_SPI + 32));
}

/// A QUP whose engine runs the UART firmware.
fn uart_qup(engine: Arc<Mutex<Engine>>) -> FakeQup {
    qup::fake_qup(
        GENI_SE_UART,
        Some(Box::new(move |region, offset, _, write| {
            let mut engine = engine.lock().unwrap();
            match (offset, write) {
                (SE_GENI_STATUS, None) => {
                    let mut status = 0;
                    if engine.m_active {
                        status |= M_GENI_CMD_ACTIVE;
                    }
                    if engine.s_active {
                        status |= S_GENI_CMD_ACTIVE;
                    }
                    return Some(u64::from(status));
                }
                (SE_GENI_M_IRQ_STATUS, None) => return Some(u64::from(engine.m_status)),
                (SE_DMA_TX_IRQ_STAT, None) => return Some(u64::from(engine.dm_tx)),
                (SE_DMA_RX_IRQ_STAT, None) => return Some(u64::from(engine.dm_rx)),
                (SE_DMA_RX_LEN_IN, None) => return Some(u64::from(engine.rx_len_in)),
                (SE_GENI_S_IRQ_STATUS, None) => return Some(u64::from(engine.s_status)),
                // Sent as soon as it is written.
                (SE_GENI_TX_FIFO_STATUS, None) => return Some(0),
                (SE_GENI_RX_FIFO_STATUS, None) => {
                    let (count, valid) = engine.rx_group();
                    let mut status = count;
                    if count > 0 && valid < 4 {
                        status |= RX_LAST | (valid << RX_LAST_BYTE_VALID_SHFT);
                    }
                    return Some(u64::from(status));
                }
                (SE_GENI_RX_FIFON, None) => {
                    let (word, valid) = engine.rx_fifo.pop_front().unwrap_or((0, 4));
                    // The next group is announced once this one is read.
                    if valid < 4 && !engine.rx_fifo.is_empty() {
                        engine.s_status |= S_RX_FIFO_LAST_EN;
                        raise();
                    }
                    return Some(u64::from(word));
                }
                (_, None) => return None,
                _ => {}
            }
            let value = write.unwrap() as u32;
            match offset {
                SE_GENI_M_CMD0 => {
                    assert_eq!(value >> M_OPCODE_SHFT, UART_START_TX);
                    let len = region.get(SE_UART_TX_TRANS_LEN, 4) as u32;
                    engine.tx_len = len;
                    engine.tx_commands.push(len);
                    engine.m_active = true;
                }
                SE_GENI_S_CMD0 => {
                    assert_eq!(value >> S_OPCODE_SHFT, UART_START_READ);
                    engine.s_active = true;
                }
                SE_DMA_TX_LEN => {
                    assert!(engine.m_active, "transmit DMA without a command");
                    let bytes = kernel::dma::fake::device_read(
                        pointer(region, SE_DMA_TX_PTR_L),
                        value as usize,
                    )
                    .expect("the IOMMU let the engine read");
                    engine.wire.extend_from_slice(&bytes);
                    engine.tx_dma += 1;
                    let loopback = region.get(SE_UART_LOOPBACK_CFG, 4) as u32 & 1 != 0;
                    if loopback && engine.s_active {
                        engine.rx_waiting.extend_from_slice(&bytes);
                        engine.deliver(region);
                    }
                    engine.m_active = false;
                    engine.dm_tx |= TX_DMA_DONE;
                }
                SE_DMA_RX_LEN => {
                    region.set(offset, 4, u64::from(value));
                    engine.rx_armed = true;
                    engine.deliver(region);
                }
                SE_DMA_TX_IRQ_CLR => engine.dm_tx &= !value,
                SE_DMA_RX_IRQ_CLR => engine.dm_rx &= !value,
                SE_DMA_TX_FSM_RST => engine.dm_tx |= TX_RESET_DONE,
                SE_DMA_RX_FSM_RST => engine.dm_rx |= RX_RESET_DONE,
                SE_GENI_TX_FIFON => {
                    assert!(!dma_mode(region), "the FIFO written in DMA mode");
                    assert!(engine.m_active, "transmit FIFO written without a command");
                    let count = engine.tx_len.min(4);
                    let bytes = &value.to_le_bytes()[..count as usize];
                    engine.wire.extend_from_slice(bytes);
                    engine.tx_len -= count;
                    let loopback = region.get(SE_UART_LOOPBACK_CFG, 4) as u32 & 1 != 0;
                    if loopback && engine.s_active {
                        engine.rx_fifo.push_back((value, count));
                        engine.s_status |= S_RX_FIFO_LAST_EN;
                    }
                    if engine.tx_len == 0 {
                        engine.m_active = false;
                        engine.m_status |= M_CMD_DONE_EN;
                    }
                }
                SE_GENI_M_IRQ_CLEAR => engine.m_status &= !value,
                SE_GENI_S_IRQ_CLEAR => engine.s_status &= !value,
                SE_GENI_M_CMD_CTRL_REG if value & M_GENI_CMD_CANCEL != 0 => {
                    engine.m_active = false;
                    engine.tx_len = 0;
                    engine.m_status |= M_CMD_CANCEL_EN;
                }
                SE_GENI_S_CMD_CTRL_REG if value & S_GENI_CMD_CANCEL != 0 => {
                    engine.s_active = false;
                    engine.s_status |= S_CMD_CANCEL_EN;
                    if dma_mode(region) {
                        // The receive DMA ends its transfer.
                        engine.rx_armed = false;
                        engine.dm_rx |= RX_EOT;
                    }
                    if !engine.rx_fifo.is_empty() {
                        engine.s_status |= S_RX_FIFO_LAST_EN;
                    }
                }
                _ => {}
            }
            if offset == SE_GENI_S_CMD_CTRL_REG || offset == SE_GENI_M_CMD_CTRL_REG {
                // The command is taken at once.
                region.set(offset, 4, 0);
            } else {
                region.set(offset, 4, u64::from(value));
            }
            // The transmit watermark is a level: the FIFO is always empty,
            // so it holds while it is set.
            if region.get(SE_GENI_TX_WATERMARK_REG, 4) != 0 {
                engine.m_status |= M_TX_FIFO_WATERMARK_EN;
            }
            let m_en = region.get(SE_GENI_M_IRQ_EN, 4) as u32;
            let s_en = region.get(SE_GENI_S_IRQ_EN, 4) as u32;
            if engine.m_status & m_en != 0
                || engine.s_status & s_en != 0
                || engine.dm_tx != 0
                || engine.dm_rx != 0
            {
                raise();
            }
            Some(0)
        })),
    )
}

/// The tree: the engine as `compatible`, with `aliases` naming it.
fn tree(compatible: &str, aliases: &[&str]) -> kestrel_core::fdt::Fdt<'static> {
    let path = qup::engine_path(compatible);
    let aliases: Vec<(&str, &str)> = aliases.iter().map(|name| (*name, path.as_str())).collect();
    qup::tree_with_aliases(&aliases, |tree| {
        qup::engine_node(tree, compatible, |_| {});
    })
}

/// Bind the wrapper and the UART driver on a bus of their own.
fn bind(tree: kestrel_core::fdt::Fdt<'static>) -> &'static Bus {
    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.populate(tree);
    kestrel_qcom_soc::qcom_geni_se::THIS_MODULE.init_on(bus);
    crate::qcom_geni_serial::THIS_MODULE.init_on(bus);
    bus
}

fn port_named(name: &str) -> Option<Arc<UartPort>> {
    serial::ports().into_iter().find(|port| port.name() == name)
}

/// Wait until `condition` holds, for at most a few seconds.
fn wait_for(mut condition: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(5) {
        if condition() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    condition()
}

fn at(baud: u32, cflag: u32) -> Ktermios {
    Ktermios {
        c_cflag: (cflag & !CBAUD) | BOTHER,
        c_ispeed: baud,
        c_ospeed: baud,
        ..Ktermios::default()
    }
}

#[test]
fn the_debug_port_sends_and_receives_through_loopback() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let engine = Arc::new(Mutex::new(Engine::default()));
    let qup = uart_qup(engine.clone());
    // What a boot loader may leave enabled.
    qup.engine
        .set(SE_GENI_M_IRQ_EN, 4, u64::from(M_CMD_DONE_EN));
    qup.engine
        .set(SE_GENI_S_IRQ_EN, 4, u64::from(S_RX_FIFO_LAST_EN));
    let bus = bind(tree("qcom,geni-debug-uart", &["serial0"]));
    let port = port_named("ttyMSM0").expect("the debug port is ttyMSM0");
    // Nothing is on, or may interrupt, until the port is opened.
    assert!(!qup.any_clock_on());
    assert_eq!(qup.engine.get(SE_GENI_M_IRQ_EN, 4), 0);
    assert_eq!(qup.engine.get(SE_GENI_S_IRQ_EN, 4), 0);

    let received = Arc::new(Mutex::new(Vec::new()));
    let sink = received.clone();
    port.open(Arc::new(move |bytes: &[u8]| {
        sink.lock().unwrap().extend_from_slice(bytes)
    }))
    .unwrap();
    assert!(qup.clocks_on());
    let reg = |offset| qup.engine.get(offset, 4) as u32;
    // Set up as Linux sets it up: bytes four to a word, LSB first, a
    // 2-word receive watermark, RFR two words before full, and the
    // receive command running.
    assert_eq!(
        (reg(SE_GENI_TX_PACKING_CFG0), reg(SE_GENI_TX_PACKING_CFG1)),
        packing_cfg(8, 4, false).unwrap()
    );
    assert_eq!(reg(SE_GENI_RX_WATERMARK_REG), UART_RX_WM);
    assert_eq!(reg(SE_GENI_RX_RFR_WATERMARK_REG), FIFO_DEPTH - 2);
    assert_eq!(reg(SE_UART_RX_STALE_CNT), 160);
    assert!(engine.lock().unwrap().s_active);
    // 9600 baud, 8N1: 32 samples a bit from 7.3728 MHz is a divider of
    // 24; no flow control, so CTS is ignored.
    assert_eq!(reg(SE_GENI_CLK_SEL), 0);
    assert_eq!(qup.se_rate(), qup::SE_RATES[0]);
    assert_eq!(reg(GENI_SER_M_CLK_CFG), (24 << CLK_DIV_SHFT) | SER_CLK_EN);
    assert_eq!(reg(GENI_SER_S_CLK_CFG), (24 << CLK_DIV_SHFT) | SER_CLK_EN);
    assert_eq!(reg(SE_UART_TX_WORD_LEN), 8);
    assert_eq!(reg(SE_UART_TX_STOP_BIT_LEN), 0);
    assert_eq!(reg(SE_UART_TX_TRANS_CFG), UART_CTS_MASK);
    assert_eq!(reg(SE_UART_LOOPBACK_CFG), 0);
    // CTS is asserted when its input reads low.
    assert_ne!(port.tiocmget().unwrap() & TIOCM_CTS, 0);

    // Without loopback the bytes only leave.
    assert_eq!(port.write(b"hi"), Ok(2));
    assert!(wait_for(|| engine.lock().unwrap().wire == b"hi"));
    assert!(wait_for(|| port.tx_empty()));
    assert!(received.lock().unwrap().is_empty());
    // Once all is sent, the transmit interrupts are off again.
    assert!(wait_for(|| reg(SE_GENI_TX_WATERMARK_REG) == 0
        && reg(SE_GENI_M_IRQ_EN)
            & (M_TX_FIFO_WATERMARK_EN | M_CMD_DONE_EN)
            == 0));

    // Loopback at 115200 baud: a divider of 2 from 7.3728 MHz.
    port.tiocmset(TIOCM_LOOP, 0).unwrap();
    port.set_termios(at(115_200, CS8)).unwrap();
    assert_eq!(reg(SE_UART_LOOPBACK_CFG), RX_TX_CTS_RTS_SORTED);
    assert_eq!(reg(GENI_SER_M_CLK_CFG), (2 << CLK_DIV_SHFT) | SER_CLK_EN);
    // More than the FIFO holds (64 bytes) at once: one command for all
    // of it, fed by the watermark interrupts.
    let data: Vec<u8> = (0..300u32).map(|i| (i * 7 + 3) as u8).collect();
    assert_eq!(port.write(&data), Ok(data.len()));
    assert!(
        wait_for(|| received.lock().unwrap().len() >= data.len()),
        "received {} of {} bytes",
        received.lock().unwrap().len(),
        data.len()
    );
    assert_eq!(*received.lock().unwrap(), data);
    assert_eq!(engine.lock().unwrap().tx_commands, [2, 300]);
    // Then in pieces of odd sizes, while earlier ones are under way.
    received.lock().unwrap().clear();
    let mut sent = 0;
    for piece in data.chunks(37) {
        sent += port.write(piece).unwrap();
    }
    assert_eq!(sent, data.len());
    assert!(wait_for(|| received.lock().unwrap().len() >= data.len()));
    assert_eq!(*received.lock().unwrap(), data);
    assert_eq!(
        engine.lock().unwrap().wire[2..],
        [&data[..], &data[..]].concat()
    );
    // Each command covers what was waiting when it started, and they
    // add up to what was written.
    let commands = engine.lock().unwrap().tx_commands.clone();
    assert_eq!(commands.iter().sum::<u32>() as usize, 2 + 2 * data.len());

    // Parity, word length, stop bits and flow control.
    port.set_termios(at(115_200, CS7 | PARENB | PARODD | CSTOPB | CRTSCTS))
        .unwrap();
    assert_eq!(reg(SE_UART_TX_TRANS_CFG), UART_TX_PAR_EN);
    assert_eq!(reg(SE_UART_RX_TRANS_CFG), UART_RX_PAR_EN);
    assert_eq!(reg(SE_UART_TX_PARITY_CFG), PAR_CALC_EN | PAR_ODD);
    assert_eq!(reg(SE_UART_RX_PARITY_CFG), PAR_CALC_EN | PAR_ODD);
    assert_eq!(reg(SE_UART_TX_WORD_LEN), 7);
    assert_eq!(reg(SE_UART_RX_WORD_LEN), 7);
    assert_eq!(reg(SE_UART_TX_STOP_BIT_LEN), TX_STOP_BIT_LEN_2);
    // Linux's PAR_ODD is the bit of PAR_CALC_EN; space parity is not.
    port.set_termios(at(115_200, CS8 | PARENB | CMSPAR))
        .unwrap();
    assert_eq!(reg(SE_UART_TX_PARITY_CFG), PAR_CALC_EN | PAR_SPACE);
    assert_eq!(reg(SE_UART_RX_PARITY_CFG), PAR_CALC_EN | PAR_SPACE);
    assert_eq!(reg(SE_UART_TX_TRANS_CFG), UART_TX_PAR_EN | UART_CTS_MASK);
    // A rate the engine cannot reach is clamped to the driver's range.
    let settings = port.set_termios(at(50, CS8)).unwrap();
    assert_eq!(serial::tty_termios_baud_rate(&settings), 9600);
    assert_eq!(settings.c_cflag & CSIZE, CS8);

    // The last close stops both commands and turns the clocks off.
    port.close();
    assert!(!engine.lock().unwrap().s_active);
    assert!(!engine.lock().unwrap().m_active);
    assert!(!qup.any_clock_on());
    assert!(bus.unbind(c"a80000.geni-debug-uart"));
    assert!(port_named("ttyMSM0").is_none());
    assert!(bus.unbind(c"ac0000.geniqup"));
    assert_eq!(
        qup.unclocked.load(std::sync::atomic::Ordering::Acquire),
        0,
        "a register was touched with its clocks off"
    );
}

#[test]
fn a_uart_behind_an_iommu_moves_its_bytes_by_dma() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let engine = Arc::new(Mutex::new(Engine::default()));
    let qup = uart_qup(engine.clone());
    let bus = bind(qup::tree_with_dma(|tree| {
        qup::engine_node(tree, "qcom,geni-uart", |_| {});
    }));
    let port = port_named("ttyHS0").expect("the port is ttyHS0");
    let received = Arc::new(Mutex::new(Vec::new()));
    let sink = received.clone();
    port.open(Arc::new(move |bytes: &[u8]| {
        sink.lock().unwrap().extend_from_slice(bytes)
    }))
    .unwrap();
    let reg = |offset| qup.engine.get(offset, 4) as u32;
    assert_eq!(reg(SE_GENI_DMA_MODE_EN) & GENI_DMA_MODE_EN, 1);
    assert!(engine.lock().unwrap().s_active);
    assert!(
        engine.lock().unwrap().rx_armed,
        "the receive buffer is armed"
    );
    assert_eq!(reg(SE_DMA_RX_LEN) as usize, DMA_RX_BUF_SIZE);

    port.tiocmset(TIOCM_LOOP, 0).unwrap();
    port.set_termios(at(115_200, CS8)).unwrap();
    // More than a receive buffer holds, at once and then in pieces.
    let data: Vec<u8> = (0..3000u32).map(|i| (i * 13 + 5) as u8).collect();
    assert_eq!(port.write(&data), Ok(data.len()));
    for piece in data.chunks(301) {
        let mut left = piece;
        while !left.is_empty() {
            let sent = port.write(left).unwrap();
            left = &left[sent..];
        }
    }
    assert!(
        wait_for(|| received.lock().unwrap().len() >= 2 * data.len()),
        "received {} of {} bytes",
        received.lock().unwrap().len(),
        2 * data.len()
    );
    assert_eq!(*received.lock().unwrap(), [&data[..], &data[..]].concat());
    assert!(wait_for(|| port.tx_empty()));
    let state = engine.lock().unwrap();
    assert_eq!(state.wire, [&data[..], &data[..]].concat());
    assert!(state.tx_dma >= 2, "{} transmit DMA transfers", state.tx_dma);
    drop(state);

    port.close();
    assert!(!engine.lock().unwrap().s_active);
    assert!(!qup.any_clock_on());
    assert!(bus.unbind(c"a80000.geni-uart"));
    assert!(bus.unbind(c"ac0000.geniqup"));
    assert_eq!(
        qup.unclocked.load(std::sync::atomic::Ordering::Acquire),
        0,
        "a register was touched with its clocks off"
    );
}

#[test]
fn ports_take_their_lines_from_the_aliases() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let engine = Arc::new(Mutex::new(Engine::default()));

    // The debug port must be serial0.
    let qup = uart_qup(engine.clone());
    let bus = bind(tree("qcom,geni-debug-uart", &["serial1"]));
    assert!(port_named("ttyMSM1").is_none() && port_named("ttyMSM0").is_none());
    assert!(bus.unbind(c"ac0000.geniqup"));
    drop(qup);

    // Another port takes its alias's number.
    let qup = uart_qup(engine.clone());
    let bus = bind(tree("qcom,geni-uart", &["serial0", "serial3"]));
    let port = port_named("ttyHS0").expect("serial0 is ttyHS0");
    assert!(port_named("ttyHS3").is_none());
    assert!(bus.unbind(c"a80000.geni-uart"));
    assert!(bus.unbind(c"ac0000.geniqup"));
    drop((qup, port));

    // Without one, the first after the highest serial alias.
    let qup = uart_qup(engine.clone());
    let bus = bind(qup::tree_with_aliases(
        &[("serial2", "/elsewhere")],
        |tree| {
            qup::engine_node(tree, "qcom,geni-uart", |_| {});
        },
    ));
    assert!(port_named("ttyHS3").is_some());
    assert!(bus.unbind(c"a80000.geni-uart"));
    assert!(port_named("ttyHS3").is_none());
    assert!(bus.unbind(c"ac0000.geniqup"));
    assert_eq!(qup.unclocked.load(std::sync::atomic::Ordering::Acquire), 0);
}

#[test]
fn a_frame_takes_the_time_its_bits_do() {
    // 8N1 at 115200 baud: 10 bits, 86.8 us a byte; 64 bytes of FIFO plus
    // Linux's 20 ms, and three FIFO words more.
    let timeout = poll_timeout_us(CS8, 115_200, 16, 32);
    let base = (86_806u64 * 64 + 20_000_000).div_ceil(1000);
    assert_eq!(timeout, base + 3 * base / 16);
    // Parity and a second stop bit lengthen each frame.
    assert!(poll_timeout_us(CS8 | PARENB | CSTOPB, 115_200, 16, 32) > timeout);
}
