// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The x86-64 part of the per-CPU area and of bringing a CPU up.
//!
//! In kernel mode the `GS` base points at the CPU's [`CpuLocal`], whose
//! first field is the [`ArchCpu`] below. Entry assembly reaches its fields
//! through `gs` at the offsets exported here.

use core::arch::asm;
use core::cell::{Cell, UnsafeCell};
use core::mem::offset_of;
use core::ptr;
use core::sync::atomic::{AtomicBool, Ordering};

use super::gdt::{self, CpuTables};
use super::{idt, regs, user};
use crate::cpu::CpuLocal;

/// What x86-64 keeps per CPU.
#[repr(C)]
pub(crate) struct ArchCpu {
    /// Address of the `CpuLocal` this is part of.
    self_ptr: Cell<*const CpuLocal>,
    /// Kernel stack pointer to load on system-call entry.
    pub(crate) kernel_rsp: Cell<u64>,
    /// Scratch slot for the user stack pointer during system-call entry.
    pub(crate) user_rsp: Cell<u64>,
    /// This CPU's TSS and GDT.
    tables: UnsafeCell<CpuTables>,
    /// Tops of the stacks for this CPU's fatal exceptions. Filled in by
    /// the CPU that allocates the area, before this CPU starts.
    ist_tops: Cell<[usize; 3]>,
    /// With FSGSBASE: the user `FS` and `GS` bases this CPU's registers
    /// hold, so that entering a program writes them only when they differ.
    pub(crate) user_fs_base: Cell<u64>,
    pub(crate) user_gs_base: Cell<u64>,
}

/// Offset of [`ArchCpu::self_ptr`] from the `GS` base.
pub(crate) const OFFSET_SELF: usize = offset_of!(ArchCpu, self_ptr);
/// Offset of [`ArchCpu::kernel_rsp`] from the `GS` base.
pub(crate) const OFFSET_KERNEL_RSP: usize = offset_of!(ArchCpu, kernel_rsp);
/// Offset of [`ArchCpu::user_rsp`] from the `GS` base.
pub(crate) const OFFSET_USER_RSP: usize = offset_of!(ArchCpu, user_rsp);
/// Offset of the TSS field `RSP0` from the `GS` base.
pub(crate) const OFFSET_TSS_RSP0: usize = offset_of!(ArchCpu, tables) + gdt::TSS_RSP0_OFFSET;

impl ArchCpu {
    pub(crate) const fn new() -> Self {
        Self {
            self_ptr: Cell::new(ptr::null()),
            kernel_rsp: Cell::new(0),
            user_rsp: Cell::new(0),
            tables: UnsafeCell::new(CpuTables::new()),
            ist_tops: Cell::new([0; 3]),
            user_fs_base: Cell::new(0),
            user_gs_base: Cell::new(0),
        }
    }
}

/// What has to exist before the first CPU installs its area: the shared
/// interrupt descriptor table.
pub(crate) fn init_boot_early() {
    idt::init();
}

/// Reserve what a CPU needs before its area is installed. Called by a CPU
/// that is fully set up, on behalf of one that has not started.
pub(crate) fn prepare(cpu: &CpuLocal) -> Option<()> {
    cpu.arch.ist_tops.set(gdt::alloc_ist_tops()?);
    Some(())
}

/// Install `cpu` on the calling CPU: descriptor tables, the shared IDT, the
/// `GS` base and the system-call entry.
///
/// # Safety
/// Must run once per CPU, on the CPU that will own `cpu`, with interrupts
/// masked. For a CPU other than the boot CPU, [`prepare`] must have run.
pub(crate) unsafe fn install(cpu: &'static CpuLocal, boot: bool) {
    let ist_tops = if boot {
        gdt::bsp_ist_tops()
    } else {
        cpu.arch.ist_tops.get()
    };
    cpu.arch.self_ptr.set(cpu);
    // SAFETY: `cpu` is `'static` and owned by this CPU alone; the stacks are
    // the statics of the boot CPU or the ones `prepare` reserved. Loading
    // the tables clears the `GS` base, which is set right after; nothing in
    // between uses it.
    unsafe {
        CpuTables::load(cpu.arch.tables.get(), ist_tops, ptr::from_ref(cpu) as u64);
        regs::wrmsr(regs::MSR_GS_BASE, ptr::from_ref(cpu) as u64);
        regs::wrmsr(regs::MSR_KERNEL_GS_BASE, 0);
    }
    idt::load();
    user::init_cpu();
}

/// The calling CPU's area.
pub(crate) fn local_ptr() -> *const CpuLocal {
    let cpu: *const CpuLocal;
    // SAFETY: `GS` points at this CPU's area from `install` onwards, and the
    // first field holds the area's own address.
    unsafe {
        asm!("mov {}, gs:[{offset}]", out(reg) cpu, offset = const OFFSET_SELF,
             options(nostack, readonly, preserves_flags));
    }
    cpu
}

/// Whether protection keys for supervisor pages (PKS) are on. Decided by
/// the boot CPU; the others follow it.
static PROTECTION_KEYS: AtomicBool = AtomicBool::new(false);

/// Whether protection keys for kernel pages are on.
pub(crate) fn protection_keys() -> bool {
    PROTECTION_KEYS.load(Ordering::Relaxed)
}

/// Whether `RDFSBASE` and its kin are on (FSGSBASE), for the kernel and
/// for programs. Decided by the boot CPU; every other CPU has to follow.
static FSGSBASE: AtomicBool = AtomicBool::new(false);

pub(crate) fn fsgsbase() -> bool {
    FSGSBASE.load(Ordering::Relaxed)
}

/// Whether translations are tagged by address space (PCIDs), so that a
/// switch need not drop them. Decided by the boot CPU like FSGSBASE.
static PCID: AtomicBool = AtomicBool::new(false);

pub(crate) fn pcid() -> bool {
    PCID.load(Ordering::Relaxed)
}

/// Turn on the protection features this CPU supports: global pages,
/// supervisor-mode execution and access prevention, user-mode instruction
/// prevention, and protection keys for supervisor pages. Also FSGSBASE,
/// which is no protection but is decided the same way.
///
/// Access prevention can stay on for good because the core reaches user
/// memory only through the direct map, never through user addresses.
pub(crate) fn enable_protections() {
    // Control-flow enforcement stays off whatever the firmware left: its
    // exception is one of `trap::STRAY`.
    let mut cr4 = (regs::read_cr4() | regs::CR4_GLOBAL_PAGES) & !regs::CR4_CET;
    let boot = crate::cpu::online_count() == 0;
    // PCIDs can be turned on only while CR3 names PCID 0, as the kernel's
    // tables do here.
    let has_pcid = regs::cpuid(1, 0).ecx & (1 << 17) != 0;
    if boot {
        PCID.store(has_pcid, Ordering::Relaxed);
    } else if pcid() && !has_pcid {
        panic!("this CPU lacks PCIDs, which the boot CPU has");
    }
    if pcid() {
        cr4 |= regs::CR4_PCIDE;
    }
    if regs::cpuid_max() >= 7 {
        let features = regs::cpuid(7, 0);
        if features.ebx & (1 << 7) != 0 {
            cr4 |= regs::CR4_SMEP;
        }
        if features.ebx & (1 << 20) != 0 {
            cr4 |= regs::CR4_SMAP;
        }
        if features.ecx & (1 << 2) != 0 {
            cr4 |= regs::CR4_UMIP;
        }
        // The boot CPU runs first, before any other CPU reads the flags.
        if features.ecx & (1 << 31) != 0 && (boot || protection_keys()) {
            cr4 |= regs::CR4_PKS;
            PROTECTION_KEYS.store(true, Ordering::Relaxed);
        }
        let has_fsgsbase = features.ebx & 1 != 0;
        if boot {
            FSGSBASE.store(has_fsgsbase, Ordering::Relaxed);
        } else if fsgsbase() && !has_fsgsbase {
            // The entry code would fault on this CPU only.
            panic!("this CPU lacks FSGSBASE, which the boot CPU has");
        }
        if fsgsbase() {
            cr4 |= regs::CR4_FSGSBASE;
        }
    }
    // SAFETY: each bit is set only if CPUID reports the feature. The kernel
    // maps nothing of its own as user-accessible, so the supervisor-mode
    // restrictions do not affect it. Alignment checking goes off (so that
    // no alignment-check exception can happen, see `trap::STRAY`), which
    // only removes faults.
    unsafe {
        regs::write_cr0((regs::read_cr0() | regs::CR0_WRITE_PROTECT) & !regs::CR0_ALIGNMENT_MASK);
        regs::write_cr4(cr4);
    }
    set_key_rights(0);
}

/// Give this CPU the access rights `rights` to the protection keys of
/// supervisor pages: two bits per key, access disable and write disable,
/// key 0 lowest. Without protection keys this does nothing.
pub(crate) fn set_key_rights(rights: u32) {
    if protection_keys() {
        // SAFETY: the MSR exists because PKS is on. Taking rights away only
        // makes accesses fault; the core decides which keys are closed.
        unsafe { regs::wrmsr(regs::MSR_PKRS, u64::from(rights)) }
    }
}
