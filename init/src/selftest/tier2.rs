// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for Tier 2: a domain that is a program of its own, running
//! at user privilege (`usr/selftest`). The faults in this file are
//! deliberate.

use alloc::string::String;
use alloc::sync::Arc;
use core::time::Duration;

use kestrel_domain::{DomainError, Policy, Supervisor, Tier2};

use super::wait_until;

/// The program, built by `xtask` and embedded in the kernel image. Empty
/// when the kernel was built without `xtask`.
static IMAGE: &[u8] = include_bytes!(env!("KESTREL_TIER2_IMAGE"));

/// The operations the program serves (see `usr/selftest/src/main.rs`).
mod op {
    pub const ADD: u64 = 1;
    pub const CHECKSUM: u64 = 2;
    pub const WRITE_NULL: u64 = 3;
    pub const SPIN: u64 = 4;
    pub const READ_KERNEL: u64 = 5;
    pub const LOG: u64 = 6;
    pub const PRIVILEGED: u64 = 7;
    pub const COUNT: u64 = 8;
    pub const EXIT: u64 = 9;
}

fn start(name: &str) -> Result<Option<Arc<Tier2>>, String> {
    if IMAGE.is_empty() {
        kestrel_core::kprintln!(
            "        (no Tier 2 program built into this kernel; not exercised)"
        );
        return Ok(None);
    }
    Tier2::start(name, IMAGE)
        .map(Some)
        .map_err(|error| alloc::format!("the program did not start: {error:?}"))
}

fn word(domain: &Tier2, request: [u64; 4]) -> Result<u64, DomainError> {
    domain.call(request, &[]).map(|(reply, _)| reply[0])
}

pub fn a_program_serves_requests() -> Result<(), String> {
    let Some(domain) = start("tier2 test")? else {
        return Ok(());
    };
    check!(
        matches!(word(&domain, [op::ADD, 40, 2, 0]), Ok(42)),
        "the program cannot add"
    );
    // Bulk data both ways through the mailbox.
    let data: alloc::vec::Vec<u8> = (1..=100).collect();
    let (reply, back) = domain
        .call([op::CHECKSUM, 100, 0, 0], &data)
        .map_err(|error| alloc::format!("{error:?}"))?;
    check!(
        reply[0] == 5050 && reply[1] == 100,
        "the checksum is {:?}",
        reply
    );
    check!(
        back.first() == Some(&100) && back.last() == Some(&1),
        "the mailbox did not come back reversed"
    );
    check!(
        matches!(word(&domain, [op::LOG, 0, 0, 0]), Ok(0)),
        "logging failed"
    );
    check!(
        matches!(word(&domain, [99, 0, 0, 0]), Ok(u64::MAX)),
        "an unknown request was not refused"
    );
    // Too much data is the caller's mistake: refused, and the program is
    // untouched (it does not count it as a request).
    let too_much = alloc::vec![0u8; 4097];
    check!(
        matches!(
            domain.call([op::CHECKSUM, 4097, 0, 0], &too_much),
            Err(DomainError::Refused(_))
        ) && domain.is_alive(),
        "an oversized request was not refused cleanly"
    );
    let count = word(&domain, [op::COUNT, 0, 0, 0]);
    check!(
        matches!(count, Ok(5)),
        "the program counted {:?} requests",
        count
    );
    Ok(())
}

pub fn its_faults_are_contained() -> Result<(), String> {
    let Some(domain) = start("tier2 faults")? else {
        return Ok(());
    };
    // An address in the kernel: the code of this very function.
    let kernel = its_faults_are_contained as *const () as usize as u64;
    let frames_before = kestrel_mem::report().uncommitted_frames();
    for (what, request) in [
        ("a write through a null pointer", [op::WRITE_NULL, 7, 0, 0]),
        (
            "a read of the kernel's memory",
            [op::READ_KERNEL, kernel, 0, 0],
        ),
        ("a privileged instruction", [op::PRIVILEGED, 0, 0, 0]),
        ("exiting", [op::EXIT, 3, 0, 0]),
    ] {
        let _ = word(&domain, [op::ADD, 1, 1, 0]);
        let outcome = word(&domain, request);
        check!(
            matches!(outcome, Err(DomainError::Fault(_))),
            "{} was not a fault: {:?}",
            what,
            outcome
        );
        check!(!domain.is_alive(), "the program survived {}", what);
        check!(
            matches!(word(&domain, [op::ADD, 1, 1, 0]), Err(DomainError::Dead)),
            "a dead program answered after {}",
            what
        );
        domain
            .restart()
            .map_err(|error| alloc::format!("{error:?}"))?;
        // A restart begins from nothing: the request count is 1 again.
        check!(
            matches!(word(&domain, [op::COUNT, 0, 0, 0]), Ok(1)),
            "the restarted program kept its state after {}",
            what
        );
    }
    check!(
        domain.fault_count() == 4,
        "{} faults were counted",
        domain.fault_count()
    );
    check!(
        domain
            .last_fault()
            .is_some_and(|message| message.contains("exited with code 0x3")),
        "the last fault says: {:?}",
        domain.last_fault()
    );
    // Many restarts leave no memory behind.
    for _ in 0..20 {
        let _ = word(&domain, [op::WRITE_NULL, 0, 0, 0]);
        domain
            .restart()
            .map_err(|error| alloc::format!("{error:?}"))?;
    }
    drop(domain);
    let frames_after = kestrel_mem::report().uncommitted_frames();
    check!(
        frames_after + 16 >= frames_before,
        "{} frames did not come back after 24 restarts",
        frames_before as isize - frames_after as isize
    );
    Ok(())
}

pub fn a_hang_is_stopped() -> Result<(), String> {
    let Some(domain) = start("tier2 hang")? else {
        return Ok(());
    };
    let supervisor = Supervisor::start(Duration::from_millis(2)).ok_or("no supervisor")?;
    supervisor.watch(
        &domain,
        Policy {
            deadline: Some(Duration::from_millis(20)),
            max_restarts: 5,
            window: Duration::from_secs(60),
        },
    );
    let outcome = word(&domain, [op::SPIN, 0, 0, 0]);
    check!(
        matches!(&outcome, Err(DomainError::Fault(fault)) if fault.message().contains("deadline")),
        "the spinning program was not stopped: {:?}",
        outcome
    );
    let back = wait_until(Duration::from_secs(5), || domain.is_alive());
    check!(back, "the supervisor did not restart the program");
    check!(
        matches!(word(&domain, [op::ADD, 2, 3, 0]), Ok(5)),
        "the restarted program does not work"
    );
    check!(supervisor.stats().stopped == 1, "{:?}", supervisor.stats());
    Ok(())
}
