// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2010 Texas Instruments
// Author: Felipe Balbi <balbi@ti.com>

// Translated in part from Linux 7.3.5's drivers/usb/gadget/udc/core.c,
// which is GPL-2.0.

//! What a machine is to the USB host it is plugged into.
//!
//! Linux's Rust crate has no gadget API yet; this one is Kestrel's, shaped
//! like Linux's C one (`include/linux/usb/gadget.h`). The driver of a
//! device controller makes a [`Gadget`] with its endpoints ([`Ep`]) and
//! adds it ([`add_gadget`]). A gadget driver ([`GadgetDriver`]) says what
//! the device is: it is bound to the first controller that is free, now or
//! when one comes ([`register_driver`]), answers the host's control
//! requests, and moves data with [`Request`]s on the endpoints.
//!
//! Where it differs from Linux's:
//!
//! - A request belongs to whoever has it. Queueing hands it to the
//!   controller's driver, and completion hands it back to the function it
//!   was made with, so nobody can touch its buffer while the hardware does.
//! - A request is made with its buffer, which lets the controller's driver
//!   set the memory for the hardware aside then, when it may sleep.
//! - Everything may be called from tasks only; interrupt handlers are
//!   tasks here. Callbacks run with no lock of the controller's held.
//!
//! Left out: streams, isochronous endpoints, scatter lists, SuperSpeed's
//! companion descriptors, OTG, and the files in sysfs.

use core::any::Any;
use core::sync::atomic::{AtomicU64, Ordering};

use rust_alloc::boxed::Box;
use rust_alloc::string::String;
use rust_alloc::sync::{Arc, Weak};
use rust_alloc::vec;
use rust_alloc::vec::Vec;

use super::ch9::{
    CtrlRequest, DeviceState, EndpointDescriptor, Speed, USB_ENDPOINT_XFER_BULK,
    USB_ENDPOINT_XFER_CONTROL, USB_ENDPOINT_XFER_INT, USB_ENDPOINT_XFER_ISOC,
};
use crate::error::{EBUSY, EINVAL, EOPNOTSUPP, ESHUTDOWN, Error, Result};
use crate::sync::{Mutex, SpinLock};
use crate::{pr_err, pr_info};

/// What becomes of a request that is done: it comes back.
pub type Complete = Arc<dyn Fn(&Arc<Ep>, Box<Request>) + Send + Sync>;

/// Data to move on an endpoint, Linux's `struct usb_request`.
pub struct Request {
    id: u64,
    /// The data. Its size does not change over the request's life.
    buf: Vec<u8>,
    /// How much of the buffer to send, or to receive at most.
    pub length: usize,
    /// End a transfer to the host with an empty packet if its last packet
    /// is full, so that the host sees the end.
    pub zero: bool,
    /// A transfer from the host that is shorter than asked is an error.
    pub short_not_ok: bool,
    /// The completion may come late, with that of a later request.
    pub no_interrupt: bool,
    /// How it went. `ESHUTDOWN` if the endpoint was disabled, `ECONNRESET`
    /// if the request was taken back.
    pub status: Result,
    /// How many bytes moved.
    pub actual: usize,
    complete: Complete,
    /// The controller driver's own.
    pub hcpriv: Option<Box<dyn Any + Send>>,
}

impl Request {
    /// What names the request while the controller has it
    /// ([`Ep::dequeue`]).
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The buffer, all of it.
    pub fn buf(&self) -> &[u8] {
        &self.buf
    }

    /// The buffer, to fill it.
    pub fn buf_mut(&mut self) -> &mut [u8] {
        &mut self.buf
    }

    /// What was received.
    pub fn received(&self) -> &[u8] {
        &self.buf[..self.actual.min(self.buf.len())]
    }

    /// Make the request carry `data`, as much of it as fits.
    pub fn fill(&mut self, data: &[u8]) {
        let length = data.len().min(self.buf.len());
        self.buf[..length].copy_from_slice(&data[..length]);
        self.length = length;
    }

    /// Hand the request back to its owner, Linux's
    /// `usb_gadget_giveback_request`. The caller holds no locks.
    pub fn give_back(self: Box<Self>, ep: &Arc<Ep>) {
        let complete = self.complete.clone();
        complete(ep, self);
    }
}

impl core::fmt::Debug for Request {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "request {} ({}/{}, {:?})",
            self.id, self.actual, self.length, self.status
        )
    }
}

/// A request that was not queued, with the reason.
#[derive(Debug)]
pub struct QueueError {
    pub error: Error,
    pub request: Box<Request>,
}

/// What an endpoint can do, Linux's `struct usb_ep_caps`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EpCaps {
    pub type_control: bool,
    pub type_iso: bool,
    pub type_bulk: bool,
    pub type_int: bool,
    pub dir_in: bool,
    pub dir_out: bool,
}

/// What the driver of a controller does for an endpoint, Linux's `struct
/// usb_ep_ops`.
pub trait EpOps: Send + Sync {
    /// Make the endpoint work as `desc` says.
    fn enable(&self, ep: &Arc<Ep>, desc: &EndpointDescriptor) -> Result;
    /// Stop it; its requests come back with `ESHUTDOWN`, normally before
    /// this returns. A controller that cannot stop a transfer now gives
    /// them back when it has.
    fn disable(&self, ep: &Arc<Ep>) -> Result;
    /// What the driver keeps with a request of `length` bytes at most. May
    /// sleep.
    fn alloc_request(&self, ep: &Arc<Ep>, length: usize) -> Result<Option<Box<dyn Any + Send>>> {
        let _ = (ep, length);
        Ok(None)
    }
    /// Take the request and move its data in its turn.
    fn queue(&self, ep: &Arc<Ep>, request: Box<Request>) -> Result<(), QueueError>;
    /// Give the request back early, with `ECONNRESET`. An error if the
    /// endpoint does not have it.
    fn dequeue(&self, ep: &Arc<Ep>, id: u64) -> Result;
    /// Answer the host's packets with STALL, or stop doing so.
    fn set_halt(&self, ep: &Arc<Ep>, halt: bool) -> Result;
    /// Halt, and stay so when the host clears the halt.
    fn set_wedge(&self, ep: &Arc<Ep>) -> Result {
        self.set_halt(ep, true)
    }
}

struct EpState {
    maxpacket: u16,
    desc: Option<EndpointDescriptor>,
    enabled: bool,
    claimed: bool,
    address: u8,
}

/// An endpoint, Linux's `struct usb_ep`.
pub struct Ep {
    name: String,
    ops: Arc<dyn EpOps>,
    caps: EpCaps,
    maxpacket_limit: u16,
    state: SpinLock<EpState>,
}

impl Ep {
    /// An endpoint named `name`. The digits after `ep` are its number, as
    /// in `ep1in`; without any, one is chosen when it is claimed.
    pub fn new(
        name: &str,
        ops: Arc<dyn EpOps>,
        caps: EpCaps,
        maxpacket_limit: u16,
        address: u8,
    ) -> Arc<Ep> {
        Arc::new(Ep {
            name: name.into(),
            ops,
            caps,
            maxpacket_limit,
            state: SpinLock::__new(EpState {
                maxpacket: maxpacket_limit,
                desc: None,
                enabled: false,
                claimed: false,
                address,
            }),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn caps(&self) -> EpCaps {
        self.caps
    }

    /// The largest packets the hardware can do here.
    pub fn maxpacket_limit(&self) -> u16 {
        self.maxpacket_limit
    }

    /// The size of packets now.
    pub fn maxpacket(&self) -> u16 {
        self.state.lock().maxpacket
    }

    /// Set the size of packets; the controller's driver does when the
    /// speed is known.
    pub fn set_maxpacket(&self, maxpacket: u16) {
        self.state.lock().maxpacket = maxpacket;
    }

    pub fn address(&self) -> u8 {
        self.state.lock().address
    }

    pub fn enabled(&self) -> bool {
        self.state.lock().enabled
    }

    /// The descriptor the endpoint works by.
    pub fn desc(&self) -> Option<EndpointDescriptor> {
        self.state.lock().desc
    }

    /// Set the descriptor to enable the endpoint with, and the size of
    /// packets with it.
    pub fn set_desc(&self, desc: Option<EndpointDescriptor>) {
        let mut state = self.state.lock();
        state.desc = desc;
        if let Some(desc) = desc {
            state.maxpacket = desc.maxp();
        }
    }

    /// Make the endpoint work as its descriptor says (`usb_ep_enable`).
    pub fn enable(self: &Arc<Self>) -> Result {
        let desc = {
            let state = self.state.lock();
            if state.enabled {
                return Ok(());
            }
            state.desc
        };
        let Some(desc) = desc.filter(|desc| desc.maxp() > 0) else {
            pr_err!("usb gadget: {}: no descriptor to enable it\n", self.name);
            return Err(EINVAL);
        };
        self.ops.enable(self, &desc)?;
        self.state.lock().enabled = true;
        Ok(())
    }

    /// Stop the endpoint; its requests come back with `ESHUTDOWN`
    /// (`usb_ep_disable`).
    pub fn disable(self: &Arc<Self>) -> Result {
        if !self.enabled() {
            return Ok(());
        }
        self.ops.disable(self)?;
        self.state.lock().enabled = false;
        Ok(())
    }

    /// Make a request of `length` bytes that goes to `complete` when it is
    /// done (`usb_ep_alloc_request`, and a buffer). May sleep.
    pub fn alloc_request(
        self: &Arc<Self>,
        length: usize,
        complete: Complete,
    ) -> Result<Box<Request>> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let hcpriv = self.ops.alloc_request(self, length)?;
        Ok(Box::new(Request {
            id: NEXT.fetch_add(1, Ordering::Relaxed),
            buf: vec![0; length],
            length,
            zero: false,
            short_not_ok: false,
            no_interrupt: false,
            status: Ok(()),
            actual: 0,
            complete,
            hcpriv,
        }))
    }

    /// Hand the request to the hardware (`usb_ep_queue`).
    pub fn queue(self: &Arc<Self>, mut request: Box<Request>) -> Result<(), QueueError> {
        let shut = {
            let state = self.state.lock();
            !state.enabled && state.address != 0
        };
        let error = if shut {
            Some(ESHUTDOWN)
        } else if request.length > request.buf.len() {
            Some(EINVAL)
        } else {
            None
        };
        if let Some(error) = error {
            return Err(QueueError { error, request });
        }
        request.status = Ok(());
        request.actual = 0;
        self.ops.queue(self, request)
    }

    /// Have the request named `id` come back early (`usb_ep_dequeue`).
    pub fn dequeue(self: &Arc<Self>, id: u64) -> Result {
        self.ops.dequeue(self, id)
    }

    /// Answer the host with STALL until it clears that
    /// (`usb_ep_set_halt`).
    pub fn set_halt(self: &Arc<Self>) -> Result {
        self.ops.set_halt(self, true)
    }

    /// Undo [`set_halt`](Ep::set_halt) (`usb_ep_clear_halt`).
    pub fn clear_halt(self: &Arc<Self>) -> Result {
        self.ops.set_halt(self, false)
    }

    /// Halt, and stay so whatever the host does (`usb_ep_set_wedge`).
    pub fn set_wedge(self: &Arc<Self>) -> Result {
        self.ops.set_wedge(self)
    }
}

/// What the driver of a controller does for the whole device, Linux's
/// `struct usb_gadget_ops`.
pub trait GadgetOps: Send + Sync {
    /// The number of the frame the host is at.
    fn get_frame(&self) -> Result<u32> {
        Err(EOPNOTSUPP)
    }
    /// Wake a sleeping host.
    fn wakeup(&self) -> Result {
        Err(EOPNOTSUPP)
    }
    /// Whether the host may let the device wake it.
    fn set_remote_wakeup(&self, set: bool) -> Result {
        let _ = set;
        Err(EOPNOTSUPP)
    }
    /// What the device says about its power (`GET_STATUS`).
    fn set_selfpowered(&self, set: bool) -> Result {
        let _ = set;
        Err(EOPNOTSUPP)
    }
    /// The device may take this much current from the cable.
    fn vbus_draw(&self, milliamperes: u32) -> Result {
        let _ = milliamperes;
        Err(EOPNOTSUPP)
    }
    /// Show the device to the host, or take it away. When it is taken away
    /// all requests come back before this returns.
    fn pullup(&self, on: bool) -> Result;
    /// Get ready for `driver`'s sake.
    fn udc_start(&self, gadget: &Arc<Gadget>, driver: Arc<dyn GadgetDriver>) -> Result;
    fn udc_stop(&self);
    /// Go no faster than this.
    fn udc_set_speed(&self, speed: Speed) {
        let _ = speed;
    }
    /// Whether to call the driver on events. When turned off, no call is
    /// under way any more once this returns (Linux waits for the interrupt
    /// handler itself, `gadget->irq`).
    fn udc_async_callbacks(&self, enable: bool) {
        let _ = enable;
    }
    /// Whether the endpoints claimed so far work together.
    fn check_config(&self, gadget: &Gadget) -> Result {
        let _ = gadget;
        Ok(())
    }
}

/// What to do with a control request the driver was asked about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupStage {
    /// The driver queued what the request needs on endpoint zero.
    Queued,
    /// It will, later (`USB_GADGET_DELAYED_STATUS`).
    Delayed,
}

/// What the device is, Linux's `struct usb_gadget_driver`.
pub trait GadgetDriver: Send + Sync {
    /// Its name.
    fn function(&self) -> &str;
    /// The fastest link it has descriptors for.
    fn max_speed(&self) -> Speed;
    /// Get ready on `gadget`, which the host does not see yet.
    fn bind(self: Arc<Self>, gadget: &Arc<Gadget>) -> Result;
    /// Let go of it; the host does not see it any more.
    fn unbind(&self, gadget: &Arc<Gadget>);
    /// Answer a control request the controller does not handle itself. An
    /// error becomes a STALL.
    fn setup(&self, gadget: &Arc<Gadget>, request: &CtrlRequest) -> Result<SetupStage>;
    /// The host is gone.
    fn disconnect(&self, gadget: &Arc<Gadget>);
    /// The host started over.
    fn reset(&self, gadget: &Arc<Gadget>) {
        self.disconnect(gadget);
    }
    /// The host sleeps, or woke up.
    fn suspend(&self, gadget: &Arc<Gadget>) {
        let _ = gadget;
    }
    fn resume(&self, gadget: &Arc<Gadget>) {
        let _ = gadget;
    }
}

struct Status {
    speed: Speed,
    state: DeviceState,
    milliamperes: u32,
    selfpowered: bool,
    in_epnum: u8,
    out_epnum: u8,
}

/// Whether the host sees the device, which Linux has in `struct usb_udc`
/// and `struct usb_gadget`.
struct Connection {
    /// `udc_start` was called.
    started: bool,
    /// The driver is bound.
    allow_connect: bool,
    /// There is power on the cable, or nobody says.
    vbus: bool,
    /// Connected, or to be as soon as the rest allows it.
    connected: bool,
    /// A function is not ready for the host.
    deactivated: bool,
}

/// What a controller can do, for [`Gadget::new`].
#[derive(Clone, Copy, Debug)]
pub struct GadgetCaps {
    pub max_speed: Speed,
    /// It can take part in link power management.
    pub lpm_capable: bool,
    /// It can wake the host.
    pub wakeup_capable: bool,
}

/// A device controller, Linux's `struct usb_gadget` and `struct usb_udc`.
pub struct Gadget {
    name: String,
    ops: Arc<dyn GadgetOps>,
    caps: GadgetCaps,
    ep0: Arc<Ep>,
    eps: Vec<Arc<Ep>>,
    status: SpinLock<Status>,
    connection: Mutex<Connection>,
    driver: SpinLock<Option<Arc<dyn GadgetDriver>>>,
    /// The gadget itself, for callbacks.
    me: Weak<Gadget>,
}

impl Gadget {
    /// The controller named `name`, whose endpoints but the first are
    /// `eps`.
    pub fn new(
        name: &str,
        ops: Arc<dyn GadgetOps>,
        caps: GadgetCaps,
        ep0: Arc<Ep>,
        eps: Vec<Arc<Ep>>,
    ) -> Arc<Gadget> {
        Arc::new_cyclic(|me| Gadget {
            me: me.clone(),
            name: name.into(),
            ops,
            caps,
            ep0,
            eps,
            status: SpinLock::__new(Status {
                speed: Speed::Unknown,
                state: DeviceState::NotAttached,
                milliamperes: 0,
                selfpowered: false,
                in_epnum: 0,
                out_epnum: 0,
            }),
            connection: Mutex::__new(Connection {
                started: false,
                allow_connect: false,
                vbus: true,
                connected: false,
                deactivated: false,
            }),
            driver: SpinLock::__new(None),
        })
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn caps(&self) -> GadgetCaps {
        self.caps
    }

    pub fn ep0(&self) -> &Arc<Ep> {
        &self.ep0
    }

    pub fn eps(&self) -> &[Arc<Ep>] {
        &self.eps
    }

    /// The speed of the link, `Unknown` without one.
    pub fn speed(&self) -> Speed {
        self.status.lock().speed
    }

    pub fn set_speed(&self, speed: Speed) {
        self.status.lock().speed = speed;
    }

    /// Whether it can do high speed (`gadget_is_dualspeed`).
    pub fn is_dualspeed(&self) -> bool {
        self.caps.max_speed >= Speed::High
    }

    /// How far the host has got.
    pub fn state(&self) -> DeviceState {
        self.status.lock().state
    }

    /// `usb_gadget_set_state`.
    pub fn set_state(&self, state: DeviceState) {
        self.status.lock().state = state;
    }

    /// How much current the device may take.
    pub fn milliamperes(&self) -> u32 {
        self.status.lock().milliamperes
    }

    pub fn frame_number(&self) -> Result<u32> {
        self.ops.get_frame()
    }

    pub fn wakeup(&self) -> Result {
        self.ops.wakeup()
    }

    pub fn set_remote_wakeup(&self, set: bool) -> Result {
        self.ops.set_remote_wakeup(set)
    }

    /// `usb_gadget_set_selfpowered` and `usb_gadget_clear_selfpowered`.
    pub fn set_selfpowered(&self, set: bool) -> Result {
        self.ops.set_selfpowered(set)?;
        self.status.lock().selfpowered = set;
        Ok(())
    }

    /// `usb_gadget_vbus_draw`.
    pub fn vbus_draw(&self, milliamperes: u32) -> Result {
        self.ops.vbus_draw(milliamperes)?;
        self.status.lock().milliamperes = milliamperes;
        Ok(())
    }

    pub fn check_config(&self) -> Result {
        self.ops.check_config(self)
    }

    fn connect_locked(&self, connection: &mut Connection) -> Result {
        if connection.connected {
            return Ok(());
        }
        if !connection.deactivated && connection.allow_connect && connection.started {
            self.ops.pullup(true)?;
        }
        // Else only remembered, for when the rest is there.
        connection.connected = true;
        Ok(())
    }

    fn disconnect_locked(&self, connection: &mut Connection) -> Result {
        if !connection.connected {
            return Ok(());
        }
        if !connection.deactivated && connection.started {
            self.ops.pullup(false)?;
            let driver = self.driver.lock().clone();
            connection.connected = false;
            if let (Some(driver), Some(gadget)) = (driver, self.me.upgrade()) {
                driver.disconnect(&gadget);
            }
        }
        connection.connected = false;
        Ok(())
    }

    /// Let the host see the device (`usb_gadget_connect`).
    pub fn connect(&self) -> Result {
        self.connect_locked(&mut self.connection.lock())
    }

    /// Hide the device from the host (`usb_gadget_disconnect`).
    pub fn disconnect(&self) -> Result {
        self.disconnect_locked(&mut self.connection.lock())
    }

    /// Hide the device until [`activate`](Gadget::activate)
    /// (`usb_gadget_deactivate`).
    pub fn deactivate(&self) -> Result {
        let mut connection = self.connection.lock();
        if connection.deactivated {
            return Ok(());
        }
        if connection.connected {
            self.disconnect_locked(&mut connection)?;
            // To be connected again by `activate`.
            connection.connected = true;
        }
        connection.deactivated = true;
        Ok(())
    }

    /// `usb_gadget_activate`.
    pub fn activate(&self) -> Result {
        let mut connection = self.connection.lock();
        if !connection.deactivated {
            return Ok(());
        }
        connection.deactivated = false;
        if connection.connected {
            connection.connected = false;
            self.connect_locked(&mut connection)?;
        }
        Ok(())
    }

    /// Power came to the cable or went (`usb_udc_vbus_handler`).
    pub fn vbus_changed(&self, vbus: bool) -> Result {
        let mut connection = self.connection.lock();
        connection.vbus = vbus;
        self.connect_control_locked(&mut connection)
    }

    fn connect_control_locked(&self, connection: &mut Connection) -> Result {
        if connection.vbus {
            self.connect_locked(connection)
        } else {
            self.disconnect_locked(connection)
        }
    }

    /// The host reset the link (`usb_gadget_udc_reset`).
    pub fn udc_reset(self: &Arc<Self>, driver: &Arc<dyn GadgetDriver>) {
        driver.reset(self);
        self.set_state(DeviceState::Default);
    }

    /// Whether `ep` can be what `desc` asks for
    /// (`usb_gadget_ep_match_desc`).
    pub fn ep_matches(&self, ep: &Ep, desc: &EndpointDescriptor) -> bool {
        let max = desc.maxp();
        let caps = ep.caps;
        if ep.state.lock().claimed
            || desc.dir_in() && !caps.dir_in
            || !desc.dir_in() && !caps.dir_out
            || max > ep.maxpacket_limit
            // "High bandwidth" works only at high speed.
            || !self.is_dualspeed() && desc.maxp_mult() > 1
        {
            return false;
        }
        match desc.xfer_type() {
            // Only endpoint zero does control transfers.
            USB_ENDPOINT_XFER_CONTROL => false,
            USB_ENDPOINT_XFER_ISOC => caps.type_iso && (self.is_dualspeed() || max <= 1023),
            USB_ENDPOINT_XFER_BULK => caps.type_bulk,
            // Bulk endpoints handle interrupt transfers.
            USB_ENDPOINT_XFER_INT => {
                (caps.type_int || caps.type_bulk) && (self.is_dualspeed() || max <= 64)
            }
            _ => false,
        }
    }

    /// Claim an endpoint for `desc`, which gets its address and, at full
    /// speed, the size of a bulk endpoint's packets
    /// (`usb_ep_autoconfig`).
    pub fn ep_autoconfig(&self, desc: &mut EndpointDescriptor) -> Option<Arc<Ep>> {
        let ep = self.eps.iter().find(|ep| self.ep_matches(ep, desc))?;
        if desc.wMaxPacketSize == 0 {
            desc.wMaxPacketSize = ep.maxpacket_limit;
        }
        let digits = ep.name.strip_prefix("ep").unwrap_or("");
        let digits = &digits[..digits
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(digits.len())];
        let number = match digits.parse::<u8>() {
            Ok(number) => number,
            Err(_) => {
                let mut status = self.status.lock();
                let next = if desc.dir_in() {
                    &mut status.in_epnum
                } else {
                    &mut status.out_epnum
                };
                *next += 1;
                if *next > 15 {
                    return None;
                }
                *next
            }
        };
        desc.bEndpointAddress = desc.bEndpointAddress & super::ch9::USB_DIR_IN | number;
        {
            let mut state = ep.state.lock();
            state.address = desc.bEndpointAddress;
            state.desc = None;
            state.claimed = true;
        }
        if desc.xfer_type() == USB_ENDPOINT_XFER_BULK {
            desc.wMaxPacketSize = ep.maxpacket_limit.min(64);
        }
        Some(ep.clone())
    }

    /// Let go of all claimed endpoints (`usb_ep_autoconfig_reset`).
    pub fn ep_autoconfig_reset(&self) {
        for ep in &self.eps {
            ep.state.lock().claimed = false;
        }
        let mut status = self.status.lock();
        status.in_epnum = 0;
        status.out_epnum = 0;
    }
}

struct Waiting {
    driver: Arc<dyn GadgetDriver>,
    /// The controller it wants, if it matters.
    udc_name: Option<String>,
    is_bound: bool,
}

struct Udcs {
    gadgets: Vec<Arc<Gadget>>,
    drivers: Vec<Waiting>,
}

static UDCS: SpinLock<Udcs> = SpinLock::__new(Udcs {
    gadgets: Vec::new(),
    drivers: Vec::new(),
});

/// Held while a driver is bound to a gadget or taken off it, so that
/// neither goes meanwhile (the device's lock in Linux).
static BINDING: Mutex<()> = Mutex::__new(());

/// Bind the driver to the gadget (`gadget_bind_driver`).
fn bind(gadget: &Arc<Gadget>, driver: &Arc<dyn GadgetDriver>) -> Result {
    *gadget.driver.lock() = Some(driver.clone());
    let max = gadget.caps.max_speed;
    gadget.ops.udc_set_speed(match driver.max_speed() {
        Speed::Unknown => max,
        speed => speed.min(max),
    });
    let bound = driver.clone().bind(gadget).and_then(|()| {
        let connected = {
            let mut connection = gadget.connection.lock();
            gadget.ops.udc_start(gadget, driver.clone()).and_then(|()| {
                connection.started = true;
                gadget.ops.udc_async_callbacks(true);
                connection.allow_connect = true;
                let connected = gadget.connect_control_locked(&mut connection);
                if connected.is_err() {
                    connection.allow_connect = false;
                    gadget.ops.udc_async_callbacks(false);
                    gadget.ops.udc_stop();
                    connection.started = false;
                }
                connected
            })
        };
        if connected.is_err() {
            driver.unbind(gadget);
        }
        connected
    });
    if let Err(error) = bound {
        pr_err!(
            "udc {}: failed to start {}: {:?}\n",
            gadget.name,
            driver.function(),
            error
        );
        *gadget.driver.lock() = None;
    }
    bound
}

/// Take the driver off the gadget (`gadget_unbind_driver`).
fn unbind(gadget: &Arc<Gadget>) {
    let Some(driver) = gadget.driver.lock().clone() else {
        return;
    };
    {
        let mut connection = gadget.connection.lock();
        connection.allow_connect = false;
        if gadget.disconnect_locked(&mut connection).is_err() {
            pr_err!("udc {}: does not disconnect\n", gadget.name);
        }
        gadget.ops.udc_async_callbacks(false);
    }
    driver.unbind(gadget);
    {
        let mut connection = gadget.connection.lock();
        gadget.ops.udc_stop();
        connection.started = false;
    }
    *gadget.driver.lock() = None;
}

/// Bind the waiting drivers for which there is a free gadget now. The
/// caller holds [`BINDING`].
fn match_all() {
    // Each driver gets one try; one that fails waits for another event.
    let waiting: Vec<_> = {
        let udcs = UDCS.lock();
        udcs.drivers
            .iter()
            .filter(|waiting| !waiting.is_bound)
            .map(|waiting| (waiting.driver.clone(), waiting.udc_name.clone()))
            .collect()
    };
    for (driver, wanted) in waiting {
        let free = UDCS
            .lock()
            .gadgets
            .iter()
            .find(|gadget| {
                gadget.driver.lock().is_none()
                    && wanted.as_ref().is_none_or(|wanted| *wanted == gadget.name)
            })
            .cloned();
        if let Some(gadget) = free
            && bind(&gadget, &driver).is_ok()
        {
            set_bound(&driver, true);
        }
    }
}

fn set_bound(driver: &Arc<dyn GadgetDriver>, bound: bool) {
    for waiting in &mut UDCS.lock().drivers {
        if Arc::ptr_eq(&waiting.driver, driver) {
            waiting.is_bound = bound;
        }
    }
}

/// The controllers there are.
pub fn gadgets() -> Vec<Arc<Gadget>> {
    UDCS.lock().gadgets.clone()
}

/// A controller that drivers can be bound to; dropping it takes its driver
/// off.
pub struct GadgetRegistration {
    gadget: Arc<Gadget>,
}

impl GadgetRegistration {
    pub fn gadget(&self) -> &Arc<Gadget> {
        &self.gadget
    }
}

/// Add a controller, and bind a driver that waits for one
/// (`usb_add_gadget_udc`).
pub fn add_gadget(gadget: Arc<Gadget>) -> Result<GadgetRegistration> {
    let _binding = BINDING.lock();
    {
        let mut udcs = UDCS.lock();
        if udcs.gadgets.iter().any(|known| known.name == gadget.name) {
            return Err(EBUSY);
        }
        udcs.gadgets.push(gadget.clone());
    }
    if let Err(error) = class::add(&gadget) {
        pr_err!("udc {}: not in sysfs: {:?}\n", gadget.name, error);
    }
    match_all();
    Ok(GadgetRegistration { gadget })
}

impl Drop for GadgetRegistration {
    fn drop(&mut self) {
        let _binding = BINDING.lock();
        let driver = self.gadget.driver.lock().clone();
        class::remove(&self.gadget);
        unbind(&self.gadget);
        UDCS.lock()
            .gadgets
            .retain(|gadget| !Arc::ptr_eq(gadget, &self.gadget));
        if let Some(driver) = driver {
            set_bound(&driver, false);
            // Another controller may be free.
            match_all();
        }
    }
}

/// A driver that is bound to a controller or waits for one; dropping it
/// takes it off.
pub struct DriverRegistration {
    driver: Arc<dyn GadgetDriver>,
}

/// Register a gadget driver, and bind it if a controller is free: the one
/// named `udc_name`, or any (`usb_gadget_register_driver`). If none is, it
/// waits for one, or with `existing_only` it is `EBUSY`, whatever the
/// reason, as on Linux.
pub fn register_driver(
    driver: Arc<dyn GadgetDriver>,
    udc_name: Option<&str>,
    existing_only: bool,
) -> Result<DriverRegistration> {
    let _binding = BINDING.lock();
    UDCS.lock().drivers.push(Waiting {
        driver: driver.clone(),
        udc_name: udc_name.map(String::from),
        is_bound: false,
    });
    match_all();
    let bound = UDCS
        .lock()
        .drivers
        .iter()
        .any(|waiting| Arc::ptr_eq(&waiting.driver, &driver) && waiting.is_bound);
    if !bound {
        pr_info!("{}: couldn't find an available UDC\n", driver.function());
        if existing_only {
            UDCS.lock()
                .drivers
                .retain(|waiting| !Arc::ptr_eq(&waiting.driver, &driver));
            return Err(EBUSY);
        }
    }
    Ok(DriverRegistration { driver })
}

impl Drop for DriverRegistration {
    fn drop(&mut self) {
        let _binding = BINDING.lock();
        let gadget = gadgets().into_iter().find(|gadget| {
            gadget
                .driver
                .lock()
                .as_ref()
                .is_some_and(|driver| Arc::ptr_eq(driver, &self.driver))
        });
        if let Some(gadget) = gadget {
            unbind(&gadget);
        }
        UDCS.lock()
            .drivers
            .retain(|waiting| !Arc::ptr_eq(&waiting.driver, &self.driver));
        // The controller is free for another.
        match_all();
    }
}

mod class;
#[cfg(not(target_os = "none"))]
pub mod fake;

#[cfg(test)]
mod tests;
