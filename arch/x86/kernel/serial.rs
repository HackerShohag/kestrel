// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! 16550 UART on COM1: the early console.

use core::fmt;

use super::io::{inb, outb};

const COM1: u16 = 0x3F8;

/// The console is reached through I/O ports: there are no registers the
/// kernel address space would have to map.
pub(crate) fn device() -> Option<usize> {
    None
}

/// Nothing to do: see [`device`].
pub(crate) fn relocate(_vaddr: usize) {}

/// The byte the port received, if one is waiting.
pub(crate) fn receive() -> Option<u8> {
    // SAFETY: COM1's line status and receive registers; reading them only
    // takes a received byte out of the FIFO.
    unsafe { (inb(COM1 + 5) & 1 != 0).then(|| inb(COM1)) }
}

/// Nothing to acknowledge: reading the received bytes is enough.
pub(crate) fn acknowledge_receive() {}

/// Raise the port's interrupt (ISA line 4) when a byte arrives.
pub(crate) fn enable_receive_interrupt() {
    // SAFETY: COM1's interrupt enable register; the interrupt is routed
    // through the claimed line.
    unsafe { outb(COM1 + 1, 0x01) }
}

/// The COM1 serial port. The type holds no state, so a second instance (as
/// the panic path creates) only risks interleaved output.
pub(crate) struct Serial;

impl Serial {
    pub(crate) fn init(&self) {
        // SAFETY: these are the standard 16550 registers of COM1; programming
        // the UART affects nothing but serial output.
        unsafe {
            outb(COM1 + 1, 0x00); // no interrupts
            outb(COM1 + 3, 0x80); // divisor latch
            outb(COM1, 0x01); // 115200 baud
            outb(COM1 + 1, 0x00);
            outb(COM1 + 3, 0x03); // 8N1
            outb(COM1 + 2, 0xC7); // FIFO on, cleared
            outb(COM1 + 4, 0x0B); // DTR, RTS, OUT2
        }
    }

    fn put(&self, byte: u8) {
        // SAFETY: COM1 line status and data registers, as in `init`.
        unsafe {
            // Bounded wait so a machine without COM1 cannot hang the kernel.
            for _ in 0..100_000 {
                if inb(COM1 + 5) & 0x20 != 0 {
                    break;
                }
            }
            outb(COM1, byte);
        }
    }
}

impl fmt::Write for Serial {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for byte in s.bytes() {
            if byte == b'\n' {
                self.put(b'\r');
            }
            self.put(byte);
        }
        Ok(())
    }
}
