// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The Kestrel kernel image.
//!
//! This crate is the composition root for everything that runs above the
//! trusted core. It contains no `unsafe`.

#![no_std]
#![no_main]
#![forbid(unsafe_code)]

extern crate alloc;

mod selftest;

use kestrel_core::bootinfo::MemoryKind;
use kestrel_core::power::{self, ExitCode};
use kestrel_core::{boot, info, kprintln, mm};

kestrel_core::kernel_main!(main);

fn main() {
    let architecture = if cfg!(target_arch = "aarch64") {
        "AArch64"
    } else {
        "x86-64"
    };
    info!("Kestrel {} on {}", env!("CARGO_PKG_VERSION"), architecture);
    report_memory();

    let failures = selftest::run();
    if failures == 0 {
        kprintln!("KESTREL-SELFTEST: PASS");
        power::exit(ExitCode::Success)
    } else {
        kprintln!("KESTREL-SELFTEST: FAIL ({} failed)", failures);
        power::exit(ExitCode::Failure)
    }
}

fn report_memory() {
    let boot = boot::boot_info();
    info!(
        "kernel image {:#x}..{:#x} at phys {:#x}",
        boot.kernel_virt_base,
        boot.kernel_virt_base + boot.kernel_len,
        boot.kernel_phys_base
    );
    info!("command line: {:?}", boot::cmdline());

    let mut usable = 0;
    for region in boot::memory_regions() {
        if region.kind == MemoryKind::USABLE {
            usable += region.len;
        }
    }
    let frames = mm::frame::stats();
    info!(
        "memory: {} MiB usable in {} regions; frame pool {} frames, {} free",
        usable >> 20,
        boot::memory_regions().len(),
        frames.total,
        frames.free
    );
}
