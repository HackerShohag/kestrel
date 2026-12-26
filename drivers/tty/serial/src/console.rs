// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The kernel console on a serial port (`console=ttyGS0`).
//!
//! Linux's console drivers send from whoever prints. Here printing only
//! puts the text in memory, which works from any context, and a task
//! ([`PortConsole::run`]) takes it to the port. So the port can come
//! late, go and come back, as a USB one does; what is printed until then
//! is kept, up to the size of the memory. The price is that a panic's
//! message does not reach the port: no task runs then.

use alloc::format;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU8, AtomicUsize, Ordering, fence};

use kernel::prelude::*;
use kernel::serial::{
    self, BOTHER, CBAUD, CRTSCTS, CS7, CS8, CSIZE, Ktermios, PARENB, PARODD, TIOCM_CAR, UartPort,
};
use kernel::time::{Delta, delay::fsleep};

/// How much printed text waits for the port at most.
const KEPT: usize = 64 * 1024;

/// How much goes to the port at once.
const PIECE: usize = 512;

/// The last `N` bytes of what was printed. Writers never wait: one that
/// comes too fast for the reader overwrites what it has not read, and the
/// reader finds out.
struct Ring<const N: usize> {
    bytes: [AtomicU8; N],
    /// How many bytes were written since the start; byte `n` is at `n % N`.
    written: AtomicUsize,
    /// As `written`, but raised before the bytes change: all bytes from
    /// this minus `N` on are whole.
    writing: AtomicUsize,
}

impl<const N: usize> Ring<N> {
    const fn new() -> Self {
        Ring {
            bytes: [const { AtomicU8::new(0) }; N],
            written: AtomicUsize::new(0),
            writing: AtomicUsize::new(0),
        }
    }

    /// Add `text`. Two at once (a panic while another CPU prints) garble
    /// each other's text and nothing else.
    fn write(&self, text: &[u8]) {
        let start = self.written.load(Ordering::Relaxed);
        let end = start.wrapping_add(text.len());
        self.writing.store(end, Ordering::Relaxed);
        // A reader that sees any of the new bytes also sees `writing`.
        fence(Ordering::Release);
        for (at, &byte) in text.iter().enumerate() {
            self.bytes[start.wrapping_add(at) % N].store(byte, Ordering::Relaxed);
        }
        self.written.store(end, Ordering::Release);
    }

    /// Append what was written from byte `*from` on to `out`, at most
    /// `most` bytes, and move `*from` past it. The answer is how many
    /// bytes before that were overwritten unread.
    fn read(&self, from: &mut usize, most: usize, out: &mut Vec<u8>) -> usize {
        let mut lost = 0;
        loop {
            let written = self.written.load(Ordering::Acquire);
            let mut waiting = written.wrapping_sub(*from);
            if waiting > N {
                lost += waiting - N;
                *from = written.wrapping_sub(N);
                waiting = N;
            }
            let count = waiting.min(most);
            let old_len = out.len();
            out.extend(
                (0..count).map(|at| self.bytes[from.wrapping_add(at) % N].load(Ordering::Relaxed)),
            );
            fence(Ordering::Acquire);
            let writing = self.writing.load(Ordering::Relaxed);
            if writing.wrapping_sub(*from) <= N {
                *from = from.wrapping_add(count);
                return lost;
            }
            // Overwritten while it was read: again, from what is left.
            out.truncate(old_len);
            let next = writing.wrapping_sub(N);
            lost += next.wrapping_sub(*from);
            *from = next;
        }
    }
}

/// The text for a port, and where to read on.
struct Feeder {
    from: usize,
    /// Taken from the ring and not by the port yet.
    pending: Vec<u8>,
}

impl Feeder {
    const fn new() -> Self {
        Feeder {
            from: 0,
            pending: Vec::new(),
        }
    }

    /// Send the next piece, waiting for room; false if there is nothing
    /// to send. `ENODEV` once the port is gone: what it did not take goes
    /// to the next one.
    fn feed<const N: usize>(&mut self, ring: &Ring<N>, port: &UartPort) -> Result<bool> {
        if self.pending.is_empty() {
            let mut text = Vec::new();
            let lost = ring.read(&mut self.from, PIECE, &mut text);
            if lost > 0 {
                self.pending
                    .extend(format!("\r\n[{lost} bytes of the console are lost]\r\n").bytes());
            }
            for byte in text {
                if byte == b'\n' {
                    self.pending.push(b'\r');
                }
                self.pending.push(byte);
            }
        }
        if self.pending.is_empty() {
            return Ok(false);
        }
        while !self.pending.is_empty() {
            let taken = port.write(&self.pending)?;
            self.pending.drain(..taken);
            if !self.pending.is_empty() {
                port.wait_for_room(|| port.writable().then_some(()));
            }
        }
        Ok(true)
    }
}

/// The port and the line settings that `spec` names, as in Linux's
/// `console=` (`uart_parse_options`): the port's name, then after a comma
/// the speed, the parity (`n`, `o` or `e`), the bits (7 or 8) and `r` for
/// RTS/CTS flow control. What is left out is as in `115200n8`.
fn parse(spec: &str) -> (&str, Ktermios) {
    let (name, options) = spec.split_once(',').unwrap_or((spec, ""));
    let digits = options.bytes().take_while(u8::is_ascii_digit).count();
    let (baud, rest) = options.split_at(digits);
    let baud = baud.parse().unwrap_or(115200);
    let mut rest = rest.bytes();
    let parity = match rest.next() {
        Some(b'o' | b'O') => PARENB | PARODD,
        Some(b'e' | b'E') => PARENB,
        _ => 0,
    };
    let bits = if rest.next() == Some(b'7') { CS7 } else { CS8 };
    let flow = if rest.next() == Some(b'r') {
        CRTSCTS
    } else {
        0
    };
    let mut termios = Ktermios::default();
    termios.c_cflag &= !(CBAUD | CSIZE);
    termios.c_cflag |= BOTHER | parity | bits | flow;
    (termios.c_ispeed, termios.c_ospeed) = (baud, baud);
    (name, termios)
}

/// The name of the port in `spec`, the value of a `console=`.
pub fn port_name(spec: &str) -> &str {
    parse(spec).0
}

/// A console on a serial port, for [`kestrel_core::console::add_sink`].
pub struct PortConsole {
    ring: Ring<KEPT>,
}

impl PortConsole {
    #[allow(clippy::new_without_default)]
    pub const fn new() -> Self {
        PortConsole { ring: Ring::new() }
    }

    /// Carry the console to and from the port that `spec` names
    /// (`ttyGS0`, or with its settings `ttyMSM0,115200n8`), whenever there
    /// is one; `typed` gets what arrives. Does not return: for a task of
    /// its own, and one only.
    pub fn run(&self, spec: &str, typed: fn(&[u8])) -> ! {
        let (name, termios) = parse(spec);
        let mut feeder = Feeder::new();
        loop {
            if let Some(port) = serial::ports().into_iter().find(|port| port.name() == name)
                && port.open(Arc::new(typed)).is_ok()
            {
                if port.set_termios(termios).is_ok() {
                    self.serve(&mut feeder, &port);
                }
                port.close();
            }
            fsleep(Delta::from_millis(100));
        }
    }

    /// Carry text to `port` until it is gone.
    fn serve(&self, feeder: &mut Feeder, port: &UartPort) {
        // Printing cannot wake this task: it happens under any lock, the
        // scheduler's included. So look often after there was something,
        // and less often in a quiet time.
        const SOON: i64 = 10;
        const LATE: i64 = 80;
        let mut pause = SOON;
        loop {
            // Text sent while nobody is at the other end would fill the
            // port and be old when somebody comes.
            let Ok(lines) = port.tiocmget() else {
                return;
            };
            match lines & TIOCM_CAR != 0 {
                true => match feeder.feed(&self.ring, port) {
                    Ok(true) => {
                        pause = SOON;
                        continue;
                    }
                    Ok(false) => {}
                    Err(_) => return,
                },
                false => pause = LATE,
            }
            fsleep(Delta::from_millis(pause));
            pause = (pause * 2).min(LATE);
        }
    }
}

// The core has no console on the host, where the tests run.
#[cfg(target_os = "none")]
impl kestrel_core::console::ConsoleSink for PortConsole {
    fn write(&self, text: &str) {
        self.ring.write(text.as_bytes());
    }
}

#[cfg(test)]
#[path = "console_tests.rs"]
mod tests;
