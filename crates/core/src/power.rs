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
/// Under QEMU this ends the emulator with a status derived from `code`. On
/// real hardware, where there is nobody to report to, the CPU halts.
pub fn exit(code: ExitCode) -> ! {
    arch::exit(code as u32)
}
