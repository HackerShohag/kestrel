// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the GENI I2C driver against a simulated QUP whose engine
//! runs the I2C firmware, with chips on its bus.

use std::boxed::Box;
use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use kernel::i2c::{
    I2C_FUNC_I2C, I2C_FUNC_SMBUS_BYTE_DATA, I2C_FUNC_SMBUS_QUICK, I2C_M_RD, I2C_SMBUS_BYTE_DATA,
    I2C_SMBUS_READ, I2cAdapter, I2cMsg, I2cSmbusData,
};
use kernel::platform::Bus;
use kernel::prelude::*;
use kestrel_qcom_soc::qcom_geni_se::*;
use kestrel_qcom_soc::testing::qup::{self, FIFO_DEPTH, FakeQup};

use crate::i2c_qcom_geni::clk_fld_for;

/// The simulated QUP is global: one test at a time.
static SERIAL: Mutex<()> = Mutex::new(());

const SE_I2C_TX_TRANS_LEN: usize = 0x26c;
const SE_I2C_RX_TRANS_LEN: usize = 0x270;
const SE_I2C_SCL_COUNTERS: usize = 0x278;

/// A command the engine ran: the address, read or write, the bytes, and
/// whether it ended with the bus held for a repeated start.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Command {
    addr: u16,
    read: bool,
    bytes: Vec<u8>,
    stretch: bool,
}

/// A chip: 256 registers and a register pointer, as an EEPROM's.
struct Chip {
    regs: [u8; 256],
    pointer: u8,
}

/// The engine running the I2C firmware.
#[derive(Default)]
struct Engine {
    chips: BTreeMap<u16, Chip>,
    /// An address whose chip holds the bus: its commands never finish.
    stuck: Option<u16>,
    status: u32,
    rx_fifo: VecDeque<u32>,
    rx_pending: VecDeque<u8>,
    /// The write command under way: its address, length and bytes so far.
    tx: Option<(u16, usize, Vec<u8>, bool)>,
    /// The read command under way, for the log once it is drained.
    rx: Option<Command>,
    gp_length: u32,
    log: Vec<Command>,
    cancels: u32,
    /// The DMA status registers.
    dm_tx: u32,
    dm_rx: u32,
    /// Messages that went through DMA.
    dma_commands: u32,
    /// DMA state machine resets.
    fsm_resets: u32,
}

impl Engine {
    /// Move up to a FIFO's worth of pending bytes into the FIFO, and say
    /// so: the watermark interrupt, or the last bytes and done.
    fn fill_rx(&mut self) {
        while self.rx_fifo.len() < FIFO_DEPTH as usize && !self.rx_pending.is_empty() {
            let mut word = [0u8; 4];
            for byte in &mut word {
                match self.rx_pending.pop_front() {
                    Some(value) => *byte = value,
                    None => break,
                }
            }
            self.rx_fifo.push_back(u32::from_le_bytes(word));
        }
        if self.rx_pending.is_empty() {
            self.status |= M_RX_FIFO_LAST_EN | M_CMD_DONE_EN;
            if let Some(command) = self.rx.take() {
                self.log.push(command);
            }
        } else {
            self.status |= M_RX_FIFO_WATERMARK_EN;
        }
    }

    /// A write's bytes reached the chip.
    fn finish_tx(&mut self, addr: u16, bytes: Vec<u8>, stretch: bool) {
        let chip = self.chips.get_mut(&addr).unwrap();
        if let Some((&pointer, data)) = bytes.split_first() {
            chip.pointer = pointer;
            for &value in data {
                chip.regs[usize::from(chip.pointer)] = value;
                chip.pointer = chip.pointer.wrapping_add(1);
            }
        }
        self.log.push(Command {
            addr,
            read: false,
            bytes,
            stretch,
        });
    }

    /// The DMA address the driver programmed at `low` (and `low + 4`).
    fn pointer(region: &kernel::io::fake::Region, low: usize) -> u64 {
        region.get(low, 4) | region.get(low + 4, 4) << 32
    }

    /// The driver started the receive DMA: the read's bytes go to memory.
    fn rx_dma(&mut self, region: &kernel::io::fake::Region) -> bool {
        let Some(command) = self.rx.take() else {
            return false;
        };
        let address = Engine::pointer(region, SE_DMA_RX_PTR_L);
        assert!(
            kernel::dma::fake::device_write(address, &command.bytes),
            "the IOMMU let the engine write"
        );
        self.rx_pending.clear();
        self.log.push(command);
        self.dma_commands += 1;
        self.dm_rx |= RX_DMA_DONE;
        true
    }

    /// The driver started the transmit DMA: the engine reads the bytes.
    fn tx_dma(&mut self, region: &kernel::io::fake::Region) -> bool {
        let Some((addr, len, _, stretch)) = self.tx.take() else {
            return false;
        };
        let address = Engine::pointer(region, SE_DMA_TX_PTR_L);
        let bytes = kernel::dma::fake::device_read(address, len).expect("the IOMMU let it read");
        self.finish_tx(addr, bytes, stretch);
        self.dma_commands += 1;
        self.dm_tx |= TX_DMA_DONE;
        true
    }

    fn start(&mut self, region: &kernel::io::fake::Region, cmd: u32) -> bool {
        let dma = region.get(SE_GENI_DMA_MODE_EN, 4) as u32 & GENI_DMA_MODE_EN != 0;
        let opcode = cmd >> M_OPCODE_SHFT;
        let params = cmd & M_PARAMS_MSK;
        let addr = ((params >> 9) & 0x7f) as u16;
        let stretch = params & (1 << 2) != 0;
        if self.stuck == Some(addr) {
            return false;
        }
        let Some(chip) = self.chips.get_mut(&addr) else {
            // Nobody acknowledged the address.
            self.gp_length = 0;
            self.status |= M_GP_IRQ_1_EN | M_CMD_FAILURE_EN | M_CMD_DONE_EN;
            return true;
        };
        match opcode {
            2 => {
                let len = region.get(SE_I2C_RX_TRANS_LEN, 4) as usize;
                let bytes: Vec<u8> = (0..len)
                    .map(|_| {
                        let value = chip.regs[usize::from(chip.pointer)];
                        chip.pointer = chip.pointer.wrapping_add(1);
                        value
                    })
                    .collect();
                self.rx_pending = bytes.iter().copied().collect();
                self.rx = Some(Command {
                    addr,
                    read: true,
                    bytes,
                    stretch,
                });
                if dma {
                    // The bytes wait for the receive DMA.
                    return false;
                }
                self.fill_rx();
                true
            }
            1 => {
                let len = region.get(SE_I2C_TX_TRANS_LEN, 4) as usize;
                self.tx = Some((addr, len, Vec::new(), stretch));
                false
            }
            _ => panic!("unexpected I2C opcode {opcode}"),
        }
    }

    /// A word written to the transmit FIFO; the command finishes with
    /// its last byte.
    fn push_tx(&mut self, word: u32) -> bool {
        let Some((addr, len, bytes, stretch)) = self.tx.as_mut() else {
            panic!("transmit FIFO written without a write command");
        };
        for byte in word.to_le_bytes() {
            if bytes.len() < *len {
                bytes.push(byte);
            }
        }
        if bytes.len() < *len {
            return false;
        }
        let (addr, bytes, stretch) = (*addr, core::mem::take(bytes), *stretch);
        self.tx = None;
        self.finish_tx(addr, bytes, stretch);
        self.status &= !M_TX_FIFO_WATERMARK_EN;
        self.status |= M_CMD_DONE_EN;
        true
    }
}

/// Raise the engine's interrupt from another thread, as the hardware
/// would: never inside the register access that caused it.
fn raise() {
    std::thread::spawn(|| kernel::irq::fake::raise(qup::ENGINE_SPI + 32));
}

/// A QUP whose engine runs the I2C firmware with `engine`'s chips.
fn i2c_qup(engine: Arc<Mutex<Engine>>) -> FakeQup {
    qup::fake_qup(
        GENI_SE_I2C,
        Some(Box::new(move |region, offset, _, write| {
            let mut engine = engine.lock().unwrap();
            let interrupt = match (offset, write) {
                (SE_GENI_M_IRQ_STATUS, None) => return Some(u64::from(engine.status)),
                (SE_GENI_RX_FIFO_STATUS, None) => return Some(engine.rx_fifo.len() as u64),
                (SE_GENI_RX_FIFON, None) => {
                    return Some(u64::from(engine.rx_fifo.pop_front().unwrap_or(0)));
                }
                (SE_GENI_M_GP_LENGTH, None) => return Some(u64::from(engine.gp_length)),
                (SE_GENI_M_CMD0, Some(cmd)) => {
                    region.set(offset, 4, cmd);
                    engine.start(region, cmd as u32)
                }
                (SE_GENI_TX_WATERMARK_REG, Some(value)) => {
                    region.set(offset, 4, value);
                    if value != 0 && engine.tx.is_some() {
                        engine.status |= M_TX_FIFO_WATERMARK_EN;
                        true
                    } else {
                        false
                    }
                }
                (SE_GENI_TX_FIFON, Some(word)) => engine.push_tx(word as u32),
                (SE_DMA_TX_IRQ_STAT, None) => return Some(u64::from(engine.dm_tx)),
                (SE_DMA_RX_IRQ_STAT, None) => return Some(u64::from(engine.dm_rx)),
                (SE_DMA_TX_IRQ_CLR, Some(bits)) => {
                    engine.dm_tx &= !(bits as u32);
                    false
                }
                (SE_DMA_RX_IRQ_CLR, Some(bits)) => {
                    engine.dm_rx &= !(bits as u32);
                    false
                }
                (SE_DMA_TX_LEN, Some(len)) => {
                    region.set(offset, 4, len);
                    engine.tx_dma(region)
                }
                (SE_DMA_RX_LEN, Some(len)) => {
                    region.set(offset, 4, len);
                    engine.rx_dma(region)
                }
                (SE_DMA_TX_FSM_RST, Some(_)) => {
                    engine.fsm_resets += 1;
                    engine.dm_tx |= TX_RESET_DONE;
                    true
                }
                (SE_DMA_RX_FSM_RST, Some(_)) => {
                    engine.fsm_resets += 1;
                    engine.dm_rx |= RX_RESET_DONE;
                    true
                }
                (SE_GENI_M_IRQ_CLEAR, Some(bits)) => {
                    engine.status &= !(bits as u32);
                    // The FIFOs ask again while there is more to move.
                    let mut again = false;
                    if engine.rx_fifo.is_empty() && !engine.rx_pending.is_empty() {
                        engine.fill_rx();
                        again = true;
                    }
                    if engine.tx.is_some() && region.get(SE_GENI_TX_WATERMARK_REG, 4) != 0 {
                        engine.status |= M_TX_FIFO_WATERMARK_EN;
                        again = true;
                    }
                    again
                }
                (SE_GENI_M_CMD_CTRL_REG, Some(value)) if value as u32 & M_GENI_CMD_CANCEL != 0 => {
                    engine.cancels += 1;
                    engine.tx = None;
                    engine.rx = None;
                    engine.rx_pending.clear();
                    engine.status |= M_CMD_CANCEL_EN;
                    true
                }
                _ => return None,
            };
            if interrupt {
                raise();
            }
            Some(0)
        })),
    )
}

fn engine_with_chips() -> Arc<Mutex<Engine>> {
    let mut engine = Engine::default();
    let mut regs = [0u8; 256];
    for (i, reg) in regs.iter_mut().enumerate() {
        *reg = i as u8 ^ 0x5a;
    }
    engine.chips.insert(0x50, Chip { regs, pointer: 0 });
    engine.stuck = Some(0x52);
    Arc::new(Mutex::new(engine))
}

/// The tree: the engine as an I2C controller at 400 kHz, with an EEPROM
/// at 0x50.
fn tree(frequency: Option<u32>) -> kestrel_core::fdt::Fdt<'static> {
    qup::tree(|tree| {
        qup::engine_node(tree, "qcom,geni-i2c", |tree| {
            if let Some(frequency) = frequency {
                tree.cells("clock-frequency", &[frequency]);
            }
            tree.cells("#address-cells", &[1]);
            tree.cells("#size-cells", &[0]);
            tree.begin("eeprom@50");
            tree.strings("compatible", &["test,eeprom"]);
            tree.cells("reg", &[0x50]);
            tree.end();
        })
    })
}

/// [`tree`] at 400 kHz with the wrapper behind an IOMMU.
fn dma_tree() -> kestrel_core::fdt::Fdt<'static> {
    qup::tree_with_dma(|tree| {
        qup::engine_node(tree, "qcom,geni-i2c", |tree| {
            tree.cells("clock-frequency", &[400_000]);
        })
    })
}

/// Bind the wrapper and the I2C driver on a bus of their own.
fn bind(tree: kestrel_core::fdt::Fdt<'static>) -> &'static Bus {
    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.populate(tree);
    kestrel_qcom_soc::qcom_geni_se::THIS_MODULE.init_on(bus);
    crate::i2c_qcom_geni::THIS_MODULE.init_on(bus);
    bus
}

fn geni_adapter() -> I2cAdapter {
    let index = I2cAdapter::indices()
        .into_iter()
        .find(|&index| {
            I2cAdapter::get(index).is_ok_and(|adapter| adapter.name().to_str() == Ok("Geni-I2C"))
        })
        .expect("the GENI adapter");
    (*I2cAdapter::get(index).unwrap()).clone()
}

#[test]
fn transfers_reach_the_chips_through_the_fifos() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let engine = engine_with_chips();
    let qup = i2c_qup(engine.clone());
    let bus = bind(tree(Some(400_000)));
    let adapter = geni_adapter();
    assert_eq!(
        adapter.functionality() & (I2C_FUNC_I2C | I2C_FUNC_SMBUS_BYTE_DATA | I2C_FUNC_SMBUS_QUICK),
        I2C_FUNC_I2C | I2C_FUNC_SMBUS_BYTE_DATA
    );

    // Set up as Linux sets it up: 15-word watermarks, bytes packed four
    // to a word, MSB first.
    let reg = |offset| qup.engine.get(offset, 4) as u32;
    assert_eq!(reg(SE_GENI_RX_WATERMARK_REG), FIFO_DEPTH - 1);
    assert_eq!(reg(SE_GENI_RX_RFR_WATERMARK_REG), FIFO_DEPTH);
    assert_eq!(
        (reg(SE_GENI_TX_PACKING_CFG0), reg(SE_GENI_TX_PACKING_CFG1)),
        packing_cfg(8, 4, true).unwrap()
    );

    // A write, then a write and read with a repeated start.
    let mut write = [0x10, 1, 2, 3];
    assert_eq!(adapter.master_send(0x50, 0, &write), Ok(4));
    let mut pointer = [0x0f];
    let mut data = [0u8; 5];
    let mut msgs = [
        I2cMsg::write(0x50, 0, &mut pointer),
        I2cMsg::read(0x50, I2C_M_RD, &mut data),
    ];
    assert_eq!(adapter.transfer(&mut msgs), Ok(2));
    assert_eq!(data, [0x0f ^ 0x5a, 1, 2, 3, 0x13 ^ 0x5a]);
    // 400 kHz from 19.2 MHz (level 2): divider 2, counters 5, 11, 22.
    assert_eq!(reg(SE_GENI_CLK_SEL), 2);
    assert_eq!(reg(GENI_SER_M_CLK_CFG), (2 << CLK_DIV_SHFT) | SER_CLK_EN);
    assert_eq!(reg(SE_I2C_SCL_COUNTERS), (5 << 20) | (11 << 10) | 22);

    // More than the FIFOs hold: the watermark interrupts move the rest.
    let mut long = [0u8; 150];
    long[0] = 0x20;
    for (i, byte) in long.iter_mut().enumerate().skip(1) {
        *byte = i as u8;
    }
    assert_eq!(adapter.master_send(0x50, 0, &long), Ok(150));
    let mut back = [0u8; 149];
    write[0] = 0x20;
    let mut msgs = [
        I2cMsg::write(0x50, 0, &mut write[..1]),
        I2cMsg::read(0x50, I2C_M_RD, &mut back),
    ];
    assert_eq!(adapter.transfer(&mut msgs), Ok(2));
    assert_eq!(back[..], long[1..]);

    // SMBus, emulated with I2C messages.
    let mut smbus = I2cSmbusData::default();
    adapter
        .smbus_xfer(
            0x50,
            0,
            I2C_SMBUS_READ,
            0x21,
            I2C_SMBUS_BYTE_DATA,
            &mut smbus,
        )
        .unwrap();
    assert_eq!(smbus.byte(), 2);

    // Nobody at 0x51: ENXIO, and no cancel (the command ended).
    assert_eq!(adapter.master_send(0x51, 0, &[0]), Err(ENXIO));
    // A chip holding the bus at 0x52: the command is cancelled.
    assert_eq!(adapter.master_recv(0x52, 0, &mut [0u8; 2]), Err(ETIMEDOUT));

    let engine_state = engine.lock().unwrap();
    assert_eq!(engine_state.cancels, 1);
    let log = &engine_state.log;
    assert_eq!(
        log[1],
        Command {
            addr: 0x50,
            read: false,
            bytes: vec![0x0f],
            stretch: true
        }
    );
    assert!(log[2].read && !log[2].stretch);
    drop(engine_state);
    assert_eq!(qup.unclocked.load(Ordering::Acquire), 0);

    // Unbinding takes the adapter away and turns the engine off.
    assert!(bus.unbind(c"a80000.geni-i2c"));
    assert!(I2cAdapter::get(adapter.index()).is_err());
    assert_eq!(adapter.master_send(0x50, 0, &[0]), Err(ENODEV));
    assert!(!qup.clocks_on());
    assert!(bus.unbind(c"ac0000.geniqup"));
    assert!(!qup.any_clock_on());
    assert_eq!(qup.unclocked.load(Ordering::Acquire), 0);
}

#[test]
fn long_messages_go_through_dma_behind_an_iommu() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let engine = engine_with_chips();
    let qup = i2c_qup(engine.clone());
    let bus = bind(dma_tree());
    let adapter = geni_adapter();

    // 40 bytes out and 33 back: both long enough for DMA.
    let mut long = [0u8; 40];
    long[0] = 0x40;
    for (i, byte) in long.iter_mut().enumerate().skip(1) {
        *byte = 0x80 | i as u8;
    }
    assert_eq!(adapter.master_send(0x50, 0, &long), Ok(40));
    let mut pointer = [0x40];
    let mut back = [0u8; 33];
    let mut msgs = [
        I2cMsg::write(0x50, 0, &mut pointer),
        I2cMsg::read(0x50, I2C_M_RD, &mut back),
    ];
    assert_eq!(adapter.transfer(&mut msgs), Ok(2));
    assert_eq!(back[..], long[1..34]);
    // The pointer write is short: it went through the FIFO.
    assert_eq!(engine.lock().unwrap().dma_commands, 2);

    // A stuck chip: the DMA command is cancelled and its state machine
    // reset.
    assert_eq!(adapter.master_recv(0x52, 0, &mut [0u8; 40]), Err(ETIMEDOUT));
    let state = engine.lock().unwrap();
    assert_eq!((state.cancels, state.fsm_resets), (1, 1));
    drop(state);
    assert_eq!(qup.unclocked.load(Ordering::Acquire), 0);
    assert!(bus.unbind(c"a80000.geni-i2c"));
    assert!(bus.unbind(c"ac0000.geniqup"));
}

#[test]
fn without_a_frequency_the_bus_runs_at_100_khz() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    let qup = i2c_qup(engine_with_chips());
    let bus = bind(tree(None));
    let adapter = geni_adapter();
    assert_eq!(adapter.master_send(0x50, 0, &[0]), Ok(1));
    let reg = |offset| qup.engine.get(offset, 4) as u32;
    assert_eq!(reg(GENI_SER_M_CLK_CFG), (7 << CLK_DIV_SHFT) | SER_CLK_EN);
    assert_eq!(reg(SE_I2C_SCL_COUNTERS), (10 << 20) | (12 << 10) | 26);
    assert!(bus.unbind(c"ac0000.geniqup"));
    assert!(!qup.any_clock_on());
}

#[test]
fn engines_that_cannot_do_i2c_are_refused() {
    let _serial = SERIAL.lock().unwrap_or_else(|poison| poison.into_inner());
    // An engine loaded with the UART firmware.
    let qup = qup::fake_qup(GENI_SE_UART, None);
    let bus = bind(tree(Some(400_000)));
    let bound = bus
        .devices()
        .iter()
        .find(|(dev, _, _)| dev.to_str() == Ok("a80000.geni-i2c"))
        .and_then(|(_, _, driver)| *driver);
    assert_eq!(bound, None);
    // Probe failed: its clocks went off again; the wrapper's are its own.
    assert!(!qup.clocks_on());
    assert!(bus.unbind(c"ac0000.geniqup"));
    assert!(!qup.any_clock_on());

    // One whose FIFOs are disabled, which only GPI DMA can drive.
    let qup = qup::fake_qup(GENI_SE_I2C, None);
    qup.engine
        .set(GENI_IF_DISABLE_RO, 4, u64::from(FIFO_IF_DISABLE));
    let bus = bind(tree(Some(400_000)));
    assert!(I2cAdapter::indices().into_iter().all(|index| {
        I2cAdapter::get(index).is_ok_and(|adapter| adapter.name().to_str() != Ok("Geni-I2C"))
    }));
    assert!(bus.unbind(c"ac0000.geniqup"));
    assert_eq!(qup.unclocked.load(Ordering::Acquire), 0);

    // A bus rate neither clock map has.
    let qup = i2c_qup(engine_with_chips());
    let bus = bind(tree(Some(3_400_000)));
    assert!(!qup.clocks_on());
    assert!(bus.unbind(c"ac0000.geniqup"));
}

#[test]
fn the_clock_maps_are_linuxs() {
    let (source, fld) = clk_fld_for(19_200_000, 1_000_000);
    let fld = fld.unwrap();
    assert_eq!(source, 19_200_000);
    assert_eq!(
        (fld.clk_div, fld.t_high_cnt, fld.t_low_cnt, fld.t_cycle_cnt),
        (1, 2, 8, 18)
    );
    // 32 MHz only when the clock already runs at it.
    let (source, fld) = clk_fld_for(32_000_000, 100_000);
    let fld = fld.unwrap();
    assert_eq!(source, 32_000_000);
    assert_eq!(
        (fld.clk_div, fld.t_high_cnt, fld.t_low_cnt, fld.t_cycle_cnt),
        (12, 9, 10, 26)
    );
    assert_eq!(clk_fld_for(100_000_000, 400_000).0, 19_200_000);
    assert!(clk_fld_for(19_200_000, 3_400_000).1.is_none());
}
