// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2003 Al Borchers (alborchers@steinerpoint.com)
// Copyright (C) 2008 David Brownell
// Copyright (C) 2008 by Nokia Corporation

// Translated in part from Linux 7.3.5's
// drivers/usb/gadget/function/u_serial.c, which is GPL-2.0+.

//! A serial port at the other end of a USB cable: `/dev/ttyGS0` and up.
//!
//! A [`Line`] is a port of `kernel::serial`, so programs use it through a
//! terminal like any serial port. A USB function connects it to a pair of
//! bulk endpoints while the host has the function configured
//! ([`Line::connect`], [`Line::disconnect`]). Data flows while a program
//! has the port open: up to 16 packets are on their way in each direction.
//! When the terminal has enough unread input the port stops asking for
//! packets, and the host waits.
//!
//! Linux's console on such a port (`CONFIG_U_SERIAL_CONSOLE`) is not here:
//! the kernel image can put its console on any port of `kernel::serial`.
//! The line settings mean nothing on this port.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

use kernel::error::{EBUSY, ENODEV, ESHUTDOWN, Result};
use kernel::prelude::*;
use kernel::serial::{
    Ktermios, PortRegistration, TIOCM_CAR, TIOCM_CTS, TIOCM_DSR, UartDriver, UartOps, UartPort,
    add_one_port,
};
use kernel::sync::SpinLock;
use kernel::usb::gadget::{Complete, Ep, Gadget, Request};

/// How many packets are on their way at most, in each direction
/// (`QUEUE_SIZE`).
const QUEUE_SIZE: usize = 16;
/// `MAX_U_SERIAL_PORTS`.
const MAX_U_SERIAL_PORTS: u32 = 8;

static DRIVER: UartDriver = UartDriver {
    driver_name: "g_serial",
    dev_name: "ttyGS",
    nr: MAX_U_SERIAL_PORTS,
};

/// What the USB function does when the port's state changes, the callbacks
/// of Linux's `struct gserial`.
pub trait Protocol: Send + Sync {
    /// A program opened the port: tell the host that someone is there.
    fn connect(&self) {}
    /// Nobody has the port open.
    fn disconnect(&self) {}
}

/// A function's endpoints, Linux's `struct gserial`.
pub struct Gserial {
    pub gadget: Arc<Gadget>,
    pub ep_in: Arc<Ep>,
    pub ep_out: Arc<Ep>,
    pub protocol: Arc<dyn Protocol>,
}

/// Requests of one direction.
#[derive(Default)]
struct Pool {
    // Boxed as `Ep::queue` takes and completion returns them.
    #[allow(clippy::vec_box)]
    idle: Vec<Box<Request>>,
    /// How many the endpoint has.
    started: usize,
    /// Someone is handing requests on; another one leaves it to them. This
    /// keeps the packets in order while the lock is not held.
    busy: bool,
}

#[derive(Default)]
struct State {
    /// The function, while the host has it configured.
    usb: Option<Arc<Gserial>>,
    open: bool,
    read: Pool,
    write: Pool,
    /// Received and not yet taken by the terminal.
    received: VecDeque<Box<Request>>,
    suspended: bool,
    /// Opened, or connected, while suspended.
    start_delayed: bool,
}

impl State {
    /// Whether the port is still connected as it was with `usb`. The
    /// requests of another connection are of no use to this one.
    fn has(&self, usb: &Arc<Gserial>) -> bool {
        self.usb.as_ref().is_some_and(|now| Arc::ptr_eq(now, usb))
    }
}

struct Port {
    number: u32,
    state: SpinLock<State>,
    me: Weak<Port>,
}

/// A serial port for a USB function.
pub struct Line {
    port: Arc<Port>,
    registration: PortRegistration,
}

/// Make the first port that is free (`gserial_alloc_line`).
pub fn alloc_line() -> Result<Line> {
    for number in 0..MAX_U_SERIAL_PORTS {
        let port = Arc::new_cyclic(|me| Port {
            number,
            state: SpinLock::__new(State::default()),
            me: me.clone(),
        });
        match add_one_port(&DRIVER, number, Arc::new(Tty(port.clone()))) {
            Ok(registration) => return Ok(Line { port, registration }),
            Err(error) if error == EBUSY => {}
            Err(error) => return Err(error),
        }
    }
    Err(EBUSY)
}

impl Line {
    /// The number in the port's name.
    pub fn number(&self) -> u32 {
        self.port.number
    }

    /// The port as terminals see it.
    pub fn uart(&self) -> &Arc<UartPort> {
        self.registration.port()
    }

    /// The host configured the function: turn its endpoints on and let data
    /// flow if the port is open (`gserial_connect`).
    pub fn connect(&self, usb: Gserial) -> Result {
        let port = &self.port;
        if port.state.lock().usb.is_some() {
            pr_err!("serial line {} is in use.\n", port.number);
            return Err(EBUSY);
        }
        usb.ep_in.enable()?;
        if let Err(error) = usb.ep_out.enable() {
            let _ = usb.ep_in.disable();
            return Err(error);
        }
        let usb = Arc::new(usb);
        let open = {
            let mut state = port.state.lock();
            state.usb = Some(usb.clone());
            state.open
        };
        if open {
            port.start_io(self.uart());
            usb.protocol.connect();
        } else {
            usb.protocol.disconnect();
        }
        Ok(())
    }

    /// The host is gone or chose something else: turn the endpoints off
    /// (`gserial_disconnect`).
    pub fn disconnect(&self) {
        let usb = {
            let mut state = self.port.state.lock();
            state.suspended = false;
            state.usb.take()
        };
        let Some(usb) = usb else { return };
        // All requests come back before these return, and are dropped.
        let _ = usb.ep_out.disable();
        let _ = usb.ep_in.disable();
        {
            let mut state = self.port.state.lock();
            // Unless the next connection is there already.
            if state.usb.is_none() {
                let state = &mut *state;
                for pool in [&mut state.read, &mut state.write] {
                    pool.idle.clear();
                    pool.started = 0;
                }
                state.received.clear();
            }
        }
        // Who waits for the port to drain waits in vain.
        self.uart().write_wakeup();
    }

    /// The host sleeps (`gserial_suspend`).
    pub fn suspend(&self) {
        let busy = {
            let state = self.port.state.lock();
            match &state.usb {
                Some(usb) if state.write.started > 0 => Some(usb.gadget.clone()),
                Some(_) => None,
                None => return,
            }
        };
        // It is not to sleep with data on its way.
        if busy.is_some_and(|gadget| gadget.wakeup().is_ok()) {
            return;
        }
        let mut state = self.port.state.lock();
        state.suspended = true;
        state.start_delayed = true;
    }

    /// The host woke up (`gserial_resume`).
    pub fn resume(&self) {
        let usb = {
            let mut state = self.port.state.lock();
            state.suspended = false;
            let delayed = core::mem::take(&mut state.start_delayed);
            state.usb.clone().filter(|_| delayed && state.open)
        };
        if let Some(usb) = usb {
            self.port.start_io(self.uart());
            usb.protocol.connect();
        }
    }
}

impl Drop for Line {
    fn drop(&mut self) {
        self.disconnect();
    }
}

impl Port {
    /// What brings the requests back to `then`, unless the port or the
    /// connection they were made for is gone.
    fn completion(&self, usb: &Arc<Gserial>, then: fn(&Port, Box<Request>)) -> Complete {
        let (port, usb) = (self.me.clone(), Arc::downgrade(usb));
        Arc::new(move |_ep, request| {
            let Some(port) = port.upgrade() else { return };
            let same = {
                let state = port.state.lock();
                state
                    .usb
                    .as_ref()
                    .is_some_and(|now| Arc::downgrade(now).ptr_eq(&usb))
            };
            if same {
                then(&port, request);
            }
        })
    }

    /// Make the requests and start both directions (`gs_start_io`). Fewer
    /// requests than wanted only make it slower.
    fn start_io(&self, uart: &UartPort) {
        let Some(usb) = self.state.lock().usb.clone() else {
            return;
        };
        let make = |ep: &Arc<Ep>, have: usize, then| {
            let complete = self.completion(&usb, then);
            let mut requests = Vec::new();
            while have + requests.len() < QUEUE_SIZE {
                match ep.alloc_request(usize::from(ep.maxpacket()), complete.clone()) {
                    Ok(request) => requests.push(request),
                    Err(_) => break,
                }
            }
            requests
        };
        let (reads, writes) = {
            let state = self.state.lock();
            (
                state.read.idle.len() + state.read.started + state.received.len(),
                state.write.idle.len() + state.write.started,
            )
        };
        let mut reads = make(&usb.ep_out, reads, Port::read_complete);
        let mut writes = make(&usb.ep_in, writes, Port::write_complete);
        {
            let mut state = self.state.lock();
            // Not the requests of another connection.
            if state.has(&usb) {
                state.read.idle.append(&mut reads);
                state.write.idle.append(&mut writes);
            }
        }
        self.start_rx();
        self.start_tx(uart);
        uart.write_wakeup();
    }

    /// Send what is in the port's buffer (`gs_start_tx`).
    fn start_tx(&self, uart: &UartPort) {
        let mut sent = false;
        loop {
            let (usb, request) = {
                let mut state = self.state.lock();
                if state.write.busy || state.suspended {
                    break;
                }
                let Some(usb) = state.usb.clone() else { break };
                let Some(mut request) = state.write.idle.pop() else {
                    break;
                };
                let length = uart.fifo_out(request.buf_mut());
                if length == 0 {
                    state.write.idle.push(request);
                    break;
                }
                request.length = length;
                request.zero = uart.fifo_len() == 0;
                state.write.started += 1;
                state.write.busy = true;
                (usb, request)
            };
            sent = true;
            let result = usb.ep_in.queue(request);
            let mut state = self.state.lock();
            state.write.busy = false;
            if let Err(failed) = result {
                // Its data is lost, as in Linux; the endpoint is going.
                if state.has(&usb) {
                    state.write.started = state.write.started.saturating_sub(1);
                    state.write.idle.push(failed.request);
                }
                break;
            }
        }
        if sent {
            uart.write_wakeup();
        }
    }

    /// Ask the host for more (`gs_start_rx`).
    fn start_rx(&self) {
        loop {
            let (usb, request) = {
                let mut state = self.state.lock();
                if !state.open || state.suspended {
                    break;
                }
                let Some(usb) = state.usb.clone() else { break };
                let Some(mut request) = state.read.idle.pop() else {
                    break;
                };
                request.length = request.buf().len();
                state.read.started += 1;
                (usb, request)
            };
            if let Err(failed) = usb.ep_out.queue(request) {
                let mut state = self.state.lock();
                if state.has(&usb) {
                    state.read.started = state.read.started.saturating_sub(1);
                    state.read.idle.push(failed.request);
                }
                break;
            }
        }
    }

    /// Hand what was received to the terminal until it has enough, then
    /// ask for more (`gs_rx_push`).
    fn push_rx(&self, uart: &UartPort) {
        loop {
            let (usb, request) = {
                let mut state = self.state.lock();
                if state.read.busy || uart.throttled() {
                    break;
                }
                let Some(usb) = state.usb.clone() else { break };
                let Some(request) = state.received.pop_front() else {
                    break;
                };
                state.read.busy = true;
                (usb, request)
            };
            if request.actual > 0 {
                uart.push_rx(request.received());
            }
            let mut state = self.state.lock();
            state.read.busy = false;
            if state.has(&usb) {
                state.read.idle.push(request);
            }
        }
        self.start_rx();
    }

    /// `gs_read_complete`.
    fn read_complete(&self, request: Box<Request>) {
        match request.status {
            Err(error) if error == ESHUTDOWN => return,
            Err(error) => pr_warn!("ttyGS{}: unexpected RX status {:?}\n", self.number, error),
            Ok(()) => {}
        }
        {
            let mut state = self.state.lock();
            state.read.started = state.read.started.saturating_sub(1);
            state.received.push_back(request);
        }
        if let Some(uart) = self.uart() {
            self.push_rx(&uart);
        }
    }

    /// `gs_write_complete`.
    fn write_complete(&self, request: Box<Request>) {
        let status = request.status;
        {
            let mut state = self.state.lock();
            state.write.started = state.write.started.saturating_sub(1);
            state.write.idle.push(request);
        }
        match status {
            Err(error) if error == ESHUTDOWN => return,
            Err(error) => pr_warn!("ttyGS{}: unexpected TX status {:?}\n", self.number, error),
            Ok(()) => {}
        }
        if let Some(uart) = self.uart() {
            self.start_tx(&uart);
            // The last packet may be what somebody waits for.
            uart.write_wakeup();
        }
    }

    fn uart(&self) -> Option<Arc<UartPort>> {
        kernel::serial::ports()
            .into_iter()
            .find(|port| port.is_of(&DRIVER, self.number))
    }
}

/// The port's driver, for the serial core (`gs_tty_ops`).
struct Tty(Arc<Port>);

impl UartOps for Tty {
    fn tx_empty(&self, _port: &UartPort) -> bool {
        let state = self.0.state.lock();
        // Without a host nothing is sent any more.
        state.usb.is_none() || state.write.started == 0
    }

    /// `gs_close` waits only while the host is there.
    fn drains(&self) -> bool {
        let state = self.0.state.lock();
        state.usb.is_some() && !state.suspended
    }

    fn set_mctrl(&self, _port: &UartPort, _mctrl: u32) {}

    /// The host's end counts as there while the function is configured.
    fn get_mctrl(&self, _port: &UartPort) -> u32 {
        match self.0.state.lock().usb {
            Some(_) => TIOCM_CAR | TIOCM_DSR | TIOCM_CTS,
            None => 0,
        }
    }

    fn start_tx(&self, port: &UartPort) {
        let sleeping = {
            let state = self.0.state.lock();
            state.usb.clone().filter(|_| state.suspended)
        };
        if let Some(usb) = sleeping {
            // It goes out when the host is awake (`resume`).
            let _ = usb.gadget.wakeup();
            return;
        }
        self.0.start_tx(port);
    }

    fn stop_tx(&self, _port: &UartPort) {}

    fn stop_rx(&self, _port: &UartPort) {}

    /// `gs_open`.
    fn startup(&self, port: &UartPort) -> Result {
        let usb = {
            let mut state = self.0.state.lock();
            state.open = true;
            if state.suspended {
                state.start_delayed = true;
            }
            state.usb.clone().filter(|_| !state.suspended)
        };
        if let Some(usb) = usb {
            self.0.start_io(port);
            usb.protocol.connect();
        }
        Ok(())
    }

    /// `gs_close`.
    fn shutdown(&self, _port: &UartPort) {
        let usb = {
            let mut state = self.0.state.lock();
            state.open = false;
            state.start_delayed = false;
            state.usb.clone().filter(|_| !state.suspended)
        };
        if let Some(usb) = usb {
            usb.protocol.disconnect();
        }
    }

    fn set_termios(&self, _port: &UartPort, _termios: &mut Ktermios) {}

    /// `gs_unthrottle`.
    fn unthrottle(&self, port: &UartPort) {
        self.0.push_rx(port);
    }

    fn port_type(&self) -> &'static str {
        "g_serial"
    }
}

/// The port numbered `number`, if a function has it.
pub fn port(number: u32) -> Result<Arc<UartPort>> {
    kernel::serial::ports()
        .into_iter()
        .find(|port| port.is_of(&DRIVER, number))
        .ok_or(ENODEV)
}
