// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Qualcomm's secure channel manager (SCM): calls into the firmware in the
//! secure world, as Linux's `qcom_scm` makes them on 64-bit Arm.
//!
//! A call is a secure monitor call with the Arm SMC calling convention's
//! function identifier (service and command of Qualcomm's), an argument
//! description in x1 and up to four arguments in x2 to x5. Qualcomm's
//! firmware wants x6 zero, and may answer "interrupted": then the call is
//! repeated with function identifier 1 and the x6 it returned, until it
//! finishes. Which convention the firmware speaks (64-bit, 32-bit, or the
//! older one the core does not support) is asked once.
//!
//! Some firmware calls take physical addresses of buffers the firmware
//! reads or writes, or hand memory to other parts of the system: with any
//! call open to it, safe code could corrupt memory. So there is no general
//! call; each one the core makes has a function of its own here, with the
//! arguments checked.

use core::arch::asm;

use crate::sync::Once;

const SMCCC_FAST_CALL: u64 = 1 << 31;
const SMCCC_64: u64 = 1 << 30;
const SMCCC_OWNER_SIP: u64 = 2 << 24;
/// The firmware was interrupted and wants the call repeated.
const INTERRUPTED: u64 = 1;

const SVC_INFO: u64 = 0x06;
const INFO_IS_CALL_AVAIL: u64 = 0x01;
const SVC_SMMU_PROGRAM: u64 = 0x15;
const SMMU_CONFIG_ERRATA1: u64 = 0x03;
const SMMU_CONFIG_ERRATA1_CLIENT_ALL: u64 = 0x02;

/// Which calling convention the firmware speaks.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Convention {
    Arm64,
    Arm32,
    /// The older one, which needs a buffer for its arguments: not used.
    Legacy,
}

static CONVENTION: Once<Convention> = Once::new();

/// Service `service`, command `command`: the low bits of a function
/// identifier.
const fn function(service: u64, command: u64) -> u64 {
    service << 8 | command
}

/// Make a call with `args` (at most four values): a fast one, which the
/// firmware finishes at once, or a standard one. Returns the four result
/// registers.
///
/// # Safety
/// The call must be one of those this module makes: a request whose
/// effects the kernel can live with and that names no memory.
unsafe fn call(
    convention: Convention,
    fast: bool,
    service: u64,
    command: u64,
    args: &[u64],
) -> [u64; 4] {
    assert!(
        args.len() <= 4,
        "SCM calls take at most four arguments here"
    );
    let width = if convention == Convention::Arm64 {
        SMCCC_64
    } else {
        0
    };
    let kind = if fast { SMCCC_FAST_CALL } else { 0 };
    let mut x0 = kind | width | SMCCC_OWNER_SIP | function(service, command);
    let narrow = |value: u64| {
        if width == 0 {
            value & 0xFFFF_FFFF
        } else {
            value
        }
    };
    let arg = |index: usize| args.get(index).copied().map_or(0, narrow);
    // The argument description: their number, all of them values.
    let x1 = args.len() as u64;
    let (x2, x3, x4, x5) = (arg(0), arg(1), arg(2), arg(3));
    let mut x6 = 0u64;
    loop {
        let (r0, r1, r2, r3, r6): (u64, u64, u64, u64, u64);
        // SAFETY: forwarded from the caller. The calling convention lets
        // the firmware change x0 to x17, all declared as clobbered.
        unsafe {
            asm!(
                "smc #0",
                inout("x0") x0 => r0,
                inout("x1") x1 => r1,
                inout("x2") x2 => r2,
                inout("x3") x3 => r3,
                inout("x4") x4 => _,
                inout("x5") x5 => _,
                inout("x6") x6 => r6,
                inout("x7") 0u64 => _,
                clobber_abi("C"),
                options(nostack),
            );
        }
        if r0 != INTERRUPTED {
            return [r0, r1, r2, r3];
        }
        x0 = INTERRUPTED;
        x6 = r6;
    }
}

/// Whether the device tree has the SCM.
fn present() -> bool {
    crate::boot::device_tree().is_some_and(|tree| {
        tree.compatible("qcom,scm")
            .is_some_and(|node| node.is_enabled())
    })
}

/// The firmware's calling convention: the 64-bit one if it answers the
/// question whether it has the call that asks, else the 32-bit one if it
/// does, else the old one (Linux's `__get_convention`).
fn convention() -> Option<Convention> {
    if !present() {
        return None;
    }
    let convention = *CONVENTION.call_once(|| {
        let asking = SMCCC_OWNER_SIP | function(SVC_INFO, INFO_IS_CALL_AVAIL);
        let found = [Convention::Arm64, Convention::Arm32]
            .into_iter()
            .find(|&convention| {
                // SAFETY: asking whether a call exists changes nothing.
                let result =
                    unsafe { call(convention, true, SVC_INFO, INFO_IS_CALL_AVAIL, &[asking]) };
                result[0] == 0 && result[1] == 1
            })
            .unwrap_or(Convention::Legacy);
        crate::info!("SCM: firmware calling convention {:?}", found);
        found
    });
    (convention != Convention::Legacy).then_some(convention)
}

/// Whether the firmware has service `service`'s command `command`: a
/// standard call, as in Linux. An answer other than yes or no (busy, or
/// asking to wait) counts as no.
fn available(convention: Convention, service: u64, command: u64) -> bool {
    let asking = SMCCC_OWNER_SIP | function(service, command);
    // SAFETY: asking whether a call exists changes nothing.
    let result = unsafe { call(convention, false, SVC_INFO, INFO_IS_CALL_AVAIL, &[asking]) };
    result[0] == 0 && result[1] == 1
}

/// Turn the MMU-500's wait-for-safe logic on or off for every client
/// (Linux's `qcom_scm_qsmmu500_wait_safe_toggle`). On the SDM845 it slows
/// down devices that are not real-time, USB and UFS among them, and Linux
/// turns it off. False if the firmware lacks the call or refuses.
pub(crate) fn smmu_wait_safe(enable: bool) -> bool {
    let Some(convention) = convention() else {
        return false;
    };
    if !available(convention, SVC_SMMU_PROGRAM, SMMU_CONFIG_ERRATA1) {
        return false;
    }
    // SAFETY: the call names no memory; it changes how the SMMU orders
    // its clients' requests, not where they go.
    let result = unsafe {
        call(
            convention,
            true,
            SVC_SMMU_PROGRAM,
            SMMU_CONFIG_ERRATA1,
            &[SMMU_CONFIG_ERRATA1_CLIENT_ALL, u64::from(enable)],
        )
    };
    result[0] == 0
}
