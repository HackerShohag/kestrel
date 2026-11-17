// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Kernel console and logging macros.

use core::fmt::{self, Write};
use core::str;

use crate::arch::serial::Serial;
use crate::sync::{Once, SpinLock};

/// Somewhere else console output goes, besides the serial port: a
/// framebuffer, for instance. Implemented by safe code and registered with
/// [`set_sink`].
pub trait ConsoleSink: Sync {
    /// Show `text`.
    ///
    /// Called with interrupts masked, from any context, interrupt
    /// handlers included: it must not block or take long. Ordinary output
    /// arrives from one CPU at a time, but the panic path does not wait
    /// for it to finish, so two calls can overlap. An implementation has
    /// to tolerate that (garbled text is fine) without waiting for a lock.
    fn write(&self, text: &str);
}

static SINK: Once<&'static dyn ConsoleSink> = Once::new();

/// How much of the output from before a sink existed is kept for it.
const EARLY_LOG_SIZE: usize = 16 * 1024;

struct Console {
    serial: Serial,
    /// Output printed before a sink was registered, as far as it fits.
    /// Whole strings only, so the contents are always valid UTF-8.
    early: [u8; EARLY_LOG_SIZE],
    early_len: usize,
}

impl Write for Console {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.serial.write_str(text)?;
        #[cfg(target_arch = "aarch64")]
        crate::usbcon::feed(text.as_bytes());
        match SINK.get() {
            Some(sink) => sink.write(text),
            None => {
                let end = self.early_len + text.len();
                if let Some(room) = self.early.get_mut(self.early_len..end) {
                    room.copy_from_slice(text.as_bytes());
                    self.early_len = end;
                }
            }
        }
        Ok(())
    }
}

static CONSOLE: SpinLock<Console> = SpinLock::new(Console {
    serial: Serial,
    early: [0; EARLY_LOG_SIZE],
    early_len: 0,
});

pub(crate) fn init() {
    CONSOLE.lock().serial.init();
}

/// Send console output to `sink` as well, starting with what was printed
/// since boot. Only the first call has an effect; returns whether this
/// call was it.
pub fn set_sink(sink: &'static dyn ConsoleSink) -> bool {
    // With the console locked, nothing is printed between the replay and
    // the registration.
    let console = CONSOLE.lock();
    let mut first = false;
    SINK.call_once(|| {
        first = true;
        sink
    });
    if first {
        let early = &console.early[..console.early_len];
        sink.write(str::from_utf8(early).unwrap_or(""));
    }
    first
}

#[doc(hidden)]
pub fn _print(args: fmt::Arguments) {
    let _ = CONSOLE.lock().write_fmt(args);
}

/// What is typed on the serial console: the bytes, and the interrupt that
/// says more have come. Handed out once ([`input`]).
pub struct Input {
    line: crate::irq::IrqLine,
}

static INPUT_TAKEN: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Take the serial console's input. `None` if the machine has no serial
/// console with an interrupt, or the input was taken already.
pub fn input() -> Option<Input> {
    if INPUT_TAKEN.swap(true, core::sync::atomic::Ordering::AcqRel) {
        return None;
    }
    #[cfg(target_arch = "x86_64")]
    let line = crate::irq::IrqLine::isa(4).ok();
    #[cfg(target_arch = "aarch64")]
    let line = crate::arch::serial::interrupt()
        .and_then(|(number, level)| crate::irq::IrqLine::spi(number, level).ok());
    let line = line?;
    crate::arch::serial::enable_receive_interrupt();
    Some(Input { line })
}

impl Input {
    /// Copy what has arrived into `buffer`, without waiting; how many bytes.
    pub fn read(&self, buffer: &mut [u8]) -> usize {
        crate::arch::serial::acknowledge_receive();
        let mut count = 0;
        while count < buffer.len() {
            match crate::arch::serial::receive() {
                Some(byte) => {
                    buffer[count] = byte;
                    count += 1;
                }
                None => break,
            }
        }
        count
    }

    /// Wait until more may have arrived.
    pub fn wait(&self) {
        self.line.wait();
    }
}

/// Output for the panic path: no lock, because the code that panicked may
/// hold it.
struct Emergency;

impl Write for Emergency {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        Serial.write_str(text)?;
        #[cfg(target_arch = "aarch64")]
        crate::usbcon::feed_emergency(text.as_bytes());
        if let Some(sink) = SINK.get() {
            sink.write(text);
        }
        Ok(())
    }
}

/// Print without taking the console lock. Only for the panic path, where the
/// lock may be held by the code that panicked.
pub(crate) fn emergency_print(args: fmt::Arguments) {
    let _ = Emergency.write_fmt(args);
}

/// Print to the kernel console.
#[macro_export]
macro_rules! kprint {
    ($($arg:tt)*) => {
        $crate::console::_print(format_args!($($arg)*))
    };
}

/// Print a line to the kernel console.
#[macro_export]
macro_rules! kprintln {
    () => {
        $crate::kprint!("\n")
    };
    ($($arg:tt)*) => {
        $crate::console::_print(format_args!("{}\n", format_args!($($arg)*)))
    };
}

/// Log an informational message.
#[macro_export]
macro_rules! info {
    ($($arg:tt)*) => {
        $crate::console::_print(format_args!("[info] {}\n", format_args!($($arg)*)))
    };
}

/// Log a warning.
#[macro_export]
macro_rules! warn {
    ($($arg:tt)*) => {
        $crate::console::_print(format_args!("[warn] {}\n", format_args!($($arg)*)))
    };
}

/// Log an error.
#[macro_export]
macro_rules! error {
    ($($arg:tt)*) => {
        $crate::console::_print(format_args!("[error] {}\n", format_args!($($arg)*)))
    };
}
