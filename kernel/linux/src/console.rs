// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The console as a terminal: what is typed on the serial console goes
//! through a line discipline to whoever reads `/dev/console`, and is
//! echoed back.

use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;

use kestrel_core::sync::{Once, SpinLock};
use kestrel_sync::WaitQueue;

use kestrel_vfs::{Errno, Result};

use crate::family;
use crate::tty::{LineDiscipline, Termios};

/// A terminal: its line discipline and the readers waiting for input.
pub struct Terminal {
    discipline: SpinLock<LineDiscipline>,
    readable: WaitQueue,
    /// The foreground process group: where typed signals go. 0 is none.
    foreground: AtomicU32,
}

static CONSOLE: Once<Terminal> = Once::new();

/// The console's terminal.
pub fn console() -> &'static Terminal {
    CONSOLE.call_once(|| Terminal {
        discipline: SpinLock::new(LineDiscipline::default()),
        readable: WaitQueue::new(),
        foreground: AtomicU32::new(0),
    })
}

/// Start feeding what is typed on the serial console to the console's
/// terminal. False if the machine has no serial input, or it was started
/// already.
pub fn start_input() -> bool {
    let Some(input) = kestrel_core::console::input() else {
        return false;
    };
    let terminal = console();
    kestrel_sched::spawn("console input", move || {
        let mut buffer = [0u8; 64];
        loop {
            match input.read(&mut buffer) {
                0 => input.wait(),
                count => terminal.type_bytes(&buffer[..count]),
            }
        }
    })
    .is_some()
}

impl Terminal {
    /// Bytes typed on the terminal: through the line discipline, echoed,
    /// and readers woken.
    pub fn type_bytes(&self, bytes: &[u8]) {
        let mut echo = Vec::new();
        let mut signals = Vec::new();
        {
            let mut discipline = self.discipline.lock();
            for &byte in bytes {
                let effect = discipline.input(byte);
                echo.extend(effect.echo);
                signals.extend(effect.signal);
            }
        }
        if !echo.is_empty() {
            kestrel_core::kprint!("{}", String::from_utf8_lossy(&echo));
        }
        self.readable.wake_all();
        crate::poll::notify();
        if let Some(group) = self.foreground() {
            for signal in signals {
                family::signal_group(group, signal);
            }
        }
    }

    /// Read as a program does: wait for a line (canonical mode) or a byte;
    /// how many bytes, 0 at end-of-file. A signal for the reader ends the
    /// wait with `EINTR`.
    pub fn read(&self, buffer: &mut [u8]) -> Result<usize> {
        self.readable
            .wait_until(|| match self.discipline.lock().read(buffer) {
                Some(count) => Some(Ok(count)),
                None => family::interrupted().then_some(Err(Errno::EINTR)),
            })
    }

    /// What a read would return now, `None` if it would wait.
    pub fn try_read(&self, buffer: &mut [u8]) -> Option<usize> {
        self.discipline.lock().read(buffer)
    }

    /// Like [`read`](Terminal::read), giving up after `timeout`.
    pub fn read_timeout(&self, buffer: &mut [u8], timeout: Duration) -> Option<usize> {
        self.readable
            .wait_until_timeout(timeout, || self.discipline.lock().read(buffer))
    }

    /// The foreground process group, if one was set.
    pub fn foreground(&self) -> Option<u32> {
        match self.foreground.load(Ordering::Acquire) {
            0 => None,
            group => Some(group),
        }
    }

    pub fn set_foreground(&self, group: u32) {
        self.foreground.store(group, Ordering::Release);
    }

    /// Whether a read would return at once.
    pub fn readable(&self) -> bool {
        self.discipline.lock().readable()
    }

    pub fn termios(&self) -> Termios {
        self.discipline.lock().termios
    }

    pub fn set_termios(&self, termios: Termios) {
        self.discipline.lock().set(termios);
        self.readable.wake_all();
        crate::poll::notify();
    }
}
