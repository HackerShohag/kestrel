// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2010-2011 Texas Instruments Incorporated - https://www.ti.com
// Authors: Felipe Balbi <balbi@ti.com>,
//          Sebastian Andrzej Siewior <bigeasy@linutronix.de>

// Translated in part from Linux 7.3.5's drivers/usb/dwc3/gadget.c, which
// is GPL-2.0.

//! The device side: endpoints, requests and what happens on the link.
//!
//! Every endpoint but the two of endpoint zero has a ring of transfer
//! request blocks (TRBs), which say where data is and how much. The
//! transfer of an endpoint is started when it is enabled and goes on for
//! as long as it is; a request adds blocks and tells the controller to
//! look again. The controller says what it did in the event buffer.
//!
//! The controller cannot reach a request's buffer. Memory it can reach is
//! made with the request, and data is copied when the request is queued
//! (to the host) and when it is done (from the host).
//!
//! The state is behind one lock, which is let go around every call into
//! the gadget driver, as in Linux ([`Locked::unlocked`]). Whatever was
//! looked at before such a call may have changed after it.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::format;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::any::Any;
use core::ops::{Deref, DerefMut};

use kernel::dma::{self, Coherent, DmaDevice};
use kernel::irq::{IrqReturn, ThreadedHandler};
use kernel::prelude::*;
use kernel::sync::{Completion, Mutex, MutexGuard};
use kernel::time::{Delta, delay};
use kernel::usb::ch9::*;
use kernel::usb::gadget::{
    Complete, Ep, EpCaps, EpOps, Gadget, GadgetCaps, GadgetDriver, GadgetOps, QueueError, Request,
};
use kernel::workqueue::Work;

use crate::dwc3::Hardware;
use crate::regs::*;

/// How an endpoint is, `DWC3_EP_*`.
pub(crate) const EP_ENABLED: u32 = 1 << 0;
pub(crate) const EP_STALL: u32 = 1 << 1;
pub(crate) const EP_WEDGE: u32 = 1 << 2;
pub(crate) const EP_TRANSFER_STARTED: u32 = 1 << 3;
pub(crate) const EP_END_TRANSFER_PENDING: u32 = 1 << 4;
pub(crate) const EP_PENDING_REQUEST: u32 = 1 << 5;
pub(crate) const EP_DELAY_START: u32 = 1 << 6;
pub(crate) const EP_PENDING_CLEAR_STALL: u32 = 1 << 11;
pub(crate) const EP_DELAY_STOP: u32 = 1 << 13;
pub(crate) const EP_RESOURCE_ALLOCATED: u32 = 1 << 14;
/// Endpoint zero only: the data wanted goes to the host.
pub(crate) const EP0_DIR_IN: u32 = 1 << 31;

/// A transfer request block, `struct dwc3_trb`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Trb {
    pub(crate) address: u64,
    pub(crate) size: u32,
    pub(crate) ctrl: u32,
}

/// Memory with TRBs in it.
pub(crate) struct Trbs(Coherent<[u8]>);

impl Trbs {
    pub(crate) fn new(dma: &DmaDevice, count: usize) -> Result<Trbs> {
        Ok(Trbs(dma.zeroed_slice(count * DWC3_TRB_SIZE)?))
    }

    /// The address of a TRB for the controller.
    pub(crate) fn dma_address(&self, index: usize) -> u64 {
        self.0.dma_address() + (index * DWC3_TRB_SIZE) as u64
    }

    /// Write a TRB. The word that gives it to the controller goes last.
    pub(crate) fn write(&self, index: usize, trb: Trb) {
        let mut bytes = [0; 12];
        bytes[..8].copy_from_slice(&trb.address.to_le_bytes());
        bytes[8..].copy_from_slice(&trb.size.to_le_bytes());
        let _ = self.0.write_bytes(index * DWC3_TRB_SIZE, &bytes);
        dma::dma_wmb();
        self.set_ctrl(index, trb.ctrl);
    }

    pub(crate) fn set_ctrl(&self, index: usize, ctrl: u32) {
        let _ = self
            .0
            .write_bytes(index * DWC3_TRB_SIZE + 12, &ctrl.to_le_bytes());
    }

    pub(crate) fn read(&self, index: usize) -> Trb {
        let bytes: [u8; 16] = self.bytes(index);
        let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        Trb {
            address: u64::from(word(0)) | u64::from(word(4)) << 32,
            size: word(8),
            ctrl: word(12),
        }
    }

    /// The first bytes of a TRB's memory: a SETUP packet is received
    /// where the TRB for it is.
    pub(crate) fn bytes<const N: usize>(&self, index: usize) -> [u8; N] {
        let mut bytes = [0; N];
        let _ = self.0.read_bytes(index * DWC3_TRB_SIZE, &mut bytes);
        bytes
    }

    fn clear(&self) {
        let _ = self.0.write_bytes(0, &[0; DWC3_TRB_NUM * DWC3_TRB_SIZE]);
    }
}

/// Why a request was cancelled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cancelled {
    Dequeued,
    Stalled,
}

impl Cancelled {
    fn error(self) -> Error {
        match self {
            Cancelled::Dequeued => ECONNRESET,
            Cancelled::Stalled => EPIPE,
        }
    }
}

/// A request while the driver has it, `struct dwc3_request`.
pub(crate) struct Req {
    pub(crate) request: Box<Request>,
    /// The first of its TRBs, once it has any.
    pub(crate) trb: Option<usize>,
    /// Whether the data goes to the host.
    pub(crate) direction_in: bool,
    /// How many TRBs of it are in the ring.
    num_trbs: usize,
    /// How much of the length the controller did not move.
    remaining: usize,
}

impl Req {
    pub(crate) fn new(request: Box<Request>, direction_in: bool) -> Req {
        Req {
            request,
            trb: None,
            direction_in,
            num_trbs: 0,
            remaining: 0,
        }
    }

    /// Where the controller finds the data.
    pub(crate) fn dma_address(&self) -> u64 {
        buffer(&self.request).map_or(0, |buffer| buffer.dma_address())
    }
}

/// The memory for the controller that was made with a request; none if
/// the request cannot carry data.
fn buffer(request: &Request) -> Option<&Coherent<[u8]>> {
    request.hcpriv.as_ref()?.downcast_ref::<Coherent<[u8]>>()
}

/// Give the controller the data to send.
pub(crate) fn sync_for_device(request: &Request) -> Result {
    if request.length == 0 {
        return Ok(());
    }
    buffer(request)
        .ok_or(EINVAL)?
        .write_bytes(0, &request.buf()[..request.length])
}

/// Get what the controller received.
fn sync_for_cpu(request: &mut Request) -> Result {
    let length = request.actual.min(request.length);
    if length == 0 {
        return Ok(());
    }
    // Taken out for the while, to have the buffer besides.
    let hcpriv = request.hcpriv.take();
    let result = hcpriv
        .as_ref()
        .and_then(|own| own.downcast_ref::<Coherent<[u8]>>())
        .ok_or(EINVAL)
        .and_then(|memory| memory.read_bytes(0, &mut request.buf_mut()[..length]));
    request.hcpriv = hcpriv;
    result
}

/// An endpoint of the hardware, one direction of one of USB's: `struct
/// dwc3_ep`.
pub(crate) struct EpData {
    /// What gadget drivers know it as. Both halves of endpoint zero are
    /// the same.
    ep: Arc<Ep>,
    pub(crate) flags: u32,
    pub(crate) resource_index: u32,
    pub(crate) trb_enqueue: usize,
    trb_dequeue: usize,
    /// Its ring; endpoint zero has none.
    ring: Option<Trbs>,
    pub(crate) desc: Option<EndpointDescriptor>,
    /// Not given to the hardware yet.
    pub(crate) pending: VecDeque<Req>,
    /// In the ring.
    started: VecDeque<Req>,
    /// In the ring, until the controller says it has stopped.
    cancelled: VecDeque<(Req, Cancelled)>,
}

/// Where a control transfer is, `enum dwc3_ep0_state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ep0State {
    Setup,
    Data,
    Status,
}

/// What endpoint zero waits for, `enum dwc3_ep0_next`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ep0Next {
    Unknown,
    Complete,
    NotReadyData,
    NotReadyStatus,
}

/// Whether the controller has to be started again, `enum
/// dwc3_err_state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ErrState {
    None,
    Recovery,
    Unrecoverable,
}

/// Everything that changes, `struct dwc3`.
pub(crate) struct State {
    /// By number and direction: 2n from the host, 2n + 1 to it.
    pub(crate) eps: Vec<EpData>,
    pub(crate) driver: Option<Arc<dyn GadgetDriver>>,
    max_speed: Speed,
    /// The request with which the driver itself answers the host.
    pub(crate) own: Option<Box<Request>>,

    pub(crate) ep0state: Ep0State,
    pub(crate) ep0_next_event: Ep0Next,
    pub(crate) three_stage_setup: bool,
    pub(crate) ep0_expect_in: bool,
    pub(crate) ep0_bounced: bool,
    pub(crate) delayed_status: bool,
    /// The endpoint whose halt the host waits to be cleared.
    pub(crate) clear_stall_protocol: usize,
    pub(crate) setup_packet_pending: bool,
    pub(crate) test_mode: Option<u8>,

    pub(crate) connected: bool,
    pub(crate) softconnect: bool,
    pub(crate) pullups_connected: bool,
    pub(crate) async_callbacks: bool,
    suspended: bool,
    pub(crate) wakeup_configured: bool,
    pub(crate) wakeup_armed: bool,
    pub(crate) selfpowered: bool,
    link_state: u32,
    err_state: ErrState,
    err_recovery_count: u32,
}

/// A controller as a gadget.
pub struct Dwc3 {
    pub(crate) hw: Arc<Hardware>,
    dma: DmaDevice,
    gadget: Arc<Gadget>,
    state: Mutex<State>,
    /// Held while events are handled: how far the buffer was read.
    lpos: Mutex<usize>,
    pub(crate) ep0_trb: Trbs,
    /// Where bytes go that nobody wants: a transfer from the host must
    /// have room for whole packets.
    pub(crate) bounce: Coherent<[u8]>,
    pub(crate) ep0_in_setup: Completion,
    /// Held while the controller is started or stopped.
    connect: Mutex<()>,
    err_recovery_work: Work,
}

/// The controller as gadget drivers see it. It does not keep the
/// controller, which has the gadget and its endpoints.
struct Udc(Weak<Dwc3>);

impl Udc {
    fn dwc(&self) -> Result<Arc<Dwc3>> {
        self.0.upgrade().ok_or(ENODEV)
    }
}

impl Dwc3 {
    /// `dwc3_gadget_init`.
    pub(crate) fn new(hw: Arc<Hardware>, dma: DmaDevice) -> Result<Arc<Dwc3>> {
        let ep0_trb = Trbs::new(&dma, 2)?;
        let bounce = dma.zeroed_slice(DWC3_BOUNCE_SIZE)?;
        let count = hw.num_eps();
        let mut rings = Vec::new();
        for number in 0..count {
            rings.push(match number {
                0 | 1 => None,
                _ => Some(Trbs::new(&dma, DWC3_TRB_NUM)?),
            });
        }
        let max_speed = hw.properties.maximum_speed;
        let dwc = Arc::new_cyclic(|me: &Weak<Dwc3>| {
            let udc = Arc::new(Udc(me.clone()));
            let caps = EpCaps {
                type_control: true,
                dir_in: true,
                dir_out: true,
                ..EpCaps::default()
            };
            let ep0 = Ep::new("ep0", udc.clone(), caps, DWC3_EP0_SETUP_SIZE as u16, 0);
            let eps: Vec<_> = rings
                .into_iter()
                .enumerate()
                .map(|(number, ring)| EpData {
                    ep: match number {
                        0 | 1 => ep0.clone(),
                        _ => new_ep(&hw, &udc, number),
                    },
                    flags: 0,
                    resource_index: 0,
                    trb_enqueue: 0,
                    trb_dequeue: 0,
                    ring,
                    desc: None,
                    pending: VecDeque::new(),
                    started: VecDeque::new(),
                    cancelled: VecDeque::new(),
                })
                .collect();
            let gadget = Gadget::new(
                &hw.name,
                udc.clone(),
                GadgetCaps {
                    max_speed,
                    lpm_capable: !hw.properties.usb2_gadget_lpm_disable,
                    wakeup_capable: true,
                },
                ep0,
                eps[2..].iter().map(|dep| dep.ep.clone()).collect(),
            );
            let recovery = me.clone();
            Dwc3 {
                hw,
                dma,
                gadget,
                state: Mutex::__new(State {
                    eps,
                    driver: None,
                    max_speed,
                    own: None,
                    ep0state: Ep0State::Setup,
                    ep0_next_event: Ep0Next::Unknown,
                    three_stage_setup: false,
                    ep0_expect_in: false,
                    ep0_bounced: false,
                    delayed_status: false,
                    clear_stall_protocol: 0,
                    setup_packet_pending: false,
                    test_mode: None,
                    connected: false,
                    softconnect: false,
                    pullups_connected: false,
                    async_callbacks: false,
                    suspended: false,
                    wakeup_configured: false,
                    wakeup_armed: false,
                    selfpowered: false,
                    link_state: DWC3_LINK_STATE_SS_DIS,
                    err_state: ErrState::None,
                    err_recovery_count: 0,
                }),
                lpos: Mutex::__new(0),
                ep0_trb,
                bounce,
                ep0_in_setup: Completion::new_value(),
                connect: Mutex::__new(()),
                err_recovery_work: Work::new(move || {
                    if let Some(dwc) = recovery.upgrade() {
                        dwc.err_recovery();
                    }
                }),
            }
        });
        let me = Arc::downgrade(&dwc);
        let complete: Complete = Arc::new(move |_ep, request| {
            if let Some(dwc) = me.upgrade() {
                dwc.state.lock().own = Some(request);
            }
        });
        let own = dwc
            .gadget
            .ep0()
            .alloc_request(DWC3_EP0_SETUP_SIZE, complete)?;
        dwc.state.lock().own = Some(own);
        Ok(dwc)
    }

    pub fn gadget(&self) -> &Arc<Gadget> {
        &self.gadget
    }

    /// The gadget is gone: nothing may start the controller again.
    pub(crate) fn exit(&self) {
        self.err_recovery_work.disable_sync();
    }

    pub(crate) fn lock(&self) -> Locked<'_> {
        Locked {
            dwc: self,
            state: Some(self.state.lock()),
        }
    }

    /// Wait until events that are being handled are done
    /// (`synchronize_irq`).
    fn synchronize(&self) {
        drop(self.lpos.lock());
    }

    /// Start or stop the controller, and wait until it did
    /// (`dwc3_gadget_run_stop`).
    fn run_stop(&self, on: bool) -> Result {
        let saved = self.hw.wake_phy();
        if on {
            {
                let mut state = self.lock();
                state.set_speed();
                state.pullups_connected = true;
            }
            self.hw
                .update_dctl(DWC3_DCTL_KEEP_CONNECT, DWC3_DCTL_RUN_STOP);
        } else {
            self.lock().pullups_connected = false;
            self.hw.update_dctl(DWC3_DCTL_RUN_STOP, 0);
        }
        let mut done = false;
        for _ in 0..2000 {
            delay::fsleep(Delta::from_millis(1));
            let halted = self.hw.readl(DWC3_DSTS) & DWC3_DSTS_DEVCTRLHLT != 0;
            if halted != on {
                done = true;
                break;
            }
        }
        self.hw.restore_phy(saved);
        if done { Ok(()) } else { Err(ETIMEDOUT) }
    }

    /// Take the device away from the host
    /// (`dwc3_gadget_soft_disconnect`).
    fn soft_disconnect(&self) -> Result {
        let in_setup = {
            let mut state = self.lock();
            if !state.pullups_connected {
                return Ok(());
            }
            state.connected = false;
            // Do not wait for a function that has not answered.
            if state.delayed_status {
                state.ep0_send_delayed_status();
            }
            state.stop_active_transfers();
            let in_setup = state.ep0state == Ep0State::Setup;
            if !in_setup {
                self.ep0_in_setup.reinit();
            }
            in_setup
        };
        // The controller only stops between control transfers. A host that
        // does not end one is not waited for.
        if !in_setup
            && !self
                .ep0_in_setup
                .wait_for_completion_timeout(Delta::from_millis(500))
        {
            pr_warn!("{}: wait for SETUP phase timed out\n", self.hw.name);
            self.lock().ep0_reset_state();
        }
        // It does not halt before all its events are acknowledged, which
        // the interrupt goes on doing meanwhile.
        let result = self.run_stop(false);
        self.lock().stop();
        self.gadget.set_state(DeviceState::NotAttached);
        result
    }

    /// Show the device to the host (`dwc3_gadget_soft_connect`). The
    /// controller has to be reset after it was stopped.
    fn soft_connect(&self) -> Result {
        self.hw.soft_reset()?;
        {
            let mut lpos = self.lpos.lock();
            self.hw.event_buffers_setup();
            *lpos = 0;
        }
        self.lock().start()?;
        self.run_stop(true)
    }

    /// `dwc3_gadget_pullup`.
    fn pullup(&self, on: bool) -> Result {
        {
            let mut state = self.lock();
            state.softconnect = on;
            if state.pullups_connected == on {
                return Ok(());
            }
        }
        self.synchronize();
        let _connect = self.connect.lock();
        if on {
            self.soft_connect()
        } else {
            self.soft_disconnect()
        }
    }

    /// Start the controller again after its events made no sense
    /// (`dwc3_err_recovery_work`).
    fn err_recovery(&self) {
        let _connect = self.connect.lock();
        let recovered = self.recover();
        if let Err(error) = recovered {
            pr_err!(
                "{}: Unable to recover the controller: {error:?}\n",
                self.hw.name
            );
        }
        self.lock().err_state = match recovered {
            Ok(()) => ErrState::None,
            Err(_) => ErrState::Unrecoverable,
        };
    }

    fn recover(&self) -> Result {
        let stopped = self.soft_disconnect();
        let driver = {
            let state = self.lock();
            state.driver.clone().filter(|_| state.async_callbacks)
        };
        if let Some(driver) = driver {
            driver.disconnect(&self.gadget);
        }
        stopped?;
        if !self.lock().softconnect {
            return Ok(());
        }
        self.synchronize();
        {
            let mut state = self.lock();
            state.err_recovery_count += 1;
            if state.err_recovery_count > DWC3_ERR_RECOVERY_MAX {
                return Err(EIO);
            }
        }
        self.soft_connect()
    }

    /// Read the events and handle them (`dwc3_check_event_buf` and
    /// `dwc3_process_event_buf`).
    fn interrupt(&self) -> IrqReturn {
        let mut lpos = self.lpos.lock();
        let count = (self.hw.readl(DWC3_GEVNTCOUNT) & DWC3_GEVNTCOUNT_MASK) as usize;
        if count == 0 {
            return IrqReturn::None;
        }
        if count > DWC3_EVENT_BUFFERS_SIZE {
            // The controller and the driver no longer agree on what was
            // read.
            pr_err!("{}: invalid count({count}) of events\n", self.hw.name);
            self.lock().err_state = ErrState::Recovery;
            self.hw.writel(count as u32, DWC3_GEVNTCOUNT);
            drop(lpos);
            self.err_recovery_work.schedule();
            return IrqReturn::Handled;
        }
        // Mask the interrupt until all of them are handled.
        self.hw.writel(
            DWC3_GEVNTSIZ_INTMASK | DWC3_EVENT_BUFFERS_SIZE as u32,
            DWC3_GEVNTSIZ,
        );
        dma::dma_rmb();
        // Copied out, so that the controller can have the room back.
        let mut events = alloc::vec![0; count];
        let amount = count.min(DWC3_EVENT_BUFFERS_SIZE - *lpos);
        let (first, rest) = events.split_at_mut(amount);
        let _ = self.hw.events.read_bytes(*lpos, first);
        let _ = self.hw.events.read_bytes(0, rest);
        self.hw.writel(count as u32, DWC3_GEVNTCOUNT);
        *lpos = (*lpos + count) % DWC3_EVENT_BUFFERS_SIZE;

        let mut state = self.lock();
        for event in events.as_chunks::<4>().0 {
            state.process_event(Event::from_raw(u32::from_le_bytes(*event)));
        }
        drop(state);

        self.hw
            .writel(DWC3_EVENT_BUFFERS_SIZE as u32, DWC3_GEVNTSIZ);
        if self.hw.has_imod() {
            self.hw.writel(DWC3_GEVNTCOUNT_EHB, DWC3_GEVNTCOUNT);
            self.hw.writel(1, DWC3_DEV_IMOD);
        }
        IrqReturn::Handled
    }
}

/// Endpoint `number`, by the hardware's count.
fn new_ep(hw: &Hardware, udc: &Arc<Udc>, number: usize) -> Arc<Ep> {
    let is_in = number & 1 != 0;
    let (direction, maxpacket) = if is_in {
        ("in", hw.in_maxpacket(number))
    } else {
        ("out", hw.out_maxpacket())
    };
    Ep::new(
        &format!("ep{}{direction}", number >> 1),
        udc.clone(),
        EpCaps {
            type_bulk: true,
            type_int: true,
            dir_in: is_in,
            dir_out: !is_in,
            ..EpCaps::default()
        },
        maxpacket,
        (number >> 1) as u8 | if is_in { USB_DIR_IN } else { USB_DIR_OUT },
    )
}

/// The hardware's number of an endpoint.
pub(crate) fn number_of(address: u8) -> usize {
    usize::from(address & USB_ENDPOINT_NUMBER_MASK) << 1
        | usize::from(address & USB_ENDPOINT_DIR_MASK != 0)
}

/// The interrupt handler.
pub struct Interrupt(pub(crate) Arc<Dwc3>);

impl ThreadedHandler for Interrupt {
    fn handle_threaded(&self) -> IrqReturn {
        self.0.interrupt()
    }
}

/// The controller's state, held. What the methods below do needs that.
pub(crate) struct Locked<'a> {
    pub(crate) dwc: &'a Dwc3,
    /// Always there, except inside [`unlocked`](Self::unlocked).
    state: Option<MutexGuard<'a, State>>,
}

impl Deref for Locked<'_> {
    type Target = State;
    fn deref(&self) -> &State {
        self.state.as_ref().expect("held outside `unlocked`")
    }
}

impl DerefMut for Locked<'_> {
    fn deref_mut(&mut self) -> &mut State {
        self.state.as_mut().expect("held outside `unlocked`")
    }
}

/// The index after `index` in a ring, leaving out the last TRB.
fn next_trb(index: usize) -> usize {
    (index + 1) % (DWC3_TRB_NUM - 1)
}

impl Locked<'_> {
    /// Let the lock go for a call into the gadget driver.
    pub(crate) fn unlocked<R>(&mut self, call: impl FnOnce() -> R) -> R {
        self.state = None;
        let result = call();
        self.state = Some(self.dwc.state.lock());
        result
    }
}

/// How endpoint zero works with packets of `maxpacket` bytes.
fn ep0_desc(maxpacket: u16) -> EndpointDescriptor {
    EndpointDescriptor {
        bEndpointAddress: 0,
        bmAttributes: USB_ENDPOINT_XFER_CONTROL,
        wMaxPacketSize: maxpacket,
        bInterval: 0,
    }
}

/// Requests, commands and transfers.
impl<'a> Locked<'a> {
    pub(crate) fn hw(&self) -> &'a Hardware {
        &self.dwc.hw
    }

    /// The size of endpoint zero's packets.
    pub(crate) fn ep0_maxpacket(&self) -> usize {
        self.eps[0]
            .desc
            .map_or(DWC3_EP0_SETUP_SIZE, |desc| usize::from(desc.maxp()))
    }

    /// Hand a request back to its owner (`dwc3_gadget_giveback`). The lock
    /// is let go meanwhile.
    pub(crate) fn give_back(&mut self, number: usize, req: Req, status: Result) {
        let ep = self.eps[number].ep.clone();
        self.unlocked(|| {
            let Req {
                mut request,
                trb,
                direction_in,
                ..
            } = req;
            request.status = status;
            if trb.is_some()
                && !direction_in
                && let Err(error) = sync_for_cpu(&mut request)
            {
                request.status = Err(error);
            }
            request.give_back(&ep);
        });
    }

    /// Give an endpoint a command and wait until it is done
    /// (`dwc3_send_gadget_ep_cmd`).
    pub(crate) fn send_ep_cmd(&mut self, number: usize, cmd: u32, params: [u32; 3]) -> Result {
        let hw = self.hw();
        let kind = cmd & DWC3_DEPCMD_CMD_MASK;
        // A command may not end while the PHY sleeps.
        let saved = hw.wake_phy();
        let cmd = if kind == DWC3_DEPCMD_UPDATETRANSFER {
            // It has no parameters and no answer.
            cmd & !(DWC3_DEPCMD_CMDIOC | DWC3_DEPCMD_CMDACT)
        } else {
            hw.writel(params[0], dwc3_depcmdpar0(number));
            hw.writel(params[1], dwc3_depcmdpar1(number));
            hw.writel(params[2], dwc3_depcmdpar2(number));
            cmd | DWC3_DEPCMD_CMDACT
        };
        // What the controller is to look at must be in memory by now.
        dma::dma_wmb();
        hw.writel(cmd, dwc3_depcmd(number));

        let end_without_event = kind == DWC3_DEPCMD_ENDTRANSFER && cmd & DWC3_DEPCMD_CMDIOC == 0;
        let result = if cmd & DWC3_DEPCMD_CMDACT == 0 || end_without_event {
            Ok(())
        } else {
            self.wait_for_ep_cmd(number)
        };

        if kind == DWC3_DEPCMD_STARTTRANSFER {
            let index = hw.readl(dwc3_depcmd(number)) >> DWC3_DEPCMD_PARAM_SHIFT & 0x7f;
            let dep = &mut self.eps[number];
            if result.is_ok() {
                dep.flags |= EP_TRANSFER_STARTED;
            }
            if result != Err(ETIMEDOUT) {
                dep.resource_index = index;
            }
        }
        if end_without_event {
            delay::fsleep(Delta::from_millis(1));
        }
        hw.restore_phy(saved);
        result
    }

    fn wait_for_ep_cmd(&self, number: usize) -> Result {
        let hw = self.hw();
        for _ in 0..5000 {
            let reg = hw.readl(dwc3_depcmd(number));
            if reg & DWC3_DEPCMD_CMDACT != 0 {
                continue;
            }
            return match reg >> 12 & 0xf {
                0 => Ok(()),
                status => {
                    pr_warn!(
                        "{}: command {:#x} to endpoint {number} failed: {status}\n",
                        hw.name,
                        reg & DWC3_DEPCMD_CMD_MASK
                    );
                    Err(EINVAL)
                }
            };
        }
        Err(ETIMEDOUT)
    }

    /// Forget which transfers endpoints from `first` on may use: 0 when
    /// the controller starts, 2 when the host chooses a configuration
    /// (`dwc3_gadget_start_config`).
    pub(crate) fn start_config(&mut self, first: usize) -> Result {
        let cmd = DWC3_DEPCMD_DEPSTARTCFG | (first as u32) << DWC3_DEPCMD_PARAM_SHIFT;
        self.send_ep_cmd(0, cmd, [0; 3])?;
        for dep in &mut self.eps[first..] {
            dep.flags &= !EP_RESOURCE_ALLOCATED;
        }
        Ok(())
    }

    /// `dwc3_gadget_set_ep_config`.
    fn set_ep_config(&mut self, number: usize, desc: &EndpointDescriptor, action: u32) -> Result {
        let mut param0 = u32::from(desc.xfer_type()) << DWC3_DEPCFG_EP_TYPE_SHIFT
            | u32::from(desc.maxp()) << DWC3_DEPCFG_MAX_PACKET_SIZE_SHIFT
            | action;
        // Endpoints are numbered as in USB, with the direction as the
        // lowest bit.
        let mut param1 = (number as u32) << DWC3_DEPCFG_EP_NUMBER_SHIFT;
        param1 |= if number <= 1 {
            DWC3_DEPCFG_XFER_COMPLETE_EN | DWC3_DEPCFG_XFER_NOT_READY_EN
        } else {
            DWC3_DEPCFG_XFER_IN_PROGRESS_EN
        };
        if number & 1 != 0 {
            param0 |= (number as u32 >> 1) << DWC3_DEPCFG_FIFO_NUMBER_SHIFT;
        }
        if desc.bInterval != 0 {
            param1 |= u32::from((desc.bInterval - 1).min(13)) << DWC3_DEPCFG_BINTERVAL_M1_SHIFT;
        }
        self.send_ep_cmd(number, DWC3_DEPCMD_SETEPCONFIG, [param0, param1, 0])
    }

    /// Make an endpoint work by its descriptor (`__dwc3_gadget_ep_enable`).
    fn ep_enable(&mut self, number: usize, action: u32) -> Result {
        let desc = self.eps[number].desc.ok_or(EINVAL)?;
        self.set_ep_config(number, &desc, action)?;
        if self.eps[number].flags & EP_RESOURCE_ALLOCATED == 0 {
            // One transfer at a time.
            self.send_ep_cmd(number, DWC3_DEPCMD_SETTRANSFRESOURCE, [1, 0, 0])?;
            self.eps[number].flags |= EP_RESOURCE_ALLOCATED;
        }
        let hw = self.hw();
        let dep = &mut self.eps[number];
        if dep.flags & EP_ENABLED == 0 {
            dep.flags |= EP_ENABLED;
            hw.update(DWC3_DALEPENA, 0, 1 << number);
            dep.trb_dequeue = 0;
            dep.trb_enqueue = 0;
            if let Some(ring) = &dep.ring {
                ring.clear();
                // The last TRB leads to the first, for good.
                ring.write(
                    DWC3_TRB_NUM - 1,
                    Trb {
                        address: ring.dma_address(0),
                        size: 0,
                        ctrl: DWC3_TRBCTL_LINK_TRB | DWC3_TRB_CTRL_HWO,
                    },
                );
            }
        }
        // Start the transfer now, with nothing in it: from here on requests
        // only have to say that there is more.
        let Some(address) = dep.ring.as_ref().map(|ring| ring.dma_address(0)) else {
            return Ok(());
        };
        self.start_transfer(number, address)
    }

    /// Have the controller do the TRBs at `address`.
    pub(crate) fn start_transfer(&mut self, number: usize, address: u64) -> Result {
        self.send_ep_cmd(
            number,
            DWC3_DEPCMD_STARTTRANSFER,
            [(address >> 32) as u32, address as u32, 0],
        )
    }

    /// Stop an endpoint and give all its requests back
    /// (`dwc3_remove_requests`).
    pub(crate) fn remove_requests(&mut self, number: usize, error: Error) {
        self.stop_active_transfer(number, false);
        // It still uses the buffers. The next SETUP stage comes back here.
        if self.eps[number].flags & EP_DELAY_STOP != 0 {
            return;
        }
        loop {
            let dep = &mut self.eps[number];
            let next = dep
                .started
                .pop_front()
                .or_else(|| dep.pending.pop_front())
                .or_else(|| dep.cancelled.pop_front().map(|(req, _)| req));
            let Some(req) = next else {
                break;
            };
            self.give_back(number, req, Err(error));
        }
    }

    /// `__dwc3_gadget_ep_disable`.
    fn ep_disable(&mut self, number: usize) {
        // Nothing can be queued any more, also by a completion below.
        if number > 1 {
            self.eps[number].desc = None;
        }
        if self.eps[number].flags & EP_STALL != 0 {
            let _ = self.ep_set_halt(number, false, false);
        }
        self.hw().update(DWC3_DALEPENA, 1 << number, 0);
        self.remove_requests(number, ESHUTDOWN);
        let mut keep = EP_RESOURCE_ALLOCATED;
        // If the transfer could not be stopped yet, the next SETUP stage
        // does it, which needs these.
        if self.eps[number].flags & EP_DELAY_STOP != 0 {
            keep |= EP_DELAY_STOP | EP_TRANSFER_STARTED;
        }
        self.eps[number].flags &= keep;
    }

    /// How many TRBs are free (`dwc3_calc_trbs_left`).
    fn trbs_left(&self, number: usize) -> usize {
        let dep = &self.eps[number];
        if dep.trb_enqueue == dep.trb_dequeue {
            // Full or empty.
            return match dep.started.front() {
                Some(req) if req.num_trbs != 0 => 0,
                _ => DWC3_TRB_NUM - 1,
            };
        }
        let left = dep.trb_dequeue.wrapping_sub(dep.trb_enqueue) & (DWC3_TRB_NUM - 1);
        if dep.trb_dequeue < dep.trb_enqueue {
            left - 1
        } else {
            left
        }
    }

    /// Write one TRB of a request (`dwc3_prepare_one_trb`).
    fn prepare_one_trb(
        &mut self,
        number: usize,
        req: &mut Req,
        address: u64,
        length: usize,
        chain: bool,
    ) {
        let mut ctrl = DWC3_TRBCTL_NORMAL | DWC3_TRB_CTRL_HWO;
        if !req.direction_in {
            // Go on with the next TRB after a short packet.
            ctrl |= DWC3_TRB_CTRL_CSP;
            if req.request.short_not_ok {
                ctrl |= DWC3_TRB_CTRL_ISP_IMI;
            }
        }
        if chain {
            ctrl |= DWC3_TRB_CTRL_CHN;
        } else if !req.request.no_interrupt {
            ctrl |= DWC3_TRB_CTRL_IOC;
        }
        let dep = &mut self.eps[number];
        let index = dep.trb_enqueue;
        req.trb.get_or_insert(index);
        req.num_trbs += 1;
        if let Some(ring) = &dep.ring {
            ring.write(
                index,
                Trb {
                    address,
                    size: length as u32 & DWC3_TRB_SIZE_MASK,
                    ctrl,
                },
            );
        }
        dep.trb_enqueue = next_trb(index);
    }

    /// Put as many of the waiting requests into the ring as fit, and say
    /// how many TRBs that took (`dwc3_prepare_trbs`).
    fn prepare_trbs(&mut self, number: usize) -> usize {
        let maxpacket = self.eps[number]
            .desc
            .map_or(1, |desc| usize::from(desc.maxp()).max(1));
        let mut prepared = 0;
        while let Some(req) = self.eps[number].pending.front() {
            let length = req.request.length;
            let rest = length % maxpacket;
            // A transfer from the host needs room for whole packets, and
            // one to the host may have to end with an empty packet.
            let (own, extra) = if req.direction_in {
                let empty = req.request.zero && length != 0 && rest == 0;
                (true, empty.then_some(0))
            } else {
                let fill = rest != 0 || length == 0;
                (length != 0, fill.then_some(maxpacket - rest))
            };
            let wanted = usize::from(own) + usize::from(extra.is_some());
            if self.trbs_left(number) < wanted {
                break;
            }
            let Some(mut req) = self.eps[number].pending.pop_front() else {
                break;
            };
            if own {
                let address = req.dma_address();
                self.prepare_one_trb(number, &mut req, address, length, extra.is_some());
            }
            if let Some(extra) = extra {
                let address = self.dwc.bounce.dma_address();
                self.prepare_one_trb(number, &mut req, address, extra, false);
            }
            self.eps[number].started.push_back(req);
            prepared += wanted;
        }
        prepared
    }

    /// Have the controller work on what is queued
    /// (`__dwc3_gadget_kick_transfer`).
    fn kick_transfer(&mut self, number: usize) -> Result {
        let prepared = self.prepare_trbs(number);
        let dep = &mut self.eps[number];
        let starting = dep.flags & EP_TRANSFER_STARTED == 0;
        if prepared == 0 && !starting {
            return Ok(());
        }
        let Some(req) = dep.started.front() else {
            dep.flags |= EP_PENDING_REQUEST;
            return Ok(());
        };
        let result = if starting {
            let first = req.trb.unwrap_or(0);
            let address = dep.ring.as_ref().map_or(0, |ring| ring.dma_address(first));
            self.start_transfer(number, address)
        } else {
            let cmd = DWC3_DEPCMD_UPDATETRANSFER | dep.resource_index << DWC3_DEPCMD_PARAM_SHIFT;
            self.send_ep_cmd(number, cmd, [0; 3])
        };
        if result.is_err() {
            self.stop_active_transfer(number, true);
            self.cancel_started(number, Cancelled::Dequeued);
            if self.eps[number].flags & EP_END_TRANSFER_PENDING == 0 {
                self.cleanup_cancelled_requests(number);
            }
        }
        result
    }

    /// Cancel everything in the ring, once the controller is done with it.
    fn cancel_started(&mut self, number: usize, why: Cancelled) {
        let dep = &mut self.eps[number];
        dep.cancelled
            .extend(dep.started.drain(..).map(|req| (req, why)));
    }

    /// `dwc3_stop_active_transfer`. With `interrupt` the controller says
    /// when it has stopped; without, it has when this returns, unless
    /// `EP_DELAY_STOP` is set.
    pub(crate) fn stop_active_transfer(&mut self, number: usize, interrupt: bool) {
        // Of the control endpoints only a data stage can be stopped.
        if number <= 1 && self.ep0state != Ep0State::Data {
            return;
        }
        let flags = self.eps[number].flags;
        if interrupt && flags & EP_DELAY_STOP != 0
            || flags & EP_TRANSFER_STARTED == 0
            || flags & EP_END_TRANSFER_PENDING != 0
        {
            return;
        }
        // The controller does not do this command while it has a SETUP
        // packet it cannot store. Wait until there is a TRB for one.
        if self.ep0state != Ep0State::Setup && !self.delayed_status {
            self.eps[number].flags |= EP_DELAY_STOP;
            return;
        }
        let mut cmd =
            DWC3_DEPCMD_ENDTRANSFER | self.eps[number].resource_index << DWC3_DEPCMD_PARAM_SHIFT;
        if interrupt {
            cmd |= DWC3_DEPCMD_CMDIOC;
        }
        let result = self.send_ep_cmd(number, cmd, [0; 3]);
        if result == Err(ETIMEDOUT) && self.ep0state != Ep0State::Setup {
            self.eps[number].flags |= EP_DELAY_STOP;
            return;
        }
        if let Err(error) = result {
            pr_err!("{}: end transfer failed: {error:?}\n", self.hw().name);
        }
        let dep = &mut self.eps[number];
        dep.resource_index = 0;
        if !interrupt {
            dep.flags &= !EP_TRANSFER_STARTED;
        } else if result.is_ok() {
            dep.flags |= EP_END_TRANSFER_PENDING;
        }
        dep.flags &= !EP_DELAY_STOP;
    }

    /// Stop everything but endpoint zero (`dwc3_stop_active_transfers`).
    fn stop_active_transfers(&mut self) {
        for number in 2..self.eps.len() {
            self.remove_requests(number, ESHUTDOWN);
        }
    }

    /// Give back the cancelled requests
    /// (`dwc3_gadget_ep_cleanup_cancelled_requests`).
    fn cleanup_cancelled_requests(&mut self, number: usize) {
        while let Some((mut req, why)) = self.eps[number].cancelled.pop_front() {
            // Skip its TRBs, now that the controller does not look at them.
            if req.trb.is_some() {
                let dep = &mut self.eps[number];
                for _ in 0..req.num_trbs {
                    dep.reclaim();
                }
                req.num_trbs = 0;
            }
            self.give_back(number, req, Err(why.error()));
            // Disabled meanwhile, which gives back the rest.
            if self.eps[number].desc.is_none() {
                break;
            }
        }
    }

    /// `__dwc3_gadget_ep_queue`.
    fn ep_queue(&mut self, number: usize, mut request: Box<Request>) -> Result<(), QueueError> {
        if self.err_state != ErrState::None
            || self.eps[number].desc.is_none()
            || !self.pullups_connected
            || !self.connected
        {
            let error = ESHUTDOWN;
            return Err(QueueError { error, request });
        }
        request.actual = 0;
        let dep = &mut self.eps[number];
        dep.pending.push_back(Req::new(request, number & 1 != 0));
        // Not before the last transfer ended and the host may have data.
        if dep.flags & (EP_END_TRANSFER_PENDING | EP_WEDGE | EP_DELAY_STOP | EP_STALL) != 0 {
            dep.flags |= EP_DELAY_START;
            return Ok(());
        }
        let _ = self.kick_transfer(number);
        Ok(())
    }

    /// `dwc3_gadget_ep_dequeue`.
    fn ep_dequeue(&mut self, number: usize, id: u64) -> Result {
        let dep = &mut self.eps[number];
        let is = |req: &Req| req.request.id() == id;
        if dep.cancelled.iter().any(|(req, _)| is(req)) {
            return Ok(());
        }
        if let Some(at) = dep.pending.iter().position(is) {
            if number <= 1 {
                self.ep0_reset_state();
            } else if let Some(req) = dep.pending.remove(at) {
                self.give_back(number, req, Err(ECONNRESET));
            }
            return Ok(());
        }
        if dep.started.iter().any(is) {
            self.stop_active_transfer(number, true);
            self.cancel_started(number, Cancelled::Dequeued);
            return Ok(());
        }
        Err(EINVAL)
    }

    /// `__dwc3_gadget_ep_set_halt`. `protocol` if the host asked for it.
    pub(crate) fn ep_set_halt(&mut self, number: usize, halt: bool, protocol: bool) -> Result {
        if halt {
            let dep = &self.eps[number];
            let trb = match &dep.ring {
                Some(ring) => ring.read(prev_trb(dep.trb_enqueue)),
                None => self.dwc.ep0_trb.read(dep.trb_enqueue),
            };
            let busy = if number & 1 != 0 {
                trb.ctrl & DWC3_TRB_CTRL_HWO != 0
            } else {
                !dep.started.is_empty()
            };
            if !protocol && busy {
                return Err(EAGAIN);
            }
            return match self.send_ep_cmd(number, DWC3_DEPCMD_SETSTALL, [0; 3]) {
                Ok(()) => {
                    self.eps[number].flags |= EP_STALL;
                    Ok(())
                }
                Err(error) => {
                    pr_err!(
                        "{}: failed to set STALL on endpoint {number}\n",
                        self.hw().name
                    );
                    Err(error)
                }
            };
        }
        // The next SETUP packet clears a control endpoint's.
        if number <= 1 {
            self.eps[number].flags &= !(EP_STALL | EP_WEDGE);
            return Ok(());
        }
        self.stop_active_transfer(number, true);
        self.cancel_started(number, Cancelled::Stalled);
        if self.eps[number].flags & (EP_END_TRANSFER_PENDING | EP_DELAY_STOP) != 0 {
            self.eps[number].flags |= EP_PENDING_CLEAR_STALL;
            if protocol {
                self.clear_stall_protocol = number;
            }
            return Ok(());
        }
        self.cleanup_cancelled_requests(number);
        self.clear_stall(number)?;
        self.start_delayed(number);
        Ok(())
    }

    fn clear_stall(&mut self, number: usize) -> Result {
        self.send_ep_cmd(number, DWC3_DEPCMD_CLEARSTALL, [0; 3])
            .inspect_err(|_| {
                pr_err!(
                    "{}: failed to clear STALL on endpoint {number}\n",
                    self.hw().name
                );
            })?;
        self.eps[number].flags &= !(EP_STALL | EP_WEDGE);
        Ok(())
    }

    /// Start what was queued while the endpoint could not.
    fn start_delayed(&mut self, number: usize) {
        if self.eps[number].flags & EP_DELAY_START != 0 {
            let _ = self.kick_transfer(number);
        }
        self.eps[number].flags &= !EP_DELAY_START;
    }
}

/// The index before `index` in a ring.
fn prev_trb(index: usize) -> usize {
    if index == 0 {
        DWC3_TRB_NUM - 2
    } else {
        index - 1
    }
}

impl EpData {
    /// Take back the oldest TRB of the ring. If the controller did not get
    /// to it, make sure it never does. Returns the TRB as it was.
    fn reclaim(&mut self) -> Trb {
        let index = self.trb_dequeue;
        self.trb_dequeue = next_trb(index);
        let Some(ring) = &self.ring else {
            return Trb::default();
        };
        let trb = ring.read(index);
        if trb.ctrl & DWC3_TRB_CTRL_HWO != 0 {
            ring.set_ctrl(index, trb.ctrl & !DWC3_TRB_CTRL_HWO);
        }
        trb
    }
}

/// Starting and stopping, the link, and events.
impl Locked<'_> {
    /// `__dwc3_gadget_set_speed`.
    fn set_speed(&mut self) {
        let hw = self.hw();
        let full = self.max_speed <= Speed::Full && self.max_speed != Speed::Unknown
            || hw.properties.maximum_speed == Speed::Full;
        hw.update(
            DWC3_DCFG,
            DWC3_DCFG_SPEED_MASK,
            if full {
                DWC3_DCFG_FULLSPEED
            } else {
                DWC3_DCFG_HIGHSPEED
            },
        );
    }

    /// `__dwc3_gadget_start`.
    fn start(&mut self) -> Result {
        let hw = self.hw();
        if hw.has_imod() {
            hw.writel(1, DWC3_DEV_IMOD);
            hw.writel(DWC3_GEVNTCOUNT_EHB, DWC3_GEVNTCOUNT);
        }
        hw.update(DWC3_GRXTHRCFG, DWC3_GRXTHRCFG_PKTCNTSEL, 0);
        hw.setup_nump();
        hw.update(DWC3_DCFG, 0, DWC3_DCFG_IGNSTRMPP);
        // The size is known when the speed is.
        self.set_ep0_maxpacket(DWC3_EP0_SETUP_SIZE as u16);
        self.start_config(0)?;
        self.eps[0].flags = 0;
        self.ep_enable(0, DWC3_DEPCFG_ACTION_INIT)?;
        self.eps[1].flags = 0;
        if let Err(error) = self.ep_enable(1, DWC3_DEPCFG_ACTION_INIT) {
            self.ep_disable(0);
            return Err(error);
        }
        self.ep0state = Ep0State::Setup;
        self.ep0_bounced = false;
        self.link_state = DWC3_LINK_STATE_SS_DIS;
        self.delayed_status = false;
        self.ep0_out_start();
        hw.writel(
            DWC3_DEVTEN_EVNTOVERFLOWEN
                | DWC3_DEVTEN_CMDCMPLTEN
                | DWC3_DEVTEN_ERRTICERREN
                | DWC3_DEVTEN_WKUPEVTEN
                | DWC3_DEVTEN_CONNECTDONEEN
                | DWC3_DEVTEN_USBRSTEN
                | DWC3_DEVTEN_DISCONNEVTEN
                | DWC3_DEVTEN_U3L2L1SUSPEN,
            DWC3_DEVTEN,
        );
        hw.enable_susphy(true);
        Ok(())
    }

    /// `__dwc3_gadget_stop`.
    fn stop(&mut self) {
        self.hw().writel(0, DWC3_DEVTEN);
        self.ep_disable(0);
        self.ep_disable(1);
    }

    fn set_ep0_maxpacket(&mut self, maxpacket: u16) {
        self.eps[0].desc = Some(ep0_desc(maxpacket));
        self.eps[1].desc = Some(ep0_desc(maxpacket));
        self.dwc.gadget.ep0().set_maxpacket(maxpacket);
    }

    /// Ask for another state of the link (`dwc3_gadget_set_link_state`).
    fn set_link_state(&self, state: u32) -> Result {
        let hw = self.hw();
        for _ in 0..10000 {
            if hw.readl(DWC3_DSTS) & DWC3_DSTS_DCNRD == 0 {
                // No action first, so that the next write is a change.
                hw.update_dctl(0, 0);
                hw.update_dctl(0, state << DWC3_DCTL_ULSTCHNGREQ_SHIFT);
                return Ok(());
            }
            delay::udelay(Delta::from_micros(5));
        }
        Err(ETIMEDOUT)
    }

    /// Whether to hear of every change of the link
    /// (`dwc3_gadget_enable_linksts_evts`).
    fn enable_link_events(&self, enable: bool) {
        self.hw().update(
            DWC3_DEVTEN,
            DWC3_DEVTEN_ULSTCNGEN,
            if enable { DWC3_DEVTEN_ULSTCNGEN } else { 0 },
        );
    }

    /// Wake the host (`dwc3_gadget_wakeup`).
    fn wakeup(&mut self) -> Result {
        if self.err_state != ErrState::None {
            return Err(ESHUTDOWN);
        }
        if !self.wakeup_configured || !self.wakeup_armed {
            return Err(EINVAL);
        }
        let status = self.hw().readl(DWC3_DSTS);
        match status >> DWC3_DSTS_USBLNKST_SHIFT & DWC3_LINK_STATE_MASK {
            DWC3_LINK_STATE_RESET
            | DWC3_LINK_STATE_RX_DET
            | DWC3_LINK_STATE_U3
            | DWC3_LINK_STATE_U2
            | DWC3_LINK_STATE_U1
            | DWC3_LINK_STATE_RESUME => {}
            _ => return Err(EINVAL),
        }
        // The change to U0 says when the host is awake.
        self.enable_link_events(true);
        self.set_link_state(DWC3_LINK_STATE_RECOV)
            .inspect_err(|_| self.enable_link_events(false))
    }

    /// `dwc3_gadget_set_test_mode`.
    pub(crate) fn set_test_mode(&self, mode: u8) {
        self.hw().update_dctl(
            DWC3_DCTL_TSTCTRL_MASK,
            u32::from(mode) << DWC3_DCTL_TSTCTRL_SHIFT,
        );
    }

    /// Call the gadget driver, if it wants to be.
    fn call_driver(&mut self, call: impl FnOnce(&Arc<dyn GadgetDriver>, &Arc<Gadget>)) {
        let gadget = &self.dwc.gadget;
        if self.async_callbacks
            && let Some(driver) = self.driver.clone()
        {
            self.unlocked(|| call(&driver, gadget));
        }
    }

    fn process_event(&mut self, event: Event) {
        match event {
            Event::Endpoint(event) => self.endpoint_event(&event),
            Event::Device(kind, info) => self.device_event(kind, info),
            Event::Other(raw) => {
                pr_err!("{}: UNKNOWN IRQ type {raw:#x}\n", self.hw().name);
            }
        }
    }

    /// `dwc3_endpoint_interrupt`.
    fn endpoint_event(&mut self, event: &Depevt) {
        let number = event.endpoint_number;
        let Some(dep) = self.eps.get(number) else {
            pr_warn!(
                "{}: spurious event, endpoint {number} is not allocated\n",
                self.hw().name
            );
            return;
        };
        if dep.flags & EP_ENABLED == 0 {
            if number > 1 && dep.flags & EP_TRANSFER_STARTED == 0 {
                return;
            }
            // Only the end of what was going on matters.
            let ended = event.endpoint_event == DWC3_DEPEVT_EPCMDCMPLT
                || number <= 1 && event.endpoint_event == DWC3_DEPEVT_XFERCOMPLETE;
            if !ended {
                return;
            }
        }
        if number <= 1 {
            self.ep0_event(event);
            return;
        }
        match event.endpoint_event {
            DWC3_DEPEVT_XFERINPROGRESS => {
                if self.eps[number].desc.is_some() {
                    self.trbs_complete(number, event);
                }
            }
            DWC3_DEPEVT_XFERCOMPLETE => {
                self.eps[number].flags &= !EP_TRANSFER_STARTED;
                self.trbs_complete(number, event);
            }
            DWC3_DEPEVT_EPCMDCMPLT => self.command_complete(number, event),
            // Not ready matters to isochronous endpoints only.
            DWC3_DEPEVT_XFERNOTREADY | DWC3_DEPEVT_RXTXFIFOEVT | DWC3_DEPEVT_STREAMEVT => {}
            other => pr_err!("{}: unknown endpoint event {other}\n", self.hw().name),
        }
    }

    /// The controller got through some TRBs
    /// (`dwc3_gadget_endpoint_trbs_complete`).
    fn trbs_complete(&mut self, number: usize, event: &Depevt) {
        let status = if event.status & DEPEVT_STATUS_BUSERR != 0 {
            Err(ECONNRESET)
        } else {
            Ok(())
        };
        while !self.eps[number].started.is_empty() {
            let last = self.request_complete(number, event, status);
            // The endpoint may be disabled meanwhile, which gives back the
            // rest.
            if last || self.eps[number].desc.is_none() {
                break;
            }
        }
        let connected = self.pullups_connected && self.connected;
        let dep = &self.eps[number];
        if dep.flags & EP_END_TRANSFER_PENDING != 0 || dep.desc.is_none() || !connected {
            return;
        }
        if !dep.pending.is_empty() || dep.started.front().is_some_and(|req| req.num_trbs != 0) {
            let _ = self.kick_transfer(number);
        }
    }

    /// Take back the TRBs of the oldest request, and the request if that
    /// was all. Whether this was the last one the event is about
    /// (`dwc3_gadget_ep_cleanup_completed_request`).
    fn request_complete(&mut self, number: usize, event: &Depevt, status: Result) -> bool {
        let bounce = self.dwc.bounce.dma_address();
        let dep = &mut self.eps[number];
        let Some(mut req) = dep.started.pop_front() else {
            return true;
        };
        let mut last = false;
        while req.num_trbs > 0 && !last {
            let trb = dep.reclaim();
            req.num_trbs -= 1;
            // What went to the bounce buffer is not the request's.
            if trb.address == bounce {
                last = true;
                break;
            }
            req.remaining += (trb.size & DWC3_TRB_SIZE_MASK) as usize;
            // After a short packet the controller skips the rest of the
            // chain; so does this, up to its end.
            last = event.status & DEPEVT_STATUS_SHORT != 0 && trb.ctrl & DWC3_TRB_CTRL_CHN == 0
                || trb.ctrl & DWC3_TRB_CTRL_IOC != 0;
        }
        req.request.actual = req.request.length.saturating_sub(req.remaining);
        if req.num_trbs > 0 {
            dep.started.push_front(req);
            return last;
        }
        // The event is about the TRB that asked for it, not about those
        // before.
        let status = if req.request.no_interrupt {
            Ok(())
        } else {
            status
        };
        self.give_back(number, req, status);
        last
    }

    /// A transfer has ended (`dwc3_gadget_endpoint_command_complete`).
    fn command_complete(&mut self, number: usize, event: &Depevt) {
        if event.parameters >> 8 & 0xf != DWC3_DEPCMD_ENDTRANSFER {
            return;
        }
        self.eps[number].flags &= !(EP_END_TRANSFER_PENDING | EP_TRANSFER_STARTED);
        self.cleanup_cancelled_requests(number);
        if self.eps[number].flags & EP_PENDING_CLEAR_STALL != 0 {
            self.eps[number].flags &= !EP_PENDING_CLEAR_STALL;
            if self.clear_stall(number).is_err() {
                if self.delayed_status {
                    self.ep0_stall_and_restart();
                }
                return;
            }
            if self.clear_stall_protocol == number {
                self.ep0_send_delayed_status();
            }
        }
        self.start_delayed(number);
    }

    /// `dwc3_gadget_interrupt`.
    fn device_event(&mut self, kind: u32, info: u32) {
        let link = info & DWC3_LINK_STATE_MASK;
        match kind {
            DWC3_DEVICE_EVENT_DISCONNECT => self.disconnect_event(),
            DWC3_DEVICE_EVENT_RESET => self.reset_event(),
            DWC3_DEVICE_EVENT_CONNECT_DONE => self.connect_done_event(),
            DWC3_DEVICE_EVENT_WAKEUP => {
                self.suspended = false;
                self.call_driver(|driver, gadget| driver.resume(gadget));
                self.link_state = link;
            }
            DWC3_DEVICE_EVENT_LINK_STATUS_CHANGE => self.link_event(link),
            DWC3_DEVICE_EVENT_SUSPEND => {
                if !self.suspended && link == DWC3_LINK_STATE_U3 {
                    self.suspended = true;
                    self.call_driver(|driver, gadget| driver.suspend(gadget));
                }
                self.link_state = link;
            }
            DWC3_DEVICE_EVENT_SOF
            | DWC3_DEVICE_EVENT_ERRATIC_ERROR
            | DWC3_DEVICE_EVENT_CMD_CMPL
            | DWC3_DEVICE_EVENT_OVERFLOW => {}
            other => pr_warn!("{}: UNKNOWN IRQ {other}\n", self.hw().name),
        }
    }

    /// `dwc3_gadget_disconnect_interrupt`.
    fn disconnect_event(&mut self) {
        let hw = self.hw();
        self.suspended = false;
        let _ = self.set_link_state(DWC3_LINK_STATE_RX_DET);
        hw.update_dctl(DWC3_DCTL_INITU1ENA | DWC3_DCTL_INITU2ENA, 0);
        self.connected = false;
        self.call_driver(|driver, gadget| driver.disconnect(gadget));
        let gadget = &self.dwc.gadget;
        gadget.set_speed(Speed::Unknown);
        self.setup_packet_pending = false;
        self.wakeup_armed = false;
        self.enable_link_events(false);
        gadget.set_state(DeviceState::NotAttached);
        self.ep0_reset_state();
    }

    /// `dwc3_gadget_reset_interrupt`.
    fn reset_event(&mut self) {
        let hw = self.hw();
        self.suspended = false;
        if self.err_state == ErrState::None {
            self.err_recovery_count = 0;
        }
        // No requests until everything old is gone.
        self.connected = false;
        if self.dwc.gadget.speed() != Speed::Unknown {
            self.call_driver(|driver, gadget| gadget.udc_reset(driver));
        }
        self.ep0_reset_state();
        self.stop_active_transfers();
        self.connected = true;
        hw.update_dctl(DWC3_DCTL_TSTCTRL_MASK, 0);
        self.test_mode = None;
        self.wakeup_armed = false;
        self.enable_link_events(false);
        // `dwc3_clear_stall_all_ep`.
        for number in 1..self.eps.len() {
            if self.eps[number].flags & EP_STALL != 0 {
                self.eps[number].flags &= !EP_STALL;
                let _ = self.send_ep_cmd(number, DWC3_DEPCMD_CLEARSTALL, [0; 3]);
            }
        }
        hw.update(DWC3_DCFG, DWC3_DCFG_DEVADDR_MASK, 0);
    }

    /// The speed is known (`dwc3_gadget_conndone_interrupt`).
    fn connect_done_event(&mut self) {
        if !self.softconnect {
            return;
        }
        let hw = self.hw();
        let speed = match hw.readl(DWC3_DSTS) & DWC3_DSTS_CONNECTSPD {
            DWC3_DSTS_HIGHSPEED => Speed::High,
            DWC3_DSTS_FULLSPEED => Speed::Full,
            other => {
                pr_err!("{}: connected at an unknown speed ({other})\n", hw.name);
                return;
            }
        };
        self.set_ep0_maxpacket(64);
        self.dwc.gadget.set_speed(speed);
        let properties = &hw.properties;
        if properties.usb2_gadget_lpm_disable {
            hw.update(DWC3_DCFG, DWC3_DCFG_LPM_CAP, 0);
            hw.update_dctl(DWC3_DCTL_HIRD_THRES_MASK, 0);
        } else {
            // Let the host put the link to a light sleep.
            hw.update(DWC3_DCFG, 0, DWC3_DCFG_LPM_CAP);
            let threshold =
                properties.hird_threshold | u32::from(properties.is_utmi_l1_suspend) << 4;
            let mut clear = DWC3_DCTL_HIRD_THRES_MASK | DWC3_DCTL_L1_HIBER_EN;
            let mut set = threshold << DWC3_DCTL_HIRD_THRES_SHIFT & DWC3_DCTL_HIRD_THRES_MASK;
            if properties.has_lpm_erratum {
                clear |= DWC3_DCTL_NYET_THRES_MASK;
                set |= properties.lpm_nyet_threshold << DWC3_DCTL_NYET_THRES_SHIFT
                    & DWC3_DCTL_NYET_THRES_MASK;
            }
            hw.update_dctl(clear, set);
        }
        for number in [0, 1] {
            if self.ep_enable(number, DWC3_DEPCFG_ACTION_MODIFY).is_err() {
                pr_err!("{}: failed to enable ep0\n", hw.name);
                return;
            }
        }
    }

    /// `dwc3_gadget_linksts_change_interrupt`.
    fn link_event(&mut self, next: u32) {
        match next {
            // The host is awake: this was all there was to hear.
            DWC3_LINK_STATE_U0 => {
                if self.wakeup_armed {
                    self.enable_link_events(false);
                    self.call_driver(|driver, gadget| driver.resume(gadget));
                    self.suspended = false;
                }
            }
            DWC3_LINK_STATE_U2 | DWC3_LINK_STATE_U3 => {
                self.call_driver(|driver, gadget| driver.suspend(gadget));
            }
            DWC3_LINK_STATE_RESUME => {
                self.call_driver(|driver, gadget| driver.resume(gadget));
            }
            _ => {}
        }
        self.link_state = next;
    }
}

impl EpOps for Udc {
    fn enable(&self, ep: &Arc<Ep>, desc: &EndpointDescriptor) -> Result {
        if desc.xfer_type() == USB_ENDPOINT_XFER_ISOC {
            return Err(EINVAL);
        }
        let dwc = self.dwc()?;
        let mut state = dwc.lock();
        let number = number_of(ep.address());
        // Endpoint zero is always on.
        if number <= 1 || number >= state.eps.len() {
            return Err(EINVAL);
        }
        if state.eps[number].flags & EP_ENABLED != 0 {
            pr_warn!("{}: {} is already enabled\n", dwc.hw.name, ep.name());
            return Ok(());
        }
        state.eps[number].desc = Some(*desc);
        state
            .ep_enable(number, DWC3_DEPCFG_ACTION_INIT)
            .inspect_err(|_| state.eps[number].desc = None)
    }

    fn disable(&self, ep: &Arc<Ep>) -> Result {
        let number = number_of(ep.address());
        if number <= 1 {
            return Err(EINVAL);
        }
        let dwc = self.dwc()?;
        let mut state = dwc.lock();
        if state.eps.get(number).ok_or(EINVAL)?.flags & EP_ENABLED != 0 {
            state.ep_disable(number);
        }
        Ok(())
    }

    fn alloc_request(&self, _ep: &Arc<Ep>, length: usize) -> Result<Option<Box<dyn Any + Send>>> {
        if length == 0 {
            return Ok(None);
        }
        // More does not fit into one TRB.
        if length > DWC3_TRB_SIZE_MASK as usize {
            return Err(EINVAL);
        }
        Ok(Some(Box::new(self.dwc()?.dma.zeroed_slice::<u8>(length)?)))
    }

    fn queue(&self, ep: &Arc<Ep>, request: Box<Request>) -> Result<(), QueueError> {
        let number = number_of(ep.address());
        let copied = if number == 0 || number & 1 != 0 {
            sync_for_device(&request)
        } else {
            Ok(())
        };
        let dwc = match copied.and_then(|()| self.dwc()) {
            Ok(dwc) => dwc,
            Err(error) => return Err(QueueError { error, request }),
        };
        let mut state = dwc.lock();
        if number == 0 {
            if state.err_state != ErrState::None {
                let error = ESHUTDOWN;
                return Err(QueueError { error, request });
            }
            state.ep0_queue(request)
        } else {
            state.ep_queue(number, request)
        }
    }

    fn dequeue(&self, ep: &Arc<Ep>, id: u64) -> Result {
        self.dwc()?.lock().ep_dequeue(number_of(ep.address()), id)
    }

    fn set_halt(&self, ep: &Arc<Ep>, halt: bool) -> Result {
        let dwc = self.dwc()?;
        let mut state = dwc.lock();
        if state.err_state != ErrState::None {
            return Err(ESHUTDOWN);
        }
        match number_of(ep.address()) {
            0 => {
                state.ep0_stall_and_restart();
                Ok(())
            }
            number => state.ep_set_halt(number, halt, false),
        }
    }

    fn set_wedge(&self, ep: &Arc<Ep>) -> Result {
        let dwc = self.dwc()?;
        let mut state = dwc.lock();
        if state.err_state != ErrState::None {
            return Err(ESHUTDOWN);
        }
        let number = number_of(ep.address());
        state.eps[number].flags |= EP_WEDGE;
        if number == 0 {
            state.ep0_stall_and_restart();
            return Ok(());
        }
        state.ep_set_halt(number, true, false)
    }
}

impl GadgetOps for Udc {
    fn get_frame(&self) -> Result<u32> {
        let status = self.dwc()?.hw.readl(DWC3_DSTS);
        Ok(status >> DWC3_DSTS_SOFFN_SHIFT & DWC3_DSTS_SOFFN_MASK)
    }

    fn wakeup(&self) -> Result {
        self.dwc()?.lock().wakeup()
    }

    fn set_remote_wakeup(&self, set: bool) -> Result {
        self.dwc()?.lock().wakeup_configured = set;
        Ok(())
    }

    fn set_selfpowered(&self, set: bool) -> Result {
        self.dwc()?.lock().selfpowered = set;
        Ok(())
    }

    fn pullup(&self, on: bool) -> Result {
        self.dwc()?.pullup(on)
    }

    fn udc_start(&self, _gadget: &Arc<Gadget>, driver: Arc<dyn GadgetDriver>) -> Result {
        self.dwc()?.lock().driver = Some(driver);
        Ok(())
    }

    fn udc_stop(&self) {
        if let Ok(dwc) = self.dwc() {
            // Dropped without the lock.
            let driver = dwc.lock().driver.take();
            drop(driver);
        }
    }

    fn udc_set_speed(&self, speed: Speed) {
        if let Ok(dwc) = self.dwc() {
            dwc.lock().max_speed = speed;
        }
    }

    fn udc_async_callbacks(&self, enable: bool) {
        if let Ok(dwc) = self.dwc() {
            dwc.lock().async_callbacks = enable;
            if !enable {
                dwc.synchronize();
            }
        }
    }
}
