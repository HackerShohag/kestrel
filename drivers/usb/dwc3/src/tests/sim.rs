// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! A simulated DWC_usb3 3.00a with a host at the other end of the cable.
//!
//! The controller does what the driver's commands say: it reads transfer
//! blocks from (simulated) memory, moves data and writes events. It is
//! strict: what the databook forbids is noted as a fault, and a test with
//! a fault fails. Interrupts come from a thread of their own, like the
//! hardware's.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use kernel::dma::fake as memory;
use kernel::io::fake::{self, Region};
use kernel::usb::ch9::*;

use crate::regs::*;

/// The host's packets were refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stall;

/// How long the host waits for the device.
const PATIENCE: Duration = Duration::from_secs(5);

const TRB_TYPE_MASK: u32 = 0x3f << 4;
const STATUS_IOC: u32 = 1 << 2;

/// A transfer block, read from memory.
#[derive(Clone, Copy, Debug)]
struct Trb {
    at: u64,
    address: u64,
    size: u32,
    ctrl: u32,
}

impl Trb {
    fn kind(&self) -> u32 {
        self.ctrl & TRB_TYPE_MASK
    }

    fn len(&self) -> usize {
        (self.size & DWC3_TRB_SIZE_MASK) as usize
    }
}

#[derive(Clone, Default)]
struct HwEp {
    config: [u32; 2],
    resources: u32,
    /// Where the controller is in the ring; none without a transfer.
    transfer: Option<u64>,
    /// How much of the block at `transfer` was moved.
    moved: usize,
    /// It found a block that is not its own, and looks again only when
    /// told to.
    idle: bool,
    stalled: bool,
}

struct Core {
    eps: Vec<HwEp>,
    /// Where the next event goes, and how many bytes were not taken yet.
    event_at: usize,
    event_bytes: u32,
    speed: u32,
    link: u32,
    running: bool,
    /// The host has reset the device since it was connected.
    attached: bool,
    device_address: u8,
    wakeups: usize,
    faults: Vec<String>,
}

pub struct Sim {
    pub region: Arc<Region>,
    core: Arc<Mutex<Core>>,
    interrupts: Option<JoinHandle<()>>,
    done: Arc<AtomicBool>,
}

fn reg(region: &Region, offset: usize) -> u32 {
    region.get(offset, 4) as u32
}

fn set(region: &Region, offset: usize, value: u32) {
    region.set(offset, 4, value.into());
}

impl Core {
    fn new() -> Core {
        Core {
            eps: vec![HwEp::default(); DWC3_ENDPOINTS_NUM],
            event_at: 0,
            event_bytes: 0,
            speed: DWC3_DSTS_HIGHSPEED,
            link: DWC3_LINK_STATE_SS_DIS,
            running: false,
            attached: false,
            device_address: 0,
            wakeups: 0,
            faults: Vec::new(),
        }
    }

    fn fault(&mut self, what: String) {
        self.faults.push(what);
    }

    /// Whether the interrupt line is up.
    fn interrupts(&self, region: &Region) -> bool {
        self.event_bytes > 0 && reg(region, DWC3_GEVNTSIZ) & DWC3_GEVNTSIZ_INTMASK == 0
    }

    fn event(&mut self, region: &Region, raw: u32) {
        let base =
            u64::from(reg(region, DWC3_GEVNTADRLO)) | u64::from(reg(region, DWC3_GEVNTADRHI)) << 32;
        let size = (reg(region, DWC3_GEVNTSIZ) & 0xffff) as usize;
        if size == 0 || self.event_bytes as usize + 4 > size {
            return self.fault(format!("no room for event {raw:#x}"));
        }
        if !memory::device_write(base + self.event_at as u64, &raw.to_le_bytes()) {
            return self.fault(format!("event {raw:#x} to memory that is not the device's"));
        }
        self.event_at = (self.event_at + 4) % size;
        self.event_bytes += 4;
    }

    fn device_event(&mut self, region: &Region, kind: u32, info: u32) {
        if reg(region, DWC3_DEVTEN) & 1 << kind != 0 {
            self.event(region, 1 | kind << 8 | info << 16);
        }
    }

    fn ep_event(&mut self, region: &Region, number: usize, kind: u32, status: u32, params: u32) {
        let enabled = self.eps[number].config[1];
        let wanted = match kind {
            DWC3_DEPEVT_XFERCOMPLETE => enabled & DWC3_DEPCFG_XFER_COMPLETE_EN != 0,
            DWC3_DEPEVT_XFERINPROGRESS => enabled & DWC3_DEPCFG_XFER_IN_PROGRESS_EN != 0,
            DWC3_DEPEVT_XFERNOTREADY => enabled & DWC3_DEPCFG_XFER_NOT_READY_EN != 0,
            _ => true,
        };
        if wanted {
            let raw = (number as u32) << 1 | kind << 6 | status << 12 | params << 16;
            self.event(region, raw);
        }
    }

    /// Read data for the host; an empty packet needs no memory.
    fn fetch(&mut self, address: u64, len: usize) -> Vec<u8> {
        if len == 0 {
            return Vec::new();
        }
        memory::device_read(address, len).unwrap_or_else(|| {
            self.fault(format!("data at {address:#x}"));
            Vec::new()
        })
    }

    /// Write data from the host.
    fn store(&mut self, address: u64, data: &[u8]) {
        if !data.is_empty() && !memory::device_write(address, data) {
            self.fault(format!("data to {address:#x}"));
        }
    }

    fn read_trb(&mut self, at: u64) -> Option<Trb> {
        let Some(bytes) = memory::device_read(at, DWC3_TRB_SIZE) else {
            self.fault(format!("a block at {at:#x}, which is not the device's"));
            return None;
        };
        let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        Some(Trb {
            at,
            address: u64::from(word(0)) | u64::from(word(4)) << 32,
            size: word(8),
            ctrl: word(12),
        })
    }

    /// Whether the data or status stage of a control transfer was started.
    fn is_in_control_transfer(&mut self) -> bool {
        let transfers = [0, 1].map(|number| self.eps[number].transfer);
        transfers.into_iter().flatten().any(|at| {
            self.read_trb(at)
                .is_some_and(|trb| trb.kind() != DWC3_TRBCTL_CONTROL_SETUP)
        })
    }

    /// The controller is done with a block.
    fn retire(&mut self, trb: &Trb, left: usize, status: u32) {
        let size = left as u32 | status << 28;
        let ctrl = trb.ctrl & !DWC3_TRB_CTRL_HWO;
        memory::device_write(trb.at + 8, &size.to_le_bytes());
        memory::device_write(trb.at + 12, &ctrl.to_le_bytes());
    }

    /// The block the transfer of a bulk endpoint is at, if the driver has
    /// given it one.
    fn current(&mut self, number: usize) -> Option<Trb> {
        loop {
            if self.eps[number].idle {
                return None;
            }
            let at = self.eps[number].transfer?;
            let trb = self.read_trb(at)?;
            if trb.ctrl & DWC3_TRB_CTRL_HWO == 0 {
                self.eps[number].idle = true;
                return None;
            }
            if trb.kind() != DWC3_TRBCTL_LINK_TRB {
                return Some(trb);
            }
            self.eps[number].transfer = Some(trb.address);
        }
    }

    fn advance(&mut self, number: usize) {
        let ep = &mut self.eps[number];
        ep.transfer = ep.transfer.map(|at| at + DWC3_TRB_SIZE as u64);
        ep.moved = 0;
    }

    fn command(&mut self, region: &Region, number: usize, value: u32) {
        let kind = value & DWC3_DEPCMD_CMD_MASK;
        let phy = reg(region, DWC3_GUSB2PHYCFG);
        if phy & (DWC3_GUSB2PHYCFG_SUSPHY | DWC3_GUSB2PHYCFG_ENBLSLPM) != 0 {
            self.fault(format!("command {kind:#x} while the PHY may sleep"));
        }
        let index = value >> DWC3_DEPCMD_PARAM_SHIFT;
        let params = [dwc3_depcmdpar0(number), dwc3_depcmdpar1(number)].map(|at| reg(region, at));
        let mut answer = value & !DWC3_DEPCMD_CMDACT;
        let mut needs_transfer = false;
        match kind {
            DWC3_DEPCMD_DEPSTARTCFG => {
                for ep in &mut self.eps[index as usize..] {
                    ep.resources = 0;
                }
            }
            DWC3_DEPCMD_SETEPCONFIG => {
                if params[1] >> DWC3_DEPCFG_EP_NUMBER_SHIFT & 0x1f != number as u32 {
                    self.fault(format!("endpoint {number} configured as another"));
                }
                self.eps[number].config = params;
            }
            DWC3_DEPCMD_SETTRANSFRESOURCE => self.eps[number].resources = params[0],
            DWC3_DEPCMD_STARTTRANSFER => {
                if self.eps[number].resources == 0 {
                    // No resource.
                    answer |= 1 << 12;
                } else if self.eps[number].transfer.is_some() {
                    self.fault(format!("a second transfer on endpoint {number}"));
                } else {
                    let ep = &mut self.eps[number];
                    ep.transfer = Some(u64::from(params[0]) << 32 | u64::from(params[1]));
                    ep.moved = 0;
                    ep.idle = false;
                }
                answer = answer & 0xffff | (number as u32) << DWC3_DEPCMD_PARAM_SHIFT;
            }
            DWC3_DEPCMD_UPDATETRANSFER => {
                needs_transfer = true;
                if value & DWC3_DEPCMD_CMDACT != 0 {
                    self.fault(format!("an answer wanted for an update of {number}"));
                }
                self.eps[number].idle = false;
            }
            DWC3_DEPCMD_ENDTRANSFER => {
                needs_transfer = true;
                // The host may send a SETUP packet instead of going on
                // with a control transfer. There is no block for one, and
                // until there is this command hangs.
                if number > 1 && self.is_in_control_transfer() {
                    self.fault(format!("endpoint {number} stopped in a control transfer"));
                }
                if value & DWC3_DEPCMD_CMDIOC != 0 {
                    self.ep_event(region, number, DWC3_DEPEVT_EPCMDCMPLT, 0, kind << 8);
                }
            }
            DWC3_DEPCMD_SETSTALL => self.eps[number].stalled = true,
            DWC3_DEPCMD_CLEARSTALL => self.eps[number].stalled = false,
            other => self.fault(format!("unknown command {other:#x}")),
        }
        if needs_transfer && (self.eps[number].transfer.is_none() || index != number as u32) {
            self.fault(format!(
                "command {kind:#x} to endpoint {number} for transfer {index}, which it has not"
            ));
        }
        if kind == DWC3_DEPCMD_ENDTRANSFER {
            self.eps[number].transfer = None;
        }
        set(region, dwc3_depcmd(number), answer);
    }

    fn device_control(&mut self, region: &Region, value: u32) {
        if value & DWC3_DCTL_CSFTRST != 0 {
            self.eps.fill(HwEp::default());
            self.event_at = 0;
            self.event_bytes = 0;
            self.running = false;
            self.attached = false;
            for offset in [DWC3_DCFG, DWC3_DCTL, DWC3_DEVTEN, DWC3_DALEPENA] {
                set(region, offset, 0);
            }
            return;
        }
        self.running = value & DWC3_DCTL_RUN_STOP != 0;
        if !self.running {
            self.attached = false;
        }
        let link = value >> DWC3_DCTL_ULSTCHNGREQ_SHIFT & 0xf;
        if link == DWC3_LINK_STATE_RECOV && self.link == DWC3_LINK_STATE_U3 {
            self.wakeups += 1;
            self.link = DWC3_LINK_STATE_U0;
            self.device_event(
                region,
                DWC3_DEVICE_EVENT_LINK_STATUS_CHANGE,
                DWC3_LINK_STATE_U0,
            );
        }
        // A change of state is asked for once.
        set(region, DWC3_DCTL, value & !DWC3_DCTL_ULSTCHNGREQ_MASK);
    }

    fn access(&mut self, region: &Region, offset: usize, write: Option<u32>) -> Option<u32> {
        match (offset, write) {
            (DWC3_DCTL, Some(value)) => {
                self.device_control(region, value);
                Some(0)
            }
            (DWC3_DSTS, None) => {
                // It halts only when all its events were taken.
                let halted = !self.running && self.event_bytes == 0;
                Some(
                    self.speed
                        | self.link << DWC3_DSTS_USBLNKST_SHIFT
                        | if halted { DWC3_DSTS_DEVCTRLHLT } else { 0 },
                )
            }
            (DWC3_GEVNTCOUNT, None) => Some(self.event_bytes),
            (DWC3_GEVNTCOUNT, Some(value)) => {
                let taken = value & DWC3_GEVNTCOUNT_MASK;
                if taken > self.event_bytes {
                    self.fault(format!("{taken} bytes of events taken, not there"));
                }
                self.event_bytes = self.event_bytes.saturating_sub(taken);
                Some(0)
            }
            (0xc800..0xca00, Some(value)) if offset % 16 == 0xc => {
                self.command(region, (offset - 0xc800) / 16, value);
                Some(0)
            }
            _ => None,
        }
    }
}

impl Sim {
    /// A controller whose registers are at `start` and whose interrupt is
    /// `irq` (as the GIC counts).
    pub fn new(start: usize, irq: u32) -> Sim {
        let region = fake::add(start, 0xcd00);
        set(&region, DWC3_GSNPSID, DWC3_REVISION_300A);
        // Host and device, 64 bits wide.
        set(&region, DWC3_GHWPARAMS0, 2 | 64 << 8);
        set(
            &region,
            DWC3_GHWPARAMS1,
            DWC3_GHWPARAMS1_EN_PWROPT_CLK << 24,
        );
        // Twelve endpoints, five and zero in each direction.
        set(&region, DWC3_GHWPARAMS3, 12 << 12);
        set(&region, DWC3_GHWPARAMS7, 0x285 << 16);
        for number in 0..6 {
            set(&region, dwc3_gtxfifosiz(number), 0x83);
        }
        set(&region, DWC3_GRXFIFOSIZ, 0x285);
        // What the boot loader may leave behind.
        set(
            &region,
            DWC3_GCTL,
            DWC3_GCTL_DSBLCLKGTNG | DWC3_GCTL_DISSCRAMBLE | DWC3_GCTL_SCALEDOWN_MASK,
        );
        // As the hardware comes out of reset: the PHYs may sleep.
        set(
            &region,
            DWC3_GUSB2PHYCFG,
            DWC3_GUSB2PHYCFG_SUSPHY | DWC3_GUSB2PHYCFG_ENBLSLPM,
        );
        let core = Arc::new(Mutex::new(Core::new()));
        let model = core.clone();
        region.set_model(Box::new(move |region, offset, width, write| {
            assert_eq!(width, 4);
            let mut core = model.lock().unwrap();
            core.access(region, offset, write.map(|value| value as u32))
                .map(u64::from)
        }));
        let done = Arc::new(AtomicBool::new(false));
        let interrupts = {
            let (done, core, region) = (done.clone(), core.clone(), region.clone());
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    let up = core.lock().unwrap().interrupts(&region);
                    if !up || !kernel::irq::fake::raise(irq) {
                        std::thread::sleep(Duration::from_micros(20));
                    }
                }
            })
        };
        Sim {
            region,
            core,
            interrupts: Some(interrupts),
            done,
        }
    }

    pub fn reg(&self, offset: usize) -> u32 {
        reg(&self.region, offset)
    }

    fn core(&self) -> MutexGuard<'_, Core> {
        self.core.lock().unwrap()
    }

    /// Wait until `ready` gives something.
    #[track_caller]
    fn wait<R>(&self, what: &str, mut ready: impl FnMut(&mut Core, &Region) -> Option<R>) -> R {
        let start = Instant::now();
        loop {
            {
                let mut core = self.core();
                if let Some(result) = ready(&mut core, &self.region) {
                    return result;
                }
                assert!(
                    start.elapsed() < PATIENCE,
                    "waited for {what}; faults: {:?}",
                    core.faults
                );
            }
            std::thread::sleep(Duration::from_micros(20));
        }
    }

    /// Wait until the driver has taken all events and handled them.
    #[track_caller]
    pub fn settle(&self) {
        self.wait("the events to be handled", |core, region| {
            let masked = reg(region, DWC3_GEVNTSIZ) & DWC3_GEVNTSIZ_INTMASK != 0;
            (core.event_bytes == 0 && !masked).then_some(())
        });
    }

    /// Whether the device shows itself to the host.
    pub fn is_running(&self) -> bool {
        self.core().running
    }

    /// The host finds the device and resets it.
    #[track_caller]
    pub fn reset(&self, speed: Speed) {
        self.wait("the device to connect", |core, _| {
            core.running.then_some(())
        });
        {
            let mut core = self.core();
            let core = &mut *core;
            core.speed = match speed {
                Speed::Full => DWC3_DSTS_FULLSPEED,
                _ => DWC3_DSTS_HIGHSPEED,
            };
            core.link = DWC3_LINK_STATE_U0;
            core.attached = true;
            core.device_address = 0;
            core.device_event(&self.region, DWC3_DEVICE_EVENT_RESET, 0);
            core.device_event(&self.region, DWC3_DEVICE_EVENT_CONNECT_DONE, 0);
        }
        self.settle();
    }

    /// The cable is pulled.
    pub fn unplug(&self) {
        {
            let mut core = self.core();
            core.attached = false;
            core.link = DWC3_LINK_STATE_SS_DIS;
            core.device_event(&self.region, DWC3_DEVICE_EVENT_DISCONNECT, 0);
        }
        self.settle();
    }

    /// The host sleeps.
    pub fn suspend(&self) {
        {
            let mut core = self.core();
            core.link = DWC3_LINK_STATE_U3;
            core.device_event(&self.region, DWC3_DEVICE_EVENT_SUSPEND, DWC3_LINK_STATE_U3);
        }
        self.settle();
    }

    /// The host wakes up by itself.
    pub fn resume(&self) {
        {
            let mut core = self.core();
            core.link = DWC3_LINK_STATE_U0;
            core.device_event(&self.region, DWC3_DEVICE_EVENT_WAKEUP, DWC3_LINK_STATE_U0);
        }
        self.settle();
    }

    /// How often the device woke the host.
    pub fn wakeups(&self) -> usize {
        self.core().wakeups
    }

    /// Whether the host may use an endpoint.
    pub fn is_enabled(&self, address: u8) -> bool {
        self.reg(DWC3_DALEPENA) & 1 << crate::gadget::number_of(address) != 0
    }

    /// The controller lost count of its events.
    pub fn lose_count(&self) {
        self.core().event_bytes = 0x2000;
    }

    /// A SETUP packet. If the device is still at another transfer, that one
    /// ends first.
    #[track_caller]
    pub fn setup(&self, ctrl: CtrlRequest) {
        let trb = self.wait("a place for a SETUP packet", |core, region| {
            assert!(core.attached, "a request without a reset");
            for number in [0, 1] {
                let Some(at) = core.eps[number].transfer else {
                    continue;
                };
                let trb = core.read_trb(at)?;
                if trb.kind() == DWC3_TRBCTL_CONTROL_SETUP {
                    return Some(trb);
                }
                // Nothing moves; the driver has to start the status stage
                // for the controller to end this.
                core.retire(&trb, trb.len(), DWC3_TRBSTS_SETUP_PENDING);
                core.eps[number].transfer = None;
                core.ep_event(region, number, DWC3_DEPEVT_XFERCOMPLETE, 0, 0);
                if trb.kind() == DWC3_TRBCTL_CONTROL_DATA {
                    let status = DEPEVT_STATUS_CONTROL_STATUS;
                    core.ep_event(region, 1 - number, DWC3_DEPEVT_XFERNOTREADY, status, 0);
                }
            }
            None
        });
        let mut core = self.core();
        let expected = core.device_address;
        let address = reg(&self.region, DWC3_DCFG) >> DWC3_DCFG_DEVADDR_SHIFT & 0x7f;
        assert_eq!(address, expected.into(), "the device's address");
        if trb.len() != 8 || trb.ctrl & (DWC3_TRB_CTRL_HWO | DWC3_TRB_CTRL_LST) != 3 {
            core.fault(format!("a bad block for a SETUP packet: {trb:x?}"));
        }
        core.eps[0].stalled = false;
        core.eps[0].transfer = None;
        // The packet may go where the block is, so that is written first.
        core.retire(&trb, 0, 0);
        memory::device_write(trb.address, &ctrl.to_bytes());
        core.ep_event(&self.region, 0, DWC3_DEPEVT_XFERCOMPLETE, 0, 0);
    }

    /// Wait for the blocks of a stage of a control transfer.
    #[track_caller]
    fn control_blocks(&self, number: usize, stage: u32) -> Result<Vec<Trb>, Stall> {
        // The host asks, which the driver hears of if it was not faster.
        self.wait("the last stage to be handled", |core, _| {
            (core.event_bytes == 0).then_some(())
        });
        {
            let mut core = self.core();
            if !core.eps[0].stalled && core.eps[number].transfer.is_none() {
                core.ep_event(&self.region, number, DWC3_DEPEVT_XFERNOTREADY, stage, 0);
            }
        }
        self.wait("the next stage of a control transfer", |core, _| {
            if core.eps[0].stalled {
                return Some(Err(Stall));
            }
            let first = core.eps[number].transfer?;
            let mut blocks = Vec::new();
            loop {
                let trb = core.read_trb(first + (blocks.len() * DWC3_TRB_SIZE) as u64)?;
                let right = match stage {
                    DEPEVT_STATUS_CONTROL_DATA => trb.kind() == DWC3_TRBCTL_CONTROL_DATA,
                    _ => matches!(
                        trb.kind(),
                        DWC3_TRBCTL_CONTROL_STATUS2 | DWC3_TRBCTL_CONTROL_STATUS3
                    ),
                };
                if !right || trb.ctrl & DWC3_TRB_CTRL_HWO == 0 || blocks.len() == 2 {
                    core.fault(format!("a bad block for stage {stage}: {trb:x?}"));
                    return Some(Ok(blocks));
                }
                blocks.push(trb);
                if trb.ctrl & DWC3_TRB_CTRL_CHN == 0 {
                    return Some(Ok(blocks));
                }
            }
        })
    }

    /// The host asks something on endpoint zero, with `data` for the
    /// device if the request goes that way.
    #[track_caller]
    pub fn control(&self, ctrl: CtrlRequest, data: &[u8]) -> Result<Vec<u8>, Stall> {
        self.setup(ctrl);
        let maxpacket = 64;
        let wanted = usize::from(ctrl.wLength);
        let mut answer = Vec::new();
        if wanted != 0 {
            let number = usize::from(ctrl.is_in());
            let blocks = self.control_blocks(number, DEPEVT_STATUS_CONTROL_DATA)?;
            let mut core = self.core();
            if ctrl.is_in() {
                for trb in &blocks {
                    answer.extend(core.fetch(trb.address, trb.len()));
                    core.retire(trb, 0, 0);
                }
                let ends = blocks.last().is_some_and(|trb| trb.len() % maxpacket != 0)
                    || blocks.len() == 2
                    || answer.is_empty();
                if answer.len() > wanted || answer.len() < wanted && !ends {
                    let sent = answer.len();
                    core.fault(format!("{sent} bytes of {wanted}, and no end"));
                }
            } else {
                let room: usize = blocks.iter().map(Trb::len).sum();
                if room % maxpacket != 0 || room < data.len() {
                    core.fault(format!("no room for whole packets in {room} bytes"));
                }
                let mut rest = data;
                for trb in &blocks {
                    let (now, later) = rest.split_at(rest.len().min(trb.len()));
                    core.store(trb.address, now);
                    core.retire(trb, trb.len() - now.len(), 0);
                    rest = later;
                }
            }
            core.eps[number].transfer = None;
            core.ep_event(&self.region, number, DWC3_DEPEVT_XFERCOMPLETE, 0, 0);
        }
        // The other way round, or to the host if there was no data.
        let number = usize::from(wanted == 0 || !ctrl.is_in());
        let blocks = self.control_blocks(number, DEPEVT_STATUS_CONTROL_STATUS)?;
        let mut core = self.core();
        for trb in &blocks {
            let three = trb.kind() == DWC3_TRBCTL_CONTROL_STATUS3;
            if three != (wanted != 0) {
                core.fault("a status stage of the wrong kind".into());
            }
            core.retire(trb, 0, 0);
        }
        core.eps[number].transfer = None;
        core.ep_event(&self.region, number, DWC3_DEPEVT_XFERCOMPLETE, 0, 0);
        if (ctrl.bRequestType, ctrl.bRequest) == (0, USB_REQ_SET_ADDRESS) {
            core.device_address = ctrl.wValue as u8;
        }
        drop(core);
        self.settle();
        Ok(answer)
    }

    /// The host asks for a packet: `None` if there is none yet.
    pub fn read(&self, address: u8) -> Result<Option<Vec<u8>>, Stall> {
        let number = crate::gadget::number_of(address);
        assert!(number & 1 == 1);
        let mut core = self.core();
        let core = &mut *core;
        if core.eps[number].stalled {
            return Err(Stall);
        }
        let maxpacket = core.maxpacket(number);
        let Some(mut trb) = core.current(number) else {
            return Ok(None);
        };
        let mut packet = Vec::new();
        loop {
            let moved = core.eps[number].moved;
            let now = (trb.len() - moved).min(maxpacket - packet.len());
            packet.extend(core.fetch(trb.address + moved as u64, now));
            core.eps[number].moved += now;
            if core.eps[number].moved < trb.len() {
                break;
            }
            core.retire(&trb, 0, 0);
            core.advance(number);
            if trb.ctrl & DWC3_TRB_CTRL_IOC != 0 {
                let kind = DWC3_DEPEVT_XFERINPROGRESS;
                core.ep_event(&self.region, number, kind, STATUS_IOC, 0);
            }
            // A chain is one stretch of data.
            if trb.ctrl & DWC3_TRB_CTRL_CHN == 0 || packet.len() == maxpacket {
                break;
            }
            match core.current(number) {
                Some(next) => trb = next,
                None => {
                    core.fault("a chain without an end".into());
                    break;
                }
            }
        }
        Ok(Some(packet))
    }

    /// The host sends a packet: false if the device has no room yet.
    pub fn write(&self, address: u8, packet: &[u8]) -> Result<bool, Stall> {
        let number = crate::gadget::number_of(address);
        assert!(number & 1 == 0 && number != 0);
        let mut core = self.core();
        let core = &mut *core;
        if core.eps[number].stalled {
            return Err(Stall);
        }
        let maxpacket = core.maxpacket(number);
        assert!(packet.len() <= maxpacket);
        let Some(mut trb) = core.current(number) else {
            return Ok(false);
        };
        let short = packet.len() < maxpacket;
        let mut rest = packet;
        loop {
            let moved = core.eps[number].moved;
            let (now, later) = rest.split_at(rest.len().min(trb.len() - moved));
            core.store(trb.address + moved as u64, now);
            rest = later;
            core.eps[number].moved += now.len();
            let left = trb.len() - core.eps[number].moved;
            let chained = trb.ctrl & DWC3_TRB_CTRL_CHN != 0;
            if left > 0 && !short {
                break;
            }
            let more = !rest.is_empty();
            core.retire(&trb, left, 0);
            core.advance(number);
            if short && !more {
                if trb.ctrl & DWC3_TRB_CTRL_CSP == 0 {
                    core.fault("a short packet ends the transfer".into());
                }
                // The rest of the chain is skipped as it is.
                let mut chained = chained;
                while chained {
                    let Some(skipped) = core.current(number) else {
                        core.fault("a chain without an end".into());
                        break;
                    };
                    chained = skipped.ctrl & DWC3_TRB_CTRL_CHN != 0;
                    core.advance(number);
                }
                let status = STATUS_IOC | DEPEVT_STATUS_SHORT;
                core.ep_event(&self.region, number, DWC3_DEPEVT_XFERINPROGRESS, status, 0);
                break;
            }
            if trb.ctrl & DWC3_TRB_CTRL_IOC != 0 {
                let kind = DWC3_DEPEVT_XFERINPROGRESS;
                core.ep_event(&self.region, number, kind, STATUS_IOC, 0);
            }
            if !more {
                break;
            }
            let next = core.current(number).filter(|_| chained);
            match next {
                Some(next) => trb = next,
                None => {
                    core.fault("a packet larger than the room for it".into());
                    break;
                }
            }
        }
        Ok(true)
    }

    /// As [`read`](Self::read), until there is a packet.
    #[track_caller]
    pub fn read_wait(&self, address: u8) -> Vec<u8> {
        let start = Instant::now();
        loop {
            if let Some(packet) = self.read(address).expect("a stalled endpoint") {
                return packet;
            }
            assert!(start.elapsed() < PATIENCE, "waited for a packet");
            std::thread::sleep(Duration::from_micros(20));
        }
    }

    /// As [`write`](Self::write), until there is room.
    #[track_caller]
    pub fn write_wait(&self, address: u8, packet: &[u8]) {
        let start = Instant::now();
        while !self.write(address, packet).expect("a stalled endpoint") {
            assert!(start.elapsed() < PATIENCE, "waited for room");
            std::thread::sleep(Duration::from_micros(20));
        }
    }

    /// What went against the databook so far.
    pub fn faults(&self) -> Vec<String> {
        self.core().faults.clone()
    }
}

impl Core {
    fn maxpacket(&self, number: usize) -> usize {
        (self.eps[number].config[0] >> DWC3_DEPCFG_MAX_PACKET_SIZE_SHIFT & 0x7ff) as usize
    }
}

impl Drop for Sim {
    fn drop(&mut self) {
        self.done.store(true, Ordering::Relaxed);
        if let Some(thread) = self.interrupts.take() {
            let _ = thread.join();
        }
        if !std::thread::panicking() {
            assert_eq!(self.faults(), [] as [String; 0]);
        }
    }
}
