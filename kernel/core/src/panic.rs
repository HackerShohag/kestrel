// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Kernel panic handling.
//!
//! A panic inside [`crate::recover::catch`] ends that call with a fault,
//! provided interrupts were enabled when it happened. Every other panic
//! stops the kernel.

use core::panic::PanicInfo;

use crate::power::{self, ExitCode};
use crate::sync::irq;

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    // With interrupts masked the panicking code is in a spin-lock section,
    // an `IrqGuard` section or an interrupt handler. Abandoning any of
    // those would leave core state inconsistent, so such a panic is fatal.
    if irq::enabled() {
        crate::recover::abort_to_gate(info);
    }
    let _ = irq::disable_save();
    crate::arch::intc::stop_other_cpus();
    crate::console::emergency_print(format_args!("\n*** KERNEL PANIC: {info}\n"));
    power::exit(ExitCode::Failure)
}
