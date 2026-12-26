// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Serial ports (UARTs): Kestrel's own, shaped like Linux's serial core,
//! which Linux's Rust crate has no API for yet. [`UartOps`] is
//! `struct uart_ops`, [`UartPort`] is `struct uart_port` with its
//! transmit buffer, [`UartDriver`] is `struct uart_driver`, and
//! [`add_one_port`] is `uart_add_one_port`.
//!
//! The terminal side (the line discipline, `/dev/ttyXXXn`) is
//! `kestrel-linux`'s. It writes into a port's transmit buffer and calls
//! [`UartPort::start_tx`]; the driver takes bytes out with
//! [`UartPort::fifo_out`] and gives received ones to
//! [`UartPort::push_rx`], whose receiver only queues them: Linux defers
//! the flip buffer's push to a worker for the same reason, so that the
//! line discipline's echo never calls back into a driver from its
//! interrupt handler.
//!
//! Unlike Linux's, the core holds no lock across a call into the driver:
//! a driver serialises its operations and its interrupt handler itself.

use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use rust_alloc::collections::VecDeque;
use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use kestrel_core::sync::SpinLock;

use crate::error::{EBUSY, EINVAL, ENODEV, Result};
use crate::sync::WaitQueue;
use crate::time::Delta;

/// The transmit buffer's size, Linux's `UART_XMIT_SIZE`.
pub const UART_XMIT_SIZE: usize = 4096;
/// Writers are woken once fewer than this many bytes wait.
pub const WAKEUP_CHARS: usize = 256;

/// Modem control lines, `TIOCM_*`.
pub const TIOCM_DTR: u32 = 0x002;
pub const TIOCM_RTS: u32 = 0x004;
pub const TIOCM_CTS: u32 = 0x020;
pub const TIOCM_CAR: u32 = 0x040;
pub const TIOCM_RNG: u32 = 0x080;
pub const TIOCM_DSR: u32 = 0x100;
pub const TIOCM_LOOP: u32 = 0x8000;

/// Control flags of `c_cflag`.
pub const CBAUD: u32 = 0o010017;
pub const CSIZE: u32 = 0o60;
pub const CS5: u32 = 0o0;
pub const CS6: u32 = 0o20;
pub const CS7: u32 = 0o40;
pub const CS8: u32 = 0o60;
pub const CSTOPB: u32 = 0o100;
pub const CREAD: u32 = 0o200;
pub const PARENB: u32 = 0o400;
pub const PARODD: u32 = 0o1000;
pub const HUPCL: u32 = 0o2000;
pub const CLOCAL: u32 = 0o4000;
pub const BOTHER: u32 = 0o010000;
pub const CMSPAR: u32 = 0o10000000000;
pub const CRTSCTS: u32 = 0o20000000000;

/// What a driver sees of a terminal's settings, Linux's `struct ktermios`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ktermios {
    pub c_iflag: u32,
    pub c_oflag: u32,
    pub c_cflag: u32,
    pub c_lflag: u32,
    /// The speeds in baud, for `BOTHER`.
    pub c_ispeed: u32,
    pub c_ospeed: u32,
}

impl Default for Ktermios {
    /// What Linux's `uart_register_driver` gives a serial port: its
    /// `tty_std_termios` at 9600 baud, 8 bits, no parity, the receiver
    /// on, no modem control (`CLOCAL`).
    fn default() -> Ktermios {
        Ktermios {
            c_iflag: 0o2400,
            c_oflag: 0o5,
            c_cflag: 0o15 | CS8 | CREAD | HUPCL | CLOCAL,
            c_lflag: 0o105073,
            c_ispeed: 9600,
            c_ospeed: 9600,
        }
    }
}

/// The rates of the `Bnnn` codes, Linux's `baud_table`.
const BAUD_TABLE: [u32; 32] = [
    0, 50, 75, 110, 134, 150, 200, 300, 600, 1200, 1800, 2400, 4800, 9600, 19200, 38400, 57600,
    115200, 230400, 460800, 500000, 576000, 921600, 1000000, 1152000, 1500000, 2000000, 2500000,
    3000000, 3500000, 4000000, 0,
];

/// The output speed `termios` asks for (`tty_termios_baud_rate`).
pub fn tty_termios_baud_rate(termios: &Ktermios) -> u32 {
    let cbaud = termios.c_cflag & CBAUD;
    if cbaud == BOTHER {
        return termios.c_ospeed;
    }
    let index = if cbaud & 0o010000 != 0 {
        (cbaud & !0o010000) as usize + 15
    } else {
        cbaud as usize
    };
    BAUD_TABLE.get(index).copied().unwrap_or(0)
}

/// Bits per character (`tty_get_char_size`).
pub fn tty_get_char_size(cflag: u32) -> u32 {
    match cflag & CSIZE {
        CS5 => 5,
        CS6 => 6,
        CS7 => 7,
        _ => 8,
    }
}

/// The speed a port should run at (`uart_get_baud_rate`): the one asked
/// for if it is within `min..=max`, else 9600 (also for `B0`, which
/// means hang up), else `min`. The settings are changed to say what was
/// chosen.
pub fn uart_get_baud_rate(termios: &mut Ktermios, min: u32, max: u32) -> u32 {
    let asked = tty_termios_baud_rate(termios);
    let baud = if asked != 0 && (min..=max).contains(&asked) {
        asked
    } else if (min..=max).contains(&9600) {
        9600
    } else {
        min
    };
    if baud != asked {
        termios.c_cflag = (termios.c_cflag & !CBAUD) | BOTHER;
        termios.c_ispeed = baud;
        termios.c_ospeed = baud;
    }
    baud
}

/// What a UART driver does, Linux's `struct uart_ops`.
pub trait UartOps: Send + Sync + 'static {
    /// Whether everything written has left the transmitter.
    fn tx_empty(&self, port: &UartPort) -> bool;
    /// Set the modem control outputs (`TIOCM_RTS`, `TIOCM_DTR`,
    /// `TIOCM_LOOP` for internal loopback).
    fn set_mctrl(&self, port: &UartPort, mctrl: u32);
    /// The modem control inputs.
    fn get_mctrl(&self, port: &UartPort) -> u32;
    /// There are bytes in the transmit buffer: send them.
    fn start_tx(&self, port: &UartPort);
    /// Stop sending.
    fn stop_tx(&self, port: &UartPort);
    /// Stop receiving.
    fn stop_rx(&self, port: &UartPort);
    /// The port is opened: set it up and start receiving.
    fn startup(&self, port: &UartPort) -> Result;
    /// The port is closed for the last time.
    fn shutdown(&self, port: &UartPort);
    /// New settings; the driver writes back what it could do.
    fn set_termios(&self, port: &UartPort, termios: &mut Ktermios);
    /// The terminal has room again ([`UartPort::throttled`]); more may be
    /// handed on.
    fn unthrottle(&self, port: &UartPort) {
        let _ = port;
    }
    /// Whether what is in the buffer will be sent: not if the other end is
    /// gone. Closing waits for it only then.
    fn drains(&self) -> bool {
        true
    }
    /// The port's kind, for messages.
    fn port_type(&self) -> &'static str {
        "unknown"
    }
}

/// A family of ports with one name, Linux's `struct uart_driver`: its
/// ports are `<dev_name>0` to `<dev_name><nr - 1>`.
pub struct UartDriver {
    pub driver_name: &'static str,
    pub dev_name: &'static str,
    pub nr: u32,
}

/// Where received bytes go: the terminal's queue.
pub type Receiver = Arc<dyn Fn(&[u8]) + Send + Sync>;

/// Told when the port has room again (or is closed), for waiters its
/// writers' queue does not reach: a terminal's pollers.
pub type RoomNotify = Arc<dyn Fn() + Send + Sync>;

struct PortState {
    xmit: VecDeque<u8>,
    ops: Option<Arc<dyn UartOps>>,
    /// One for each open, the latest last: that one gets the bytes.
    receivers: Vec<Receiver>,
    room_notify: Option<RoomNotify>,
    opens: u32,
    termios: Ktermios,
    mctrl: u32,
}

/// A registered serial port, Linux's `struct uart_port`.
pub struct UartPort {
    driver: &'static UartDriver,
    line: u32,
    /// A number for the port's device node, unique among all ports and
    /// kept for its name.
    minor: u32,
    state: SpinLock<PortState>,
    /// Writers waiting for room, woken by [`UartPort::write_wakeup`].
    room: WaitQueue,
    rx_count: AtomicU32,
    tx_count: AtomicU32,
    /// The terminal has more input than it wants.
    throttled: AtomicBool,
}

/// The registered ports, and every name a port ever had with its minor.
struct Registry {
    ports: Vec<Arc<UartPort>>,
    minors: Vec<(&'static str, u32)>,
}

static REGISTRY: SpinLock<Registry> = SpinLock::new(Registry {
    ports: Vec::new(),
    minors: Vec::new(),
});

impl UartPort {
    /// The port's number within its driver (`line`).
    pub fn line(&self) -> u32 {
        self.line
    }

    /// The port's name, such as `ttyMSM0`.
    pub fn name(&self) -> rust_alloc::string::String {
        rust_alloc::format!("{}{}", self.driver.dev_name, self.line)
    }

    /// The number of its device node.
    pub fn minor(&self) -> u32 {
        self.minor
    }

    fn ops(&self) -> Option<Arc<dyn UartOps>> {
        self.state.lock().ops.clone()
    }

    /// Take up to `buffer.len()` bytes to send (`uart_fifo_out`).
    pub fn fifo_out(&self, buffer: &mut [u8]) -> usize {
        let mut state = self.state.lock();
        let count = buffer.len().min(state.xmit.len());
        for (slot, byte) in buffer.iter_mut().zip(state.xmit.drain(..count)) {
            *slot = byte;
        }
        self.tx_count.fetch_add(count as u32, Ordering::Relaxed);
        count
    }

    /// How many bytes wait to be sent.
    pub fn fifo_len(&self) -> usize {
        self.state.lock().xmit.len()
    }

    /// Wake writers waiting for room (`uart_write_wakeup`), and tell the
    /// [`RoomNotify`] (Linux's `tty_wakeup` reaching the tty's pollers).
    pub fn write_wakeup(&self) {
        self.room.wake_all();
        let notify = self.state.lock().room_notify.clone();
        if let Some(notify) = notify {
            notify();
        }
    }

    /// Whether the terminal asked for a pause. A driver that can make its
    /// sender wait holds back what it has until
    /// [`UartOps::unthrottle`]; others need not look.
    pub fn throttled(&self) -> bool {
        self.throttled.load(Ordering::Acquire)
    }

    /// Ask for a pause, or end it: Linux's `tty_throttle` and
    /// `tty_unthrottle`.
    pub fn set_throttled(&self, throttled: bool) {
        let before = self.throttled.swap(throttled, Ordering::AcqRel);
        if before
            && !throttled
            && let Some(ops) = self.ops()
        {
            ops.unthrottle(self);
        }
    }

    /// Whether this is port `line` of `driver`.
    pub fn is_of(&self, driver: &'static UartDriver, line: u32) -> bool {
        core::ptr::eq(self.driver, driver) && self.line == line
    }

    /// Before the last close: wait until everything is sent, `timeout`
    /// passes or `give_up` says so (`tty_wait_until_sent`). Returns at once
    /// while others have the port open.
    pub fn wait_until_sent(&self, timeout: Delta, mut give_up: impl FnMut() -> bool) {
        // Not all drivers say when the last byte is out: look often.
        const STEP_MS: i64 = 10;
        for _ in 0..timeout.as_millis() / STEP_MS {
            let done = self.state.lock().opens != 1
                || self.tx_empty()
                || !self.ops().is_some_and(|ops| ops.drains())
                || give_up();
            if done {
                return;
            }
            let _ = self
                .room
                .wait_until_timeout(Delta::from_millis(STEP_MS), || {
                    self.tx_empty().then_some(())
                });
        }
    }

    /// Whom to tell when there is room, while the port is open; the last
    /// close forgets it.
    pub fn set_room_notify(&self, notify: Option<RoomNotify>) {
        self.state.lock().room_notify = notify;
    }

    /// Bytes received (Linux's `tty_insert_flip_string` and
    /// `tty_flip_buffer_push`): given to the receiver, if the port is
    /// open, else dropped.
    pub fn push_rx(&self, bytes: &[u8]) {
        let receiver = self.state.lock().receivers.last().cloned();
        if let Some(receiver) = receiver {
            self.rx_count
                .fetch_add(bytes.len() as u32, Ordering::Relaxed);
            receiver(bytes);
        }
    }

    /// How many bytes were received and sent.
    pub fn counts(&self) -> (u32, u32) {
        (
            self.rx_count.load(Ordering::Relaxed),
            self.tx_count.load(Ordering::Relaxed),
        )
    }

    /// Open the port: set up and started the first time, with the current
    /// settings and the modem lines raised (`uart_startup`). Received
    /// bytes go to `receiver`, until it is closed or somebody else opens
    /// the port.
    pub fn open(&self, receiver: Receiver) -> Result {
        let ops = self.ops().ok_or(ENODEV)?;
        let first = {
            let mut state = self.state.lock();
            state.receivers.push(receiver);
            state.opens += 1;
            state.opens == 1
        };
        if first {
            if let Err(error) = ops.startup(self) {
                let mut state = self.state.lock();
                state.opens -= 1;
                state.receivers.pop();
                return Err(error);
            }
            let mut termios = self.state.lock().termios;
            ops.set_termios(self, &mut termios);
            let mctrl = {
                let mut state = self.state.lock();
                state.termios = termios;
                state.mctrl |= TIOCM_DTR | TIOCM_RTS;
                state.mctrl
            };
            ops.set_mctrl(self, mctrl);
        }
        Ok(())
    }

    /// Close the port once; the last close shuts it down
    /// (`uart_shutdown`) and drops what was not sent. After another one the
    /// bytes go to who had them before the latest open: the console gets
    /// its input back from a program.
    pub fn close(&self) {
        let last = {
            let mut state = self.state.lock();
            state.opens = state.opens.saturating_sub(1);
            state.receivers.pop();
            if state.opens == 0 {
                state.receivers.clear();
                state.xmit.clear();
            }
            state.opens == 0
        };
        if last && let Some(ops) = self.ops() {
            ops.shutdown(self);
        }
        self.write_wakeup();
        if last {
            self.throttled.store(false, Ordering::Release);
            self.state.lock().room_notify = None;
        } else {
            // A pause that the one who left asked for.
            self.set_throttled(false);
        }
    }

    /// Queue as much of `data` as fits and start sending; how much was
    /// taken (`uart_write`). `ENODEV` once the port is gone.
    pub fn write(&self, data: &[u8]) -> Result<usize> {
        let ops = self.ops().ok_or(ENODEV)?;
        let taken = {
            let mut state = self.state.lock();
            let room = UART_XMIT_SIZE - state.xmit.len();
            let taken = room.min(data.len());
            state.xmit.extend(&data[..taken]);
            taken
        };
        if taken > 0 {
            ops.start_tx(self);
        }
        Ok(taken)
    }

    /// Wait on the port's writers' queue until `condition` gives a value.
    pub fn wait_for_room<R>(&self, condition: impl FnMut() -> Option<R>) -> R {
        self.room.wait_until(condition)
    }

    /// Whether there is room to write, or the port is gone.
    pub fn writable(&self) -> bool {
        let state = self.state.lock();
        state.ops.is_none() || state.xmit.len() < UART_XMIT_SIZE
    }

    /// The current settings.
    pub fn termios(&self) -> Ktermios {
        self.state.lock().termios
    }

    /// Change the settings (`uart_set_termios`); what the driver could
    /// do is kept and returned.
    pub fn set_termios(&self, mut termios: Ktermios) -> Result<Ktermios> {
        let ops = self.ops().ok_or(ENODEV)?;
        ops.set_termios(self, &mut termios);
        self.state.lock().termios = termios;
        Ok(termios)
    }

    /// The modem lines: the outputs as set, the inputs as read
    /// (`TIOCMGET`).
    pub fn tiocmget(&self) -> Result<u32> {
        let ops = self.ops().ok_or(ENODEV)?;
        let outputs = self.state.lock().mctrl;
        Ok(outputs | ops.get_mctrl(self))
    }

    /// Set and clear modem outputs (`TIOCMSET`, `TIOCMBIS`, `TIOCMBIC`).
    pub fn tiocmset(&self, set: u32, clear: u32) -> Result {
        let ops = self.ops().ok_or(ENODEV)?;
        let mctrl = {
            let mut state = self.state.lock();
            state.mctrl = (state.mctrl & !clear) | set;
            state.mctrl
        };
        ops.set_mctrl(self, mctrl);
        Ok(())
    }

    /// Whether everything was sent.
    pub fn tx_empty(&self) -> bool {
        self.fifo_len() == 0 && self.ops().is_none_or(|ops| ops.tx_empty(self))
    }
}

/// A port while it is registered; dropping it removes the port
/// (`uart_remove_one_port`): it is shut down if open, and its users get
/// `ENODEV` from then on.
pub struct PortRegistration {
    port: Arc<UartPort>,
}

impl PortRegistration {
    /// The port.
    pub fn port(&self) -> &Arc<UartPort> {
        &self.port
    }
}

impl Drop for PortRegistration {
    fn drop(&mut self) {
        REGISTRY
            .lock()
            .ports
            .retain(|port| !Arc::ptr_eq(port, &self.port));
        let (ops, open) = {
            let mut state = self.port.state.lock();
            state.receivers.clear();
            state.xmit.clear();
            (state.ops.take(), state.opens > 0)
        };
        if open && let Some(ops) = ops {
            ops.shutdown(&self.port);
        }
        self.port.room.wake_all();
    }
}

/// Add port `line` of `driver`, driven by `ops` (`uart_add_one_port`).
/// `EINVAL` for a line beyond the driver's, `EBUSY` for one taken.
pub fn add_one_port(
    driver: &'static UartDriver,
    line: u32,
    ops: Arc<dyn UartOps>,
) -> Result<PortRegistration> {
    if line >= driver.nr {
        return Err(EINVAL);
    }
    let mut registry = REGISTRY.lock();
    if registry
        .ports
        .iter()
        .any(|port| core::ptr::eq(port.driver, driver) && port.line == line)
    {
        return Err(EBUSY);
    }
    let name = rust_alloc::format!("{}{}", driver.dev_name, line);
    let minor = match registry.minors.iter().find(|(known, _)| *known == name) {
        Some(&(_, minor)) => minor,
        None => {
            let minor = registry.minors.len() as u32;
            registry
                .minors
                .push((rust_alloc::string::String::leak(name), minor));
            minor
        }
    };
    let port = Arc::new(UartPort {
        driver,
        line,
        minor,
        state: SpinLock::new(PortState {
            xmit: VecDeque::new(),
            ops: Some(ops),
            receivers: Vec::new(),
            room_notify: None,
            opens: 0,
            termios: Ktermios::default(),
            mctrl: 0,
        }),
        room: WaitQueue::new(),
        rx_count: AtomicU32::new(0),
        tx_count: AtomicU32::new(0),
        throttled: AtomicBool::new(false),
    });
    registry.ports.push(port.clone());
    Ok(PortRegistration { port })
}

/// The registered ports.
pub fn ports() -> Vec<Arc<UartPort>> {
    REGISTRY.lock().ports.clone()
}

/// The registered port with device node number `minor`.
pub fn get(minor: u32) -> Option<Arc<UartPort>> {
    REGISTRY
        .lock()
        .ports
        .iter()
        .find(|port| port.minor == minor)
        .cloned()
}

#[cfg(test)]
mod tests;
