// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Starting the other processors.
//!
//! The firmware starts a processor on request (PSCI `CPU_ON`): it begins
//! at a physical address of the kernel's choosing with the MMU off, like
//! the boot processor did. `secondary_start` in `boot.rs` turns the MMU on
//! with the entry code's tables, switches to the kernel's own, and calls
//! [`secondary_entry`] on the stack and with the argument left here.

use core::arch::asm;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;

use super::{fpu, intc};
use crate::cpu::{self, CpuLocal};
use crate::{task, time};

/// PSCI function: start a processor (64-bit calling convention).
const CPU_ON: u64 = 0xC400_0003;
/// PSCI function: restart the machine.
const SYSTEM_RESET: u64 = 0x8400_0009;

/// Physical address of the kernel's top-level table, for `secondary_start`.
pub(crate) static KERNEL_ROOT: AtomicU64 = AtomicU64::new(0);
/// Stack top for the processor being started.
pub(crate) static SECONDARY_STACK: AtomicUsize = AtomicUsize::new(0);
/// Argument for [`secondary_entry`]: the processor's per-CPU area.
pub(crate) static SECONDARY_ARG: AtomicUsize = AtomicUsize::new(0);

unsafe extern "C" {
    static secondary_start: u8;
}

/// Remember the kernel's top-level table for processors started later.
pub(crate) fn set_kernel_root(root: usize) {
    KERNEL_ROOT.store(root as u64, Ordering::Release);
}

/// How the firmware is called.
#[derive(Clone, Copy, PartialEq)]
enum Conduit {
    /// Secure monitor call: firmware in EL3.
    Smc,
    /// Hypervisor call: firmware in EL2, or an emulator.
    Hvc,
}

/// Call firmware function `function` with three arguments.
///
/// # Safety
/// `conduit` must be the one the device tree names; the function and its
/// arguments must be a request the kernel can live with.
unsafe fn firmware_call(conduit: Conduit, function: u64, a: u64, b: u64, c: u64) -> i64 {
    let result: i64;
    // SAFETY: forwarded from the caller. The calling convention lets the
    // firmware change the argument registers and the temporaries, all of
    // which are declared as clobbered.
    unsafe {
        match conduit {
            Conduit::Smc => asm!("smc #0", inout("x0") function => result, inout("x1") a => _,
                inout("x2") b => _, inout("x3") c => _, clobber_abi("C"), options(nostack)),
            Conduit::Hvc => asm!("hvc #0", inout("x0") function => result, inout("x1") a => _,
                inout("x2") b => _, inout("x3") c => _, clobber_abi("C"), options(nostack)),
        }
    }
    result
}

/// How the device tree says the firmware is called, if it has the power
/// interface at all.
fn conduit() -> Option<Conduit> {
    let tree = crate::boot::device_tree()?;
    match tree.find("/psci")?.string("method")? {
        "smc" => Some(Conduit::Smc),
        "hvc" => Some(Conduit::Hvc),
        _ => None,
    }
}

/// Ask the firmware to restart the machine. Returns if it cannot be
/// asked or does not comply.
pub(crate) fn reset_machine() {
    if let Some(conduit) = conduit() {
        // SAFETY: the conduit comes from the device tree. A restart ends
        // everything; the caller wants exactly that.
        unsafe { firmware_call(conduit, SYSTEM_RESET, 0, 0, 0) };
    }
}

fn spin_until(limit: Duration, done: impl Fn() -> bool) -> bool {
    let start = time::now();
    while !done() {
        if time::now() - start > limit {
            return false;
        }
        core::hint::spin_loop();
    }
    true
}

/// Start the processor with affinity value `hardware_id` and wait until it
/// reports in.
fn start_cpu(conduit: Conduit, hardware_id: u64) -> bool {
    let Some(cpu) = cpu::allocate() else {
        return false;
    };
    cpu.hw_id.store(hardware_id, Ordering::Release);
    // The processor starts on the stack of its idle task.
    let Some(stack_top) = task::prepare_idle(cpu) else {
        return false;
    };
    SECONDARY_STACK.store(stack_top, Ordering::Release);
    SECONDARY_ARG.store(core::ptr::from_ref(cpu) as usize, Ordering::Release);

    let entry = super::image_phys(&raw const secondary_start as usize);
    // SAFETY: the conduit comes from the device tree. The entry point is
    // the physical address of `secondary_start`, which expects exactly
    // the state the firmware starts a processor in. Processors are
    // started one at a time, so the stack and the argument above are
    // read by this one only.
    let status = unsafe { firmware_call(conduit, CPU_ON, hardware_id, entry as u64, 0) };
    if status != 0 {
        crate::warn!("the firmware refused to start a processor: status {status}");
        return false;
    }
    spin_until(Duration::from_secs(1), || {
        cpu.online.load(Ordering::Acquire)
    })
}

/// Start every processor the device tree lists other than the caller.
pub(crate) fn boot_secondaries() {
    let Some(tree) = crate::boot::device_tree() else {
        return;
    };
    let Some(cpus) = tree.find("/cpus") else {
        return;
    };
    let own_id = intc::hardware_id();
    let mut others = cpus
        .children()
        .filter(|node| node.string("device_type") == Some("cpu") && node.is_enabled())
        .filter_map(|node| node.reg().next())
        .map(|(id, _)| id)
        .filter(|&id| id != own_id)
        .peekable();
    if others.peek().is_none() {
        return;
    }
    let Some(conduit) = conduit() else {
        crate::warn!("no firmware interface for starting processors; running on one CPU");
        return;
    };
    for id in others {
        if !start_cpu(conduit, id) {
            crate::warn!("processor {:#x} did not start", id);
        }
    }
}

/// First Rust code of a processor other than the boot processor. Runs on
/// the stack and with the argument that `start_cpu` left, on the kernel's
/// tables, with interrupts masked.
pub(crate) extern "C" fn secondary_entry(cpu: &'static CpuLocal) -> ! {
    // SAFETY: this is the processor `cpu` was allocated for, running once,
    // with interrupts masked. Nothing uses user addresses here, so the
    // entry code's identity mapping can go.
    unsafe {
        cpu::init_ap(cpu);
        super::clear_user_root();
    }
    super::cpu::enable_protections();
    fpu::init_cpu();
    let hardware_id = intc::init_cpu();
    assert!(
        hardware_id == cpu.hw_id.load(Ordering::Acquire),
        "processor started with an unexpected affinity value"
    );
    time::start_tick();
    cpu::mark_online(cpu);
    task::run_idle(cpu)
}
