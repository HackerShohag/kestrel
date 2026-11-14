// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Kernel panic handling.
//!
//! For now every panic is fatal. Once isolation domains exist, a panic inside
//! a domain is routed to the domain gate instead and becomes `DomainFault`.

use core::panic::PanicInfo;

use crate::power::{self, ExitCode};
use crate::sync::irq;

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    let _ = irq::disable_save();
    crate::arch::apic::halt_other_cpus();
    crate::console::emergency_print(format_args!("\n*** KERNEL PANIC: {info}\n"));
    power::exit(ExitCode::Failure)
}
