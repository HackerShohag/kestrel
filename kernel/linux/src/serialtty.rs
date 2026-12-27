// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Serial ports as terminals: `/dev/ttyMSM0` and the like, one per port
//! of `kernel::serial`, through the line discipline as the console is.
//!
//! Each port name keeps one terminal for good, so that a port that goes
//! and comes back (its driver unbound and bound again) is the same
//! terminal. Received bytes are queued by the port's receiver and handed
//! to the line discipline by a task of the terminal's own; the echo goes
//! back out of the port without waiting, and is dropped if the port's
//! buffer is full. Output gets `ONLCR` (a newline becomes carriage return
//! and newline) when the settings ask for it.
//!
//! The major is 253: Linux gives most serial drivers a dynamic major,
//! counted down from 254 (`/dev/rtcN` has 254 here); the minor is the
//! port's number among all ports.

use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::serial::{Ktermios, UartPort};
use kestrel_core::sync::SpinLock;
use kestrel_sync::WaitQueue;
use kestrel_vfs::{Errno, Metadata, Result};

use crate::console::{Terminal, TerminalDevice};
use crate::file::{File, Readiness};
use crate::tty::{ONLCR, OPOST, Termios};

/// The device major of serial terminals.
pub const TTY_MAJOR: u32 = 253;

/// With more unread input than this the port is asked to pause
/// (`N_TTY_BUF_SIZE` less `TTY_THRESHOLD_THROTTLE`), and with no more than
/// that threshold to go on.
const THROTTLE_ABOVE: usize = 4096 - 128;
const UNTHROTTLE_BELOW: usize = 128;

/// How long closing waits for the output to be sent (Linux's
/// `closing_wait`).
const CLOSING_WAIT: kernel::time::Delta = kernel::time::Delta::from_secs(30);

/// What a terminal keeps of its port.
struct Device {
    port: SpinLock<Option<Arc<UartPort>>>,
    /// Received bytes, waiting for the terminal's task.
    received: SpinLock<VecDeque<u8>>,
    arrived: WaitQueue,
    /// The settings' output flags, for `ONLCR`.
    output_flags: core::sync::atomic::AtomicU32,
}

impl Device {
    fn port(&self) -> Option<Arc<UartPort>> {
        self.port.lock().clone()
    }

    /// `data` as it goes out: with `ONLCR`, each newline after a
    /// carriage return.
    fn post_process(&self, data: &[u8]) -> Vec<u8> {
        let flags = self
            .output_flags
            .load(core::sync::atomic::Ordering::Acquire);
        if flags & OPOST == 0 || flags & ONLCR == 0 {
            return data.to_vec();
        }
        let mut out = Vec::with_capacity(data.len() + data.len() / 8);
        for &byte in data {
            if byte == b'\n' {
                out.push(b'\r');
            }
            out.push(byte);
        }
        out
    }
}

impl Device {
    /// How much input waits for readers.
    fn unread(&self, terminal: &Terminal) -> usize {
        self.received.lock().len() + terminal.pending()
    }

    /// Input came: make the port pause if there is enough.
    fn hold_back(&self, terminal: &Terminal) {
        if self.unread(terminal) > THROTTLE_ABOVE
            && let Some(port) = self.port()
        {
            port.set_throttled(true);
            // It may all have been read just before.
            self.go_on(terminal);
        }
    }

    /// Input was read: let the port go on if there is room.
    fn go_on(&self, terminal: &Terminal) {
        if let Some(port) = self.port()
            && port.throttled()
            && self.unread(terminal) <= UNTHROTTLE_BELOW
        {
            port.set_throttled(false);
        }
    }
}

impl TerminalDevice for Device {
    fn echo(&self, bytes: &[u8]) {
        if let Some(port) = self.port() {
            let _ = port.write(&self.post_process(bytes));
        }
    }

    fn set_termios(&self, termios: &Termios) {
        self.output_flags
            .store(termios.output, core::sync::atomic::Ordering::Release);
        if let Some(port) = self.port() {
            let _ = port.set_termios(ktermios(termios));
        }
    }
}

/// The line discipline's settings as a driver sees them.
fn ktermios(termios: &Termios) -> Ktermios {
    Ktermios {
        c_iflag: termios.input,
        c_oflag: termios.output,
        c_cflag: termios.control,
        c_lflag: termios.local,
        c_ispeed: 0,
        c_ospeed: 0,
    }
}

/// A serial terminal: its port's name and number, and the terminal.
struct SerialTty {
    minor: u32,
    name: String,
    device: Arc<Device>,
    terminal: &'static Terminal,
}

static TTYS: SpinLock<Vec<&'static SerialTty>> = SpinLock::new(Vec::new());

/// The terminal of the port numbered `minor`, made the first time.
fn tty_for(port: &Arc<UartPort>) -> &'static SerialTty {
    let minor = port.minor();
    let mut ttys = TTYS.lock();
    if let Some(tty) = ttys.iter().find(|tty| tty.minor == minor) {
        return tty;
    }
    let settings = port.termios();
    let termios = Termios {
        input: settings.c_iflag,
        output: settings.c_oflag,
        control: settings.c_cflag,
        local: settings.c_lflag,
        ..Termios::default()
    };
    let device = Arc::new(Device {
        port: SpinLock::new(None),
        received: SpinLock::new(VecDeque::new()),
        arrived: WaitQueue::new(),
        output_flags: core::sync::atomic::AtomicU32::new(termios.output),
    });
    let terminal: &'static Terminal = alloc::boxed::Box::leak(alloc::boxed::Box::new(
        Terminal::new(device.clone(), termios),
    ));
    let tty: &'static SerialTty = alloc::boxed::Box::leak(alloc::boxed::Box::new(SerialTty {
        minor,
        name: port.name(),
        device: device.clone(),
        terminal,
    }));
    // Received bytes reach the line discipline from here, never from the
    // driver's interrupt handler.
    kestrel_sched::spawn("serial tty", move || {
        loop {
            let bytes: Vec<u8> = device.arrived.wait_until(|| {
                let mut received = device.received.lock();
                (!received.is_empty()).then(|| received.drain(..).collect())
            });
            terminal.type_bytes(&bytes);
            // An unfinished line, or one that was thrown away, does not
            // count: nobody could read it to make room.
            device.go_on(terminal);
        }
    });
    ttys.push(tty);
    tty
}

/// An open serial terminal.
pub struct SerialFile {
    tty: &'static SerialTty,
    port: Arc<UartPort>,
}

/// Open the serial terminal numbered `minor`.
pub fn open(minor: u32) -> Result<Arc<dyn File>> {
    let port = kernel::serial::get(minor).ok_or(Errno::ENXIO)?;
    let tty = tty_for(&port);
    *tty.device.port.lock() = Some(port.clone());
    let (device, terminal) = (tty.device.clone(), tty.terminal);
    port.open(Arc::new(move |bytes: &[u8]| {
        device.received.lock().extend(bytes);
        device.arrived.wake_all();
        device.hold_back(terminal);
    }))
    .map_err(|error| Errno((-error.to_errno()) as u16))?;
    // Room to write wakes pollers too, not only blocked writers.
    let key = terminal.key();
    port.set_room_notify(Some(Arc::new(move || crate::poll::notify_on(key))));
    Ok(Arc::new(SerialFile { tty, port }))
}

/// The modem-control `ioctl`s.
pub const TIOCMGET: u32 = 0x5415;
pub const TIOCMBIS: u32 = 0x5416;
pub const TIOCMBIC: u32 = 0x5417;
pub const TIOCMSET: u32 = 0x5418;
/// The lines a program may change (`tty_tiocmset`): DTR, RTS, OUT1,
/// OUT2 and loopback.
const TIOCM_CHANGEABLE: u32 = 0x002 | 0x004 | 0x2000 | 0x4000 | 0x8000;

/// The lines to set and to clear for a modem-control `request` with
/// `value` (`tty_tiocmset`); `None` for another request.
pub fn tiocm_change(request: u32, value: u32) -> Option<(u32, u32)> {
    let (set, clear) = match request {
        TIOCMSET => (value, !value),
        TIOCMBIS => (value, 0),
        TIOCMBIC => (0, value),
        _ => return None,
    };
    Some((set & TIOCM_CHANGEABLE, clear & TIOCM_CHANGEABLE))
}

impl SerialFile {
    /// `TIOCMGET`: the modem lines, the outputs as set and the inputs as
    /// read (`uart_tiocmget`).
    pub fn tiocmget(&self) -> Result<u32> {
        self.port.tiocmget().map_err(|_| Errno::EIO)
    }

    /// `TIOCMSET`, `TIOCMBIS` or `TIOCMBIC` with `value`
    /// (`uart_tiocmset`).
    pub fn tiocmset(&self, request: u32, value: u32) -> Result<()> {
        let (set, clear) = tiocm_change(request, value).ok_or(Errno::ENOTTY)?;
        self.port.tiocmset(set, clear).map_err(|_| Errno::EIO)
    }
}

impl Drop for SerialFile {
    fn drop(&mut self) {
        self.port
            .wait_until_sent(CLOSING_WAIT, crate::family::interrupted);
        self.port.close();
    }
}

impl File for SerialFile {
    fn read(&self, buffer: &mut [u8]) -> Result<usize> {
        let count = self.tty.terminal.read(buffer)?;
        self.tty.device.go_on(self.tty.terminal);
        Ok(count)
    }

    fn try_read(&self, buffer: &mut [u8]) -> Result<usize> {
        let count = self.tty.terminal.try_read(buffer).ok_or(Errno::EAGAIN)?;
        self.tty.device.go_on(self.tty.terminal);
        Ok(count)
    }

    /// Wait for room as needed; a signal ends the wait with what was
    /// written, or `EINTR` if nothing was.
    fn write(&self, data: &[u8]) -> Result<usize> {
        let out = self.tty.device.post_process(data);
        let mut sent = 0;
        while sent < out.len() {
            let taken = self.port.write(&out[sent..]).map_err(|_| Errno::EIO)?;
            sent += taken;
            if taken == 0 {
                let interrupted = self.port.wait_for_room(|| {
                    if crate::family::interrupted() {
                        Some(true)
                    } else {
                        self.port.writable().then_some(false)
                    }
                });
                if interrupted {
                    if sent == 0 {
                        return Err(Errno::EINTR);
                    }
                    break;
                }
            }
        }
        // What the program wrote, not the carriage returns added.
        Ok(data.len().min(sent))
    }

    fn try_write(&self, data: &[u8]) -> Result<usize> {
        let out = self.tty.device.post_process(data);
        match self.port.write(&out).map_err(|_| Errno::EIO)? {
            0 => Err(Errno::EAGAIN),
            taken => Ok(data.len().min(taken)),
        }
    }

    fn metadata(&self) -> Metadata {
        crate::file::device_metadata(TTY_MAJOR, self.tty.minor)
    }

    fn terminal(&self) -> Option<&'static Terminal> {
        Some(self.tty.terminal)
    }

    fn serial(&self) -> Option<&SerialFile> {
        Some(self)
    }

    fn wait_key(&self) -> usize {
        self.tty.terminal.key()
    }

    fn readiness(&self) -> Readiness {
        Readiness {
            readable: self.tty.terminal.readable(),
            writable: self.port.writable(),
            hangup: false,
        }
    }

    fn describe(&self, _vfs: &kestrel_vfs::Vfs) -> String {
        alloc::format!("/dev/{}", self.tty.name)
    }
}
