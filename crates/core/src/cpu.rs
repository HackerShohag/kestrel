// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Per-CPU state.
//!
//! Every CPU owns one [`CpuLocal`]. In kernel mode the `GS` base points at
//! it. A task can be preempted and resume on another CPU, so the reference is
//! only handed out together with proof that interrupts are masked
//! ([`local`]). Fields that other CPUs touch are atomics.

use core::arch::asm;
use core::cell::{Cell, UnsafeCell};
use core::mem::offset_of;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use alloc::boxed::Box;

use alloc::sync::Arc;

use crate::arch::gdt::{self, CpuTables};
use crate::arch::{apic, idt, regs};
use crate::irq::VECTOR_RESCHEDULE;
use crate::mm::frame::FrameCache;
use crate::mm::heap::HeapCache;
use crate::mm::vm::VmInner;
use crate::sync::IrqGuard;
use crate::task::{After, Task};

/// Upper bound on CPUs. Sets of CPUs fit in one `u64`.
pub const MAX_CPUS: usize = 64;

/// State owned by one CPU.
///
/// The first fields are read and written by entry assembly through `gs`, so
/// their offsets are fixed by `repr(C)` and exported as constants below.
#[repr(C, align(64))]
pub(crate) struct CpuLocal {
    /// Address of this structure.
    self_ptr: Cell<*const CpuLocal>,
    /// Kernel stack pointer to load on system-call entry.
    pub(crate) kernel_rsp: Cell<u64>,
    /// Scratch slot for the user stack pointer during system-call entry.
    pub(crate) user_rsp: Cell<u64>,
    /// Index of this CPU, dense from 0.
    index: usize,
    /// This CPU's TSS and GDT.
    tables: UnsafeCell<CpuTables>,
    /// Hardware identifier of the CPU's local APIC.
    pub(crate) apic_id: AtomicU32,
    /// Set once the CPU has finished its own initialisation.
    pub(crate) online: AtomicBool,
    /// The running task; the slot owns one strong reference. Null until
    /// tasking starts on this CPU.
    pub(crate) current: Cell<*const Task>,
    /// This CPU's idle task; the slot owns one strong reference, forever.
    pub(crate) idle: Cell<*const Task>,
    /// The task the CPU just switched away from and what to do with it.
    pub(crate) switch_prev: Cell<Option<(Arc<Task>, After)>>,
    /// Set by the timer interrupt when the running task should be preempted.
    pub(crate) need_resched: Cell<bool>,
    /// Counts the moments at which this CPU was seen outside every
    /// critical section that forbids preemption: context switches, idle
    /// passes, and interrupts that found the running task outside one.
    pub(crate) quiescent: AtomicU64,
    /// The user address space loaded on this CPU, kept alive while it is.
    pub(crate) active_vm: Cell<Option<Arc<VmInner>>>,
    /// Number of translation-cache flushes other CPUs have asked for.
    pub(crate) flush_requested: AtomicU64,
    /// Number of those requests that have been served.
    pub(crate) flush_done: AtomicU64,
    /// Tops of the stacks for this CPU's fatal exceptions. Filled in by
    /// the CPU that allocates the area, before this CPU starts.
    ist_tops: Cell<[usize; 3]>,
    /// Free heap objects kept for this CPU.
    pub(crate) heap_cache: HeapCache,
    /// Free frames kept for this CPU.
    pub(crate) frame_cache: FrameCache,
    /// The spin locks this CPU holds, for the lock-order checker.
    #[cfg(debug_assertions)]
    pub(crate) lock_stack: crate::sync::lockdep::LockStack,
}

/// Offset of [`CpuLocal::self_ptr`] from the `GS` base.
pub(crate) const OFFSET_SELF: usize = offset_of!(CpuLocal, self_ptr);
/// Offset of [`CpuLocal::kernel_rsp`] from the `GS` base.
pub(crate) const OFFSET_KERNEL_RSP: usize = offset_of!(CpuLocal, kernel_rsp);
/// Offset of [`CpuLocal::user_rsp`] from the `GS` base.
pub(crate) const OFFSET_USER_RSP: usize = offset_of!(CpuLocal, user_rsp);
/// Offset of [`CpuLocal::index`] from the `GS` base.
pub(crate) const OFFSET_INDEX: usize = offset_of!(CpuLocal, index);
/// Offset of the TSS field `RSP0` from the `GS` base.
pub(crate) const OFFSET_TSS_RSP0: usize = offset_of!(CpuLocal, tables) + gdt::TSS_RSP0_OFFSET;

// SAFETY: the `Cell` and `UnsafeCell` fields are only accessed by the CPU
// that owns the structure, with interrupts masked (enforced by `local`
// requiring an `IrqGuard`) or from entry assembly that runs with interrupts
// masked. The exceptions are `idle` and `ist_tops`, which the boot CPU
// fills in before the owning CPU is started. Everything else reachable from other CPUs is
// atomic or immutable.
unsafe impl Sync for CpuLocal {}

impl CpuLocal {
    const fn new(index: usize) -> Self {
        Self {
            self_ptr: Cell::new(ptr::null()),
            kernel_rsp: Cell::new(0),
            user_rsp: Cell::new(0),
            index,
            tables: UnsafeCell::new(CpuTables::new()),
            apic_id: AtomicU32::new(0),
            online: AtomicBool::new(false),
            current: Cell::new(ptr::null()),
            idle: Cell::new(ptr::null()),
            switch_prev: Cell::new(None),
            need_resched: Cell::new(false),
            quiescent: AtomicU64::new(0),
            active_vm: Cell::new(None),
            flush_requested: AtomicU64::new(0),
            flush_done: AtomicU64::new(0),
            ist_tops: Cell::new([0; 3]),
            heap_cache: HeapCache::new(),
            frame_cache: FrameCache::new(),
            #[cfg(debug_assertions)]
            lock_stack: crate::sync::lockdep::LockStack::new(),
        }
    }

    /// Index of this CPU.
    pub(crate) fn index(&self) -> usize {
        self.index
    }
}

/// The boot CPU's area is a static because it is needed before the heap.
static BSP: CpuLocal = CpuLocal::new(0);

static CPUS: [AtomicPtr<CpuLocal>; MAX_CPUS] =
    [const { AtomicPtr::new(ptr::null_mut()) }; MAX_CPUS];
static REGISTERED: AtomicUsize = AtomicUsize::new(0);
static ONLINE: AtomicUsize = AtomicUsize::new(0);

/// Install `cpu` on the calling CPU: descriptor tables, the shared IDT and
/// the `GS` base.
///
/// # Safety
/// Must run once per CPU, on the CPU that will own `cpu`, with interrupts
/// masked. `ist_tops` as for [`CpuTables::load`].
unsafe fn install(cpu: &'static CpuLocal, ist_tops: [usize; 3]) {
    cpu.self_ptr.set(cpu);
    // SAFETY: `cpu` is `'static` and owned by this CPU alone; the stacks are
    // vouched for by the caller. Loading the tables clears the `GS` base,
    // which is set right after; nothing in between uses it.
    unsafe {
        CpuTables::load(cpu.tables.get(), ist_tops);
        regs::wrmsr(regs::MSR_GS_BASE, ptr::from_ref(cpu) as u64);
        regs::wrmsr(regs::MSR_KERNEL_GS_BASE, 0);
    }
    idt::load();
    crate::arch::user::init_cpu();
}

/// Set up the boot CPU. Runs first thing at entry, before the heap exists.
pub(crate) fn init_bsp() {
    idt::init();
    // SAFETY: called once on the boot CPU with interrupts masked; the stacks
    // are the statics reserved for it.
    unsafe { install(&BSP, gdt::bsp_ist_tops()) };
    CPUS[0].store(ptr::from_ref(&BSP).cast_mut(), Ordering::Release);
    REGISTERED.store(1, Ordering::Release);
    // From here on the checker can reach a per-CPU area.
    crate::sync::lockdep::start();
}

/// Allocate the area for one more CPU. Returns `None` when out of memory or
/// when [`MAX_CPUS`] is reached.
pub(crate) fn allocate() -> Option<&'static CpuLocal> {
    let index = REGISTERED.load(Ordering::Acquire);
    if index >= MAX_CPUS {
        return None;
    }
    // Everything the new CPU needs before its area is installed is
    // prepared here, by a CPU that is fully set up. The new CPU must not
    // allocate or take a lock until then: both rely on the per-CPU area.
    let ist_tops = gdt::alloc_ist_tops()?;
    let cpu: &'static CpuLocal = Box::leak(Box::new(CpuLocal::new(index)));
    cpu.ist_tops.set(ist_tops);
    CPUS[index].store(ptr::from_ref(cpu).cast_mut(), Ordering::Release);
    REGISTERED.store(index + 1, Ordering::Release);
    Some(cpu)
}

/// Set up an application processor with the area allocated for it.
///
/// # Safety
/// Must run once, on the new CPU itself, with interrupts masked, and `cpu`
/// must come from [`allocate`] and be given to no other CPU.
pub(crate) unsafe fn init_ap(cpu: &'static CpuLocal) {
    // SAFETY: forwarded from the caller; `allocate` reserved the stacks
    // for this CPU.
    unsafe { install(cpu, cpu.ist_tops.get()) };
}

/// Turn on the protection features this CPU supports: global pages,
/// supervisor-mode execution and access prevention, and user-mode
/// instruction prevention.
///
/// Access prevention can stay on for good because the core reaches user
/// memory only through the direct map, never through user addresses.
pub(crate) fn enable_protections() {
    let mut cr4 = regs::read_cr4() | regs::CR4_GLOBAL_PAGES;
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
    }
    // SAFETY: each bit is set only if CPUID reports the feature. The kernel
    // maps nothing of its own as user-accessible, so the supervisor-mode
    // restrictions do not affect it.
    unsafe {
        regs::write_cr0(regs::read_cr0() | regs::CR0_WRITE_PROTECT);
        regs::write_cr4(cr4);
    }
}

/// The calling CPU's area. Holding an [`IrqGuard`] proves the caller cannot
/// be moved to another CPU while it uses the reference.
pub(crate) fn local(_irq: &IrqGuard) -> &CpuLocal {
    let cpu: *const CpuLocal;
    // SAFETY: `GS` points at this CPU's area from `install` onwards, and the
    // first field holds the area's own address.
    unsafe {
        asm!("mov {}, gs:[{offset}]", out(reg) cpu, offset = const OFFSET_SELF,
             options(nostack, readonly, preserves_flags));
        &*cpu
    }
}

/// The area of CPU `index`, if that CPU exists.
pub(crate) fn get(index: usize) -> Option<&'static CpuLocal> {
    let cpu = CPUS.get(index)?.load(Ordering::Acquire);
    // SAFETY: non-null entries point at areas that live forever.
    unsafe { cpu.as_ref() }
}

/// Record that the calling CPU is ready to run tasks.
pub(crate) fn mark_online(cpu: &CpuLocal) {
    cpu.online.store(true, Ordering::Release);
    ONLINE.fetch_add(1, Ordering::Release);
}

/// Index of the CPU the caller is running on.
///
/// Unless interrupts are masked the caller may be moved to another CPU right
/// after the call, so treat the result as a hint.
pub fn current_id() -> usize {
    let index: usize;
    // SAFETY: a single instruction reads the index of whichever CPU executes
    // it; `GS` is valid from early boot.
    unsafe {
        asm!("mov {}, gs:[{offset}]", out(reg) index, offset = const OFFSET_INDEX,
             options(nostack, readonly, preserves_flags));
    }
    index
}

/// Interrupt CPU `index` so that it looks for runnable tasks. Scheduling
/// policies call this after queueing a task for another CPU, which may be
/// halted. Does nothing for the calling CPU or one that is not online.
pub fn kick(index: usize) {
    let Some(cpu) = get(index) else {
        return;
    };
    if index != current_id() && cpu.online.load(Ordering::Acquire) {
        apic::send_ipi(cpu.apic_id.load(Ordering::Acquire), VECTOR_RESCHEDULE);
    }
}

/// Number of CPUs that are up and running tasks.
pub fn online_count() -> usize {
    ONLINE.load(Ordering::Acquire)
}

/// Number of CPUs known to the kernel, online or not.
pub fn count() -> usize {
    REGISTERED.load(Ordering::Acquire)
}
