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

mod board;
mod selftest;

use core::time::Duration;

use kestrel_core::bootinfo::MemoryKind;
use kestrel_core::power::{self, ExitCode};
use kestrel_core::{boot, info, kprintln, mm, warn};

kestrel_core::kernel_main!(main);

fn main() {
    let architecture = if cfg!(target_arch = "aarch64") {
        "AArch64"
    } else {
        "x86-64"
    };
    board::init();
    info!("Kestrel {} on {}", env!("CARGO_PKG_VERSION"), architecture);
    // A machine with a screen and no serial port shows its console there,
    // from the first line of the boot.
    match kestrel_fbcon::init() {
        Ok((columns, rows)) => info!("console on the framebuffer: {columns} by {rows} characters"),
        Err(kestrel_fbcon::Error::NoDevice) => {}
        Err(error) => warn!("no console on the framebuffer: {error:?}"),
    }
    report_memory();

    // A deliberate crash, asked for on the command line, shows that the
    // kernel's last line of defence works: it must end in a panic message
    // and a failure status, never in silence or a reset.
    if let Some(kind) = option("crash=") {
        crash(kind);
    }

    let failures = selftest::run();
    let code = if failures == 0 {
        kprintln!("KESTREL-SELFTEST: PASS");
        ExitCode::Success
    } else {
        kprintln!("KESTREL-SELFTEST: FAIL ({} failed)", failures);
        ExitCode::Failure
    };

    // On a machine with nobody to report an exit status to, restarting
    // after a known delay is a sign of life that needs no console at all.
    if let Some(seconds) = option("reboot=").and_then(|text| text.parse::<u64>().ok()) {
        kprintln!("restarting in {} s", seconds);
        kestrel_sched::sleep(Duration::from_secs(seconds));
        power::reset()
    }
    power::exit(code)
}

/// The value of the command-line option that starts with `name`, as in
/// `name=value`.
fn option(name: &str) -> Option<&'static str> {
    boot::cmdline()
        .split_whitespace()
        .find_map(|word| word.strip_prefix(name))
}

/// Bring the kernel down in the way `kind` names.
fn crash(kind: &str) -> ! {
    /// Recursion without an end, using a good piece of stack per call.
    #[inline(never)]
    #[allow(unconditional_recursion)]
    fn descend(depth: u64) -> u64 {
        let frame = core::hint::black_box([depth; 32]);
        descend(depth + 1) + frame[7]
    }

    match kind {
        "stack-overflow" => {
            info!("crash: running off the kernel stack");
            let depth = descend(0);
            panic!("the recursion ended at depth {depth}");
        }
        _ => panic!("crash requested on the command line: {kind}"),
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
