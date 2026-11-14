// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Stopping the machine.

use crate::arch;

/// Result reported to the test harness when the kernel stops.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ExitCode {
    /// Everything the kernel was asked to do succeeded.
    Success = 0x10,
    /// Something failed; details are on the console.
    Failure = 0x11,
}

/// Stop the machine.
///
/// Under QEMU with the `isa-debug-exit` device this ends the emulator with a
/// status derived from `code`. On real hardware the port write does nothing
/// and the CPU halts.
pub fn exit(code: ExitCode) -> ! {
    // SAFETY: port 0xF4 is QEMU's debug-exit device when present and is
    // unassigned otherwise; the write cannot affect memory safety.
    unsafe { arch::io::outl(0xF4, code as u32) };
    arch::halt_loop()
}
