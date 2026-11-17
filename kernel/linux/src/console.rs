// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The console as a terminal: what is typed on the serial console goes
//! through a line discipline to whoever reads `/dev/console`, and is
//! echoed back.

use alloc::string::String;
use core::time::Duration;

use kestrel_core::sync::{Once, SpinLock};
use kestrel_sync::WaitQueue;

use crate::tty::{LineDiscipline, Termios};

/// A terminal: its line discipline and the readers waiting for input.
pub struct Terminal {
    discipline: SpinLock<LineDiscipline>,
    readable: WaitQueue,
}

static CONSOLE: Once<Terminal> = Once::new();

/// The console's terminal.
pub fn console() -> &'static Terminal {
    CONSOLE.call_once(|| Terminal {
        discipline: SpinLock::new(LineDiscipline::default()),
        readable: WaitQueue::new(),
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
        let mut echo = alloc::vec::Vec::new();
        {
            let mut discipline = self.discipline.lock();
            for &byte in bytes {
                // Signals reach processes once they can take them (4.4).
                echo.extend(discipline.input(byte).echo);
            }
        }
        if !echo.is_empty() {
            kestrel_core::kprint!("{}", String::from_utf8_lossy(&echo));
        }
        self.readable.wake_all();
    }

    /// Read as a program does: wait for a line (canonical mode) or a byte;
    /// how many bytes, 0 at end-of-file.
    pub fn read(&self, buffer: &mut [u8]) -> usize {
        self.readable
            .wait_until(|| self.discipline.lock().read(buffer))
    }

    /// Like [`read`](Terminal::read), giving up after `timeout`.
    pub fn read_timeout(&self, buffer: &mut [u8], timeout: Duration) -> Option<usize> {
        self.readable
            .wait_until_timeout(timeout, || self.discipline.lock().read(buffer))
    }

    pub fn termios(&self) -> Termios {
        self.discipline.lock().termios
    }

    pub fn set_termios(&self, termios: Termios) {
        self.discipline.lock().set(termios);
        self.readable.wake_all();
    }
}
