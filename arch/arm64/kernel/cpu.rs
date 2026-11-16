// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The AArch64 part of the per-CPU area and of bringing a CPU up.
//!
//! In kernel mode `TPIDR_EL1` holds the address of the CPU's [`CpuLocal`],
//! whose first field is the [`ArchCpu`] below. Entry assembly reaches its
//! fields through that register at the offsets exported here.

use core::cell::Cell;
use core::mem::offset_of;
use core::ptr;

use super::regs;
use crate::cpu::CpuLocal;
use crate::mm::{PAGE_SIZE, frame, phys_to_virt};

/// Frame-pool order of the stack for synchronous exceptions: 16 KiB.
const EXCEPTION_STACK_ORDER: usize = 2;
const EXCEPTION_STACK_SIZE: usize = PAGE_SIZE << EXCEPTION_STACK_ORDER;

/// What AArch64 keeps per CPU.
#[repr(C)]
pub(crate) struct ArchCpu {
    /// Top of the stack on which this CPU handles synchronous exceptions
    /// taken in kernel mode. Having one is what turns a kernel stack
    /// overflow into a panic: the exception handler cannot run on the
    /// stack that just overflowed.
    exception_stack: Cell<usize>,
    /// Interval of the periodic tick in timer counts, or 0 when the timer
    /// is used for single deadlines.
    pub(crate) timer_period: Cell<u64>,
}

/// Offset of [`ArchCpu::exception_stack`] from the per-CPU pointer.
pub(crate) const OFFSET_EXCEPTION_STACK: usize = offset_of!(ArchCpu, exception_stack);

/// The boot CPU's exception stack, needed before there is a frame pool.
#[repr(C, align(16))]
struct BootExceptionStack(core::cell::UnsafeCell<[u8; EXCEPTION_STACK_SIZE]>);

// SAFETY: only the boot CPU's exception entry code uses the bytes, as a
// stack; Rust code takes nothing but the address.
unsafe impl Sync for BootExceptionStack {}

static BOOT_EXCEPTION_STACK: BootExceptionStack =
    BootExceptionStack(core::cell::UnsafeCell::new([0; EXCEPTION_STACK_SIZE]));

impl ArchCpu {
    pub(crate) const fn new() -> Self {
        Self {
            exception_stack: Cell::new(0),
            timer_period: Cell::new(0),
        }
    }
}

/// Nothing has to exist before the first CPU installs its area.
pub(crate) fn init_boot_early() {}

/// Reserve what a CPU needs before its area is installed. Called by a CPU
/// that is fully set up, on behalf of one that has not started.
pub(crate) fn prepare(cpu: &CpuLocal) -> Option<()> {
    let stack = phys_to_virt(frame::alloc(EXCEPTION_STACK_ORDER)?);
    cpu.arch.exception_stack.set(stack + EXCEPTION_STACK_SIZE);
    Some(())
}

/// Install `cpu` on the calling CPU: the per-CPU pointer and the exception
/// vectors.
///
/// # Safety
/// Must run once per CPU, on the CPU that will own `cpu`, with interrupts
/// masked. For a CPU other than the boot CPU, [`prepare`] must have run.
pub(crate) unsafe fn install(cpu: &'static CpuLocal, boot: bool) {
    if boot {
        let base = BOOT_EXCEPTION_STACK.0.get() as usize;
        cpu.arch.exception_stack.set(base + EXCEPTION_STACK_SIZE);
    }
    // SAFETY: `cpu` is `'static` and owned by this CPU alone, and its
    // exception stack is set (above or by `prepare`), which is all the
    // vectors need.
    unsafe {
        regs::write_tpidr_el1(ptr::from_ref(cpu) as u64);
        regs::write_vbar_el1(super::trap::vectors());
    }
    regs::isb();
}

/// The calling CPU's area.
pub(crate) fn local_ptr() -> *const CpuLocal {
    regs::read_tpidr_el1() as *const CpuLocal
}

/// Turn on the protection this CPU supports beyond what the page tables
/// say: privileged access never, which stops kernel code from reaching
/// user pages through user addresses.
///
/// It can stay on for good because the core reaches user memory only
/// through the direct map, never through user addresses.
pub(crate) fn enable_protections() {
    const PAN_FIELD: u64 = 0xF << 20;
    /// "Set PAN on exception entry" is the meaning of this bit being clear.
    const SCTLR_SPAN: u64 = 1 << 23;
    if regs::read_id_aa64mmfr1_el1() & PAN_FIELD == 0 {
        return;
    }
    // SAFETY: the feature register reports the PAN bit. Clearing SPAN
    // makes exceptions set it; the instruction, `msr pan, #1` by its
    // encoding, sets it now. The kernel maps nothing of its own as
    // user-accessible, so the restriction does not affect it.
    unsafe {
        regs::write_sctlr_el1(regs::read_sctlr_el1() & !SCTLR_SPAN);
        core::arch::asm!(".inst 0xd500419f", options(nomem, nostack, preserves_flags));
    }
    regs::isb();
}
