// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests of the phone's SMMU (Arm's MMU-500). Two devices run behind
//! it all the time: the display, which the boot loader left scanning out
//! of the framebuffer and which reaches that, and only that, through a
//! space of the core's, and the USB controller, through its driver's
//! space; neither may fault. Elsewhere there is no MMU-500
//! and those tests say so. The buffer test runs wherever DMA does; on the
//! phone, whose SMMU does not snoop the caches, it goes through the
//! uncached pages. The last test makes a serial engine read memory it
//! was given and lost, and checks that the SMMU stopped and recorded it.

use alloc::string::String;
use alloc::vec::Vec;
use core::time::Duration;

use kernel::device::Core;
use kernel::platform::{self, Adapter, BUS};
use kernel::prelude::*;
use kestrel_core::dma::{self, DmaFault, DmaSpace, Stream};
use kestrel_core::sync::SpinLock;
use kestrel_qcom_soc::qcom_geni_se::{
    GENI_SE_DMA_AHB_ERR_EN, GENI_SE_DMA_DONE_EN, GENI_SE_DMA_EOT_EN, GeniSe, SE_DMA_TX_FSM_RST,
    SE_DMA_TX_IRQ_CLR, SE_DMA_TX_IRQ_EN_CLR, SE_DMA_TX_IRQ_STAT, TX_DMA_DONE, TX_EOT,
    TX_RESET_DONE, TX_SBE, XferMode,
};

/// Streams of the phone that are in use all the time (`iommus` in
/// sdm845.dtsi): the first USB controller's, which carries the console, and
/// the display controller's two, which the core keeps.
const BUSY_DEVICES: [(&str, Stream); 3] = [
    ("the USB controller", Stream { id: 0x740, mask: 0 }),
    (
        "the display",
        Stream {
            id: 0x880,
            mask: 0x8,
        },
    ),
    (
        "the display",
        Stream {
            id: 0xc80,
            mask: 0x8,
        },
    ),
];

/// Whether the core drives an MMU-500; prints why not if not.
fn have_smmu() -> bool {
    let present = kestrel_core::boot::device_tree()
        .is_some_and(|tree| tree.compatible("arm,mmu-500").is_some());
    if !present || !dma::available() {
        kestrel_core::kprintln!("        (no MMU-500 driven here; not exercised)");
        return false;
    }
    true
}

/// The SMMU recorded no fault from the devices in use since boot; any
/// other fault (a device the boot loader left running, now blocked) is
/// listed.
pub fn busy_devices_do_not_fault() -> Result<(), String> {
    if !have_smmu() {
        return Ok(());
    }
    let faults = dma::faults();
    for fault in &faults {
        kestrel_core::kprintln!(
            "        blocked: stream {:#x} {} {:#x}",
            fault.requester,
            if fault.write { "writing" } else { "reading" },
            fault.address
        );
    }
    for fault in &faults {
        let stream = Stream {
            id: fault.requester,
            mask: 0,
        };
        if let Some((device, _)) = BUSY_DEVICES.iter().find(|(_, held)| held.overlaps(stream)) {
            return Err(alloc::format!(
                "{device} faulted at {:#x} (stream {:#x})",
                fault.address,
                fault.requester
            ));
        }
    }
    Ok(())
}

/// A buffer reads back what was written across its pages, and memory a
/// freed buffer held comes back zeroed in the next one.
pub fn buffers_read_back_and_come_back_zeroed() -> Result<(), String> {
    if !dma::available() {
        kestrel_core::kprintln!("        (no IOMMU; not exercised)");
        return Ok(());
    }
    kestrel_core::kprintln!(
        "        (the devices {} the caches)",
        if dma::coherent() {
            "snoop"
        } else {
            "do not snoop"
        }
    );
    let space = DmaSpace::new().map_err(|why| alloc::format!("no space: {why:?}"))?;
    let len = 2 * 4096 + 100;
    let pattern: alloc::vec::Vec<u8> = (0..len).map(|at| (at % 251) as u8 + 1).collect();
    let buffer = space
        .allocate(len, true)
        .map_err(|why| alloc::format!("no buffer: {why:?}"))?;
    buffer.write(0, &pattern);
    let mut back = alloc::vec![0u8; len];
    buffer.read(0, &mut back);
    if back != pattern {
        return Err("the buffer did not read back what was written".into());
    }
    let mut part = [0u8; 16];
    buffer.read(4096 - 8, &mut part);
    if part[..] != pattern[4096 - 8..4096 + 8] {
        return Err("a read across a page boundary went wrong".into());
    }
    drop(buffer);
    let again = space
        .allocate(len, true)
        .map_err(|why| alloc::format!("no second buffer: {why:?}"))?;
    again.read(0, &mut back);
    if back.iter().any(|&byte| byte != 0) {
        return Err("a new buffer was not zeroed".into());
    }
    Ok(())
}

/// The QUP wrapper of the fuel gauge's bus (i2c10), whose engines do DMA
/// through it.
const FUEL_GAUGE_QUP: &str = "geniqup@ac0000";

/// A 32-byte read from the fuel gauge goes through the I2C engine's DMA:
/// its wrapper's streams are attached to a space, the bytes agree with
/// the same registers read through the FIFOs, and the SMMU blocked
/// nothing. Read-only, like the other gauge test.
pub fn a_long_i2c_read_goes_through_the_smmu() -> Result<(), String> {
    if !have_smmu() {
        return Ok(());
    }
    if !dma::masters()
        .iter()
        .any(|path| path.ends_with(FUEL_GAUGE_QUP))
    {
        return Err(alloc::format!(
            "{FUEL_GAUGE_QUP} is not a DMA master: {:?}",
            dma::masters()
        ));
    }
    let adapter = kernel::i2c::I2cAdapter::get(super::qup::FUEL_GAUGE_BUS)
        .map_err(|error| alloc::format!("{error:?}"))?;
    // From Temperature() (0x02) on: 32 bytes, long enough for DMA.
    let mut block = [0u8; 32];
    super::qup::read_registers(&adapter, super::qup::FUEL_GAUGE, 0x02, &mut block)
        .map_err(|error| alloc::format!("the long read: {error:?}"))?;
    let mut word = [0u8; 2];
    super::qup::read_registers(&adapter, super::qup::FUEL_GAUGE, 0x04, &mut word)
        .map_err(|error| alloc::format!("Voltage(): {error:?}"))?;
    let fifo = i32::from(u16::from_le_bytes(word));
    let long = i32::from(u16::from_le_bytes([block[2], block[3]]));
    kestrel_core::kprintln!("        Voltage(): {long} mV by DMA, {fifo} mV through the FIFO");
    let faults = dma::faults();
    if let Some(fault) = faults.first() {
        return Err(alloc::format!(
            "the SMMU blocked stream {:#x} at {:#x}",
            fault.requester,
            fault.address
        ));
    }
    if (long - fifo).abs() > 50 {
        return Err(alloc::format!(
            "the long read says {long} mV, the short one {fifo} mV"
        ));
    }
    Ok(())
}

/// The QUP wrapper of the Bluetooth UART (uart6, `ttyHS1`).
const BLUETOOTH_QUP: &str = "geniqup@8c0000";

/// The Bluetooth UART (`qcom,geni-uart`) receives by DMA: opening it
/// arms the receive DMA through the SMMU and closing it stops the
/// transfer, with nothing blocked. Nothing is sent: the Bluetooth chip
/// on the port is off.
pub fn the_bluetooth_uart_receives_by_dma() -> Result<(), String> {
    if !have_smmu() {
        return Ok(());
    }
    if !dma::masters()
        .iter()
        .any(|path| path.ends_with(BLUETOOTH_QUP))
    {
        return Err(alloc::format!(
            "{BLUETOOTH_QUP} is not a DMA master: {:?}",
            dma::masters()
        ));
    }
    let port = kernel::serial::ports()
        .into_iter()
        .find(|port| port.name() == "ttyHS1")
        .ok_or("no ttyHS1")?;
    port.open(alloc::sync::Arc::new(|_: &[u8]| {}))
        .map_err(|error| alloc::format!("open: {error:?}"))?;
    kestrel_sched::sleep(core::time::Duration::from_millis(20));
    port.close();
    if let Some(fault) = dma::faults().first() {
        return Err(alloc::format!(
            "the SMMU blocked stream {:#x} at {:#x}",
            fault.requester,
            fault.address
        ));
    }
    Ok(())
}

/// What the engine did with an address it no longer had.
struct StaleRead {
    /// The IO address of the buffer it was given and lost.
    stale: u64,
    /// Its transmit DMA status once the SMMU had answered.
    status: u32,
    /// Whether its transmit DMA could be reset afterwards.
    reset: bool,
    /// What the SMMU recorded meanwhile.
    faults: Vec<DmaFault>,
}

/// The test driver's name, which the debug UART's driver override names.
const STALE_DRIVER_NAME: &str = "geni-stale-dma-selftest";

/// What the test driver found when it bound.
static STALE_READ: SpinLock<Option<Result<StaleRead, String>>> = SpinLock::new(None);

/// A driver for a GENI engine that keeps a buffer's IO address after
/// letting go of it and points the engine's transmit DMA there. The
/// engine runs no command, so nothing leaves it: its DMA only fills its
/// FIFO, and the SMMU refuses the read.
struct StaleDriver;

impl platform::Driver for StaleDriver {
    type IdInfo = ();
    type Data<'bound> = ();
    // Bound by the driver override alone.
    const OF_ID_TABLE: Option<kernel::of::IdTable<()>> = None;

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<(), Error> + 'bound {
        *STALE_READ.lock() = Some(read_a_lost_buffer(pdev));
        Ok(())
    }
}

static STALE_DRIVER: Adapter<StaleDriver> = Adapter::new(STALE_DRIVER_NAME);

fn read_a_lost_buffer(pdev: &platform::Device<Core<'_>>) -> Result<StaleRead, String> {
    let error = |what: &'static str| move |error: Error| alloc::format!("{what}: {error:?}");
    let se = GeniSe::new(pdev).map_err(error("the engine"))?;
    check!(se.dma_available(), "the engine's wrapper does no DMA");
    // Unmapped once dropped; the space never hands the address out again.
    let stale = se.alloc_dma(64).map_err(error("a DMA buffer"))?.iova();
    se.resources_on().map_err(error("the clocks"))?;
    let run = (|| -> Result<StaleRead> {
        se.select_mode(XferMode::Dma)?;
        let mut faults = dma::faults();
        faults.clear();
        se.tx_init_dma(stale, 64)?;
        let mut status = 0;
        for _ in 0..100 {
            faults.extend(dma::faults());
            status = se.readl(SE_DMA_TX_IRQ_STAT)?;
            if !faults.is_empty() && status & (TX_SBE | TX_DMA_DONE) != 0 {
                break;
            }
            kestrel_sched::sleep(Duration::from_millis(1));
        }
        // Stop it as the serial driver's stop_tx_dma does, with its
        // interrupts off: nobody handles them.
        se.writel(
            GENI_SE_DMA_DONE_EN | GENI_SE_DMA_EOT_EN | GENI_SE_DMA_AHB_ERR_EN,
            SE_DMA_TX_IRQ_EN_CLR,
        )?;
        se.writel(1, SE_DMA_TX_FSM_RST)?;
        let mut reset = false;
        for _ in 0..100 {
            if se.readl(SE_DMA_TX_IRQ_STAT)? & TX_RESET_DONE != 0 {
                reset = true;
                break;
            }
            kestrel_sched::sleep(Duration::from_millis(1));
        }
        se.writel(
            TX_DMA_DONE | TX_EOT | TX_SBE | TX_RESET_DONE,
            SE_DMA_TX_IRQ_CLR,
        )?;
        se.select_mode(XferMode::Fifo)?;
        faults.extend(dma::faults());
        Ok(StaleRead {
            stale,
            status,
            reset,
            faults,
        })
    })();
    se.resources_off();
    run.map_err(error("the engine's registers"))
}

/// A device that reads an IO address it was given and lost faults, and
/// the fault is recorded: the debug UART's engine (on the fuel gauge's
/// wrapper, so behind a space of its own) is lent to [`StaleDriver`] by a
/// driver override and given back to its driver afterwards. Nothing is
/// sent; the port's pins are test points anyway.
pub fn an_unmapped_io_address_faults() -> Result<(), String> {
    if !have_smmu() {
        return Ok(());
    }
    if !dma::masters()
        .iter()
        .any(|path| path.ends_with(FUEL_GAUGE_QUP))
    {
        return Err(alloc::format!(
            "{FUEL_GAUGE_QUP} is not a DMA master: {:?}",
            dma::masters()
        ));
    }
    let (name, _, driver) = BUS
        .devices()
        .into_iter()
        .find(|(_, node, _)| {
            node.as_ref()
                .is_some_and(|node| node.node().is_compatible("qcom,geni-debug-uart"))
        })
        .ok_or("no debug UART")?;
    *STALE_READ.lock() = None;
    let unbound = BUS.unbind(&name);
    BUS.set_driver_override(&name, Some(STALE_DRIVER_NAME));
    BUS.register(&STALE_DRIVER);
    let read = STALE_READ.lock().take();
    BUS.unregister(STALE_DRIVER_NAME);
    BUS.set_driver_override(&name, None);
    if unbound {
        BUS.reprobe();
        let back = BUS
            .devices()
            .into_iter()
            .find(|(found, _, _)| *found == name)
            .and_then(|(_, _, driver)| driver);
        check!(
            back == driver,
            "the debug UART went back to {back:?}, not {driver:?}"
        );
    }
    let read = read.ok_or("the test driver did not bind")??;
    for fault in &read.faults {
        kestrel_core::kprintln!(
            "        blocked: stream {:#x} {} {:#x}",
            fault.requester,
            if fault.write { "writing" } else { "reading" },
            fault.address
        );
    }
    kestrel_core::kprintln!(
        "        lost buffer at {:#x}; transmit DMA status {:#x}{}",
        read.stale,
        read.status,
        if read.status & TX_SBE != 0 {
            " (bus error)"
        } else {
            ""
        }
    );
    check!(read.reset, "the transmit DMA did not reset");
    check!(
        read.faults
            .iter()
            .any(|fault| !fault.write && fault.address == read.stale & !0xfff),
        "the read of {:#x} was not recorded",
        read.stale
    );
    Ok(())
}
