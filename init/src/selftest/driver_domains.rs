// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests of drivers in domains of their own
//! ([`kernel::isolation::domains`]): the virtio drivers of QEMU's network
//! card and disk are made to fail in every way there is while programs use
//! their devices, and the programs must not notice. Without such a device
//! (the phone), or with `driver_domains=off`, they say so.

use alloc::string::String;
use alloc::sync::Arc;
use core::time::Duration;

use kernel::isolation::domains;
use kestrel_domain::inject::{self, Injected, Stale};
use kestrel_domain::{Domain, Policy};
use kestrel_linux::file::MemoryDevice;
use kestrel_linux::process::Exit;

use super::busybox;

/// A driver must be back after a fault within this time, the deadline that
/// ends a hang not included.
const PATIENCE: Duration = Duration::from_secs(5);

/// Restarts without a limit, and hangs that end soon.
const TEST_POLICY: Policy = Policy {
    deadline: Some(Duration::from_millis(300)),
    max_restarts: usize::MAX,
    window: Duration::from_secs(60),
};

/// Puts the usual policy back.
struct UsualPolicy;

impl Drop for UsualPolicy {
    fn drop(&mut self) {
        domains::set_policy(domains::POLICY);
    }
}

/// The driver domain of the first virtio device of PCI identifier
/// `device`.
fn domain_of(device: u16) -> Option<Arc<Domain>> {
    kernel::pci::BUS.devices().iter().find_map(|(name, _, _)| {
        let found = kernel::pci::BUS.device(name)?;
        (found.device_id() == device)
            .then(|| domains::domain(name.to_str().ok()?))
            .flatten()
    })
}

/// Make the driver in `domain` fail by `kind`, and wait until it is back.
fn fail(domain: &Arc<Domain>, kind: Injected, stale: &Stale) -> Result<(), String> {
    let (life, stale) = (domain.life(), stale.clone());
    let outcome = life.call(move || -> usize { inject::fire(kind, &stale) });
    check!(outcome.is_err(), "{:?} did not end the call", kind);
    let start = kestrel_core::time::now();
    while !life.has_ended() {
        check!(
            kestrel_core::time::now().saturating_sub(start) < PATIENCE,
            "after {:?} a call does not leave the domain",
            kind
        );
        kestrel_sched::sleep(Duration::from_millis(1));
    }
    check!(
        domains::settle(),
        "after {:?} the driver was given up",
        kind
    );
    Ok(())
}

pub fn a_network_driver_that_fails_comes_back() -> Result<(), String> {
    let Some(domain) = domain_of(0x1041) else {
        kestrel_core::kprintln!("        (no network driver in a domain; not exercised)");
        return Ok(());
    };
    let Some(server) = crate::option("selftest.http=") else {
        kestrel_core::kprintln!("        (no HTTP server; not exercised)");
        return Ok(());
    };
    if !busybox::present() {
        return Ok(());
    }
    let _usual = UsualPolicy;
    domains::set_policy(TEST_POLICY);
    let stale = Stale::new();
    let faults = domain.fault_count();
    for kind in Injected::ALL {
        fail(&domain, kind, &stale)?;
        let script = alloc::format!("wget -q -T 20 -O - http://{server}/hello; exit 3");
        let arguments: [&[u8]; 3] = [b"sh", b"-c", script.as_bytes()];
        let (exit, text) = busybox::shell(&arguments, Arc::new(MemoryDevice::null()))?;
        check!(
            exit == Exit::Code(3) && text == "hello from the host\n",
            "after {:?} the script ended with {:?} and {:?}",
            kind,
            exit,
            text
        );
    }
    check!(
        domain.fault_count() >= faults + 5,
        "only {} faults were counted",
        domain.fault_count() - faults
    );
    Ok(())
}
