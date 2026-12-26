// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The kernel console on a serial port.

use alloc::vec::Vec;

use kestrel_core::{boot, info, warn};
use kestrel_serial::console::{PortConsole, port_name};

/// Linux's `console=PORT[,OPTIONS]`, which may be given more than once:
/// the kernel console is on that serial port too. Names that are no port
/// here are left alone: the machine's own serial console needs no option,
/// and boot loaders add what their own kernel wants. A USB port may come
/// later.
pub fn start() {
    /// How many ports can have the console.
    const MOST: usize = 2;
    static CONSOLES: [PortConsole; MOST] = [const { PortConsole::new() }; MOST];
    let mut specs: Vec<&'static str> = Vec::new();
    for spec in boot::cmdline()
        .split_whitespace()
        .filter_map(|word| word.strip_prefix("console="))
    {
        let name = port_name(spec);
        let there = kernel::serial::ports()
            .iter()
            .any(|port| port.name() == name);
        let known = specs.iter().any(|&other| port_name(other) == name);
        if (there || name.starts_with("ttyGS")) && !known {
            specs.push(spec);
        }
    }
    if specs.len() > MOST {
        warn!("the console is on the first {MOST} of {specs:?} only");
    }
    for (console, spec) in CONSOLES.iter().zip(specs) {
        let task = kestrel_sched::spawn("serial console", move || {
            console.run(spec, |typed| {
                kestrel_linux::console::console().type_bytes(typed)
            })
        });
        let port = port_name(spec);
        if task.is_none() {
            warn!("no console on {port}: no task to run it");
        } else if !kestrel_core::console::add_sink(console) {
            warn!("no console on {port}: there are too many consoles");
        } else {
            info!("console on {port}");
        }
    }
}
