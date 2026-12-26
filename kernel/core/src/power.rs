// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Stopping the machine.

use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;

use crate::arch;

/// Result reported to the test harness when the kernel stops.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ExitCode {
    /// Everything the kernel was asked to do succeeded.
    Success = 0x10,
    /// Something failed; details are on the console.
    Failure = 0x11,
}

/// Restart the machine, as if its reset button had been pressed. Where
/// the firmware offers no way to do that, the CPU halts.
pub fn reset() -> ! {
    let _ = crate::sync::irq::disable_save();
    arch::intc::stop_other_cpus();
    arch::reset()
}

/// Seconds from a panic to the restart, plus one; 0 for no restart.
static PANIC_RESTART: AtomicU64 = AtomicU64::new(0);

/// Restart the machine `seconds` after a panic instead of stopping it
/// (Linux's `panic=`).
pub fn restart_after_panic(seconds: u32) {
    PANIC_RESTART.store(u64::from(seconds) + 1, Ordering::Relaxed);
}

/// The end of a panic: this CPU is the only one running, with interrupts
/// masked.
pub(crate) fn after_panic() -> ! {
    if let Some(seconds) = PANIC_RESTART.load(Ordering::Relaxed).checked_sub(1) {
        let start = crate::time::now();
        while crate::time::now().saturating_sub(start) < Duration::from_secs(seconds) {
            core::hint::spin_loop();
        }
        arch::reset();
    }
    exit(ExitCode::Failure)
}

/// Stop the machine.
///
/// Under QEMU this ends the emulator with a status derived from `code`. On
/// real hardware, where there is nobody to report to, the CPU halts.
pub fn exit(code: ExitCode) -> ! {
    arch::exit(code as u32)
}
