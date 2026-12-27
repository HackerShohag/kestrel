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

/// The device behind a terminal other than the console: where its echo
/// goes, and what is told of new settings.
pub trait TerminalDevice: Send + Sync {
    /// Echo `bytes`; it must not wait.
    fn echo(&self, bytes: &[u8]);
    /// The settings changed.
    fn set_termios(&self, termios: &Termios);
}

/// A terminal: its line discipline and the readers waiting for input.
pub struct Terminal {
    /// The wait key of the files that are this terminal.
    key: usize,
    discipline: SpinLock<LineDiscipline>,
    readable: WaitQueue,
    /// The foreground process group: where typed signals go. 0 is none.
    foreground: AtomicU32,
    /// The session this is the controlling terminal of (`TIOCSCTTY`).
    /// 0 is none.
    session: AtomicU32,
    /// `None` for the console, which echoes to the kernel's console.
    device: Option<alloc::sync::Arc<dyn TerminalDevice>>,
}

static CONSOLE: Once<Terminal> = Once::new();

/// The console's terminal.
pub fn console() -> &'static Terminal {
    CONSOLE.call_once(|| Terminal {
        key: crate::poll::new_key(),
        discipline: SpinLock::new(LineDiscipline::default()),
        readable: WaitQueue::new(),
        foreground: AtomicU32::new(0),
        session: AtomicU32::new(0),
        device: None,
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
    /// A terminal on `device`, with settings `termios`.
    pub fn new(device: alloc::sync::Arc<dyn TerminalDevice>, termios: Termios) -> Terminal {
        let mut discipline = LineDiscipline::default();
        discipline.set(termios);
        Terminal {
            discipline: SpinLock::new(discipline),
            key: crate::poll::new_key(),
            readable: WaitQueue::new(),
            foreground: AtomicU32::new(0),
            session: AtomicU32::new(0),
            device: Some(device),
        }
    }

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
            match &self.device {
                Some(device) => device.echo(&echo),
                None => kestrel_core::kprint!("{}", String::from_utf8_lossy(&echo)),
            }
        }
        self.readable.wake_all();
        crate::poll::notify_on(self.key);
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

    /// The wait key of the files that are this terminal.
    pub fn key(&self) -> usize {
        self.key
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

    /// The session this is the controlling terminal of, if any.
    pub fn session(&self) -> Option<u32> {
        match self.session.load(Ordering::Acquire) {
            0 => None,
            session => Some(session),
        }
    }

    /// `TIOCSCTTY`: make this the controlling terminal of `session`, whose
    /// leader `group` becomes the foreground. A terminal that another
    /// session still holds is taken only with `steal` (`EPERM` without).
    pub fn set_controlling(&self, session: u32, group: u32, steal: bool) -> Result<()> {
        let holder = self.session.load(Ordering::Acquire);
        if holder == session {
            return Ok(());
        }
        let held = holder != 0
            && family::processes()
                .iter()
                .any(|process| !process.is_zombie() && process.session() == holder);
        if held && !steal {
            return Err(Errno::EPERM);
        }
        self.session.store(session, Ordering::Release);
        self.set_foreground(group);
        Ok(())
    }

    /// How many bytes readers could have.
    pub fn pending(&self) -> usize {
        self.discipline.lock().pending()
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
        if let Some(device) = &self.device {
            device.set_termios(&termios);
        }
        self.readable.wake_all();
        crate::poll::notify_on(self.key);
    }
}
