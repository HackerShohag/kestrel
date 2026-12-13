// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Per-CPU state.
//!
//! Every CPU owns one [`CpuLocal`], which the architecture makes reachable
//! through a per-CPU register. A task can be preempted and resume on
//! another CPU, so the reference is only handed out together with proof
//! that interrupts are masked ([`local`]). Fields that other CPUs touch are
//! atomics.

use core::cell::Cell;
use core::mem::offset_of;
use core::ptr;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering};

use alloc::boxed::Box;
use alloc::sync::Arc;

use crate::arch::cpu::ArchCpu;
use crate::arch::{self, intc};
use crate::mm::frame::FrameCache;
use crate::mm::heap::HeapCache;
use crate::mm::vm::VmInner;
use crate::sync::IrqGuard;
use crate::task::{After, Task};

/// Upper bound on CPUs. Sets of CPUs fit in one `u64`.
pub const MAX_CPUS: usize = 64;

/// State owned by one CPU.
#[repr(C, align(64))]
pub(crate) struct CpuLocal {
    /// The architecture's part. It comes first because entry assembly
    /// reaches its fields at fixed offsets from the per-CPU register.
    pub(crate) arch: ArchCpu,
    /// Index of this CPU, dense from 0.
    index: usize,
    /// How the interrupt controller names this CPU: the local APIC
    /// identifier on x86-64, the affinity value on AArch64.
    pub(crate) hw_id: AtomicU64,
    /// Set once the CPU has finished its own initialisation.
    pub(crate) online: AtomicBool,
    /// The running task; the slot owns one strong reference. Null until
    /// tasking starts on this CPU.
    pub(crate) current: Cell<*const Task>,
    /// This CPU's idle task; the slot owns one strong reference, forever.
    pub(crate) idle: Cell<*const Task>,
    /// The same task, for other CPUs to read its CPU time ([`idle_time`]).
    pub(crate) idle_shared: crate::sync::Once<Arc<Task>>,
    /// The task the CPU just switched away from and what to do with it.
    pub(crate) switch_prev: Cell<Option<(Arc<Task>, After)>>,
    /// Set by the timer interrupt when the running task should be preempted.
    pub(crate) need_resched: Cell<bool>,
    /// Counts the moments at which this CPU was seen outside every
    /// critical section that forbids preemption: context switches, idle
    /// passes, and interrupts that found the running task outside one.
    pub(crate) quiescent: AtomicU64,
    /// Interrupts this CPU has taken: a count other CPUs watch to see that
    /// it still answers (a lockup detector).
    pub(crate) interrupts: AtomicU64,
    /// Another CPU asked this one to say where it is (`request_report`).
    pub(crate) report_requested: AtomicBool,
    /// The user address space loaded on this CPU, kept alive while it is.
    pub(crate) active_vm: Cell<Option<Arc<VmInner>>>,
    /// An address space taken off this CPU while it waited for a spin lock,
    /// to be freed at the next point where freeing is safe (see
    /// `mm::vm::serve_flush_while_spinning`).
    pub(crate) released_vm: Cell<Option<Arc<VmInner>>>,
    /// The address spaces whose translations this CPU may still cache,
    /// one per tag (`mm::vm::TAGS`): the space's number and the flush
    /// generation those translations are up to date with.
    pub(crate) tagged: [Cell<(u64, u64)>; crate::mm::vm::TAGS],
    /// The tag to give to the next space that has none here.
    pub(crate) next_tag: Cell<usize>,
    /// Number of translation-cache flushes other CPUs have asked for.
    pub(crate) flush_requested: AtomicU64,
    /// Number of those requests that have been served.
    pub(crate) flush_done: AtomicU64,
    /// The last flush of kernel translations this CPU has done, as
    /// `mm::vm` numbers them.
    pub(crate) kernel_flush_seen: AtomicU64,
    /// Free heap objects kept for this CPU.
    pub(crate) heap_cache: HeapCache,
    /// Free frames kept for this CPU.
    pub(crate) frame_cache: FrameCache,
    /// The spin locks this CPU holds, for the lock-order checker.
    #[cfg(debug_assertions)]
    pub(crate) lock_stack: crate::sync::lockdep::LockStack,
}

// Entry assembly addresses the architecture's fields from the start of the
// area.
const _: () = assert!(offset_of!(CpuLocal, arch) == 0);

// SAFETY: the `Cell` and `UnsafeCell` fields, including those of the
// architecture's part, are only accessed by the CPU that owns the
// structure, with interrupts masked (enforced by `local` requiring an
// `IrqGuard`) or from entry assembly that runs with interrupts masked. The
// exceptions are `idle` and what `arch::cpu::prepare` fills in, which the
// boot CPU writes before the owning CPU is started. Everything else
// reachable from other CPUs is atomic or immutable.
unsafe impl Sync for CpuLocal {}

impl CpuLocal {
    const fn new(index: usize) -> Self {
        Self {
            arch: ArchCpu::new(),
            index,
            hw_id: AtomicU64::new(0),
            online: AtomicBool::new(false),
            current: Cell::new(ptr::null()),
            idle: Cell::new(ptr::null()),
            idle_shared: crate::sync::Once::new(),
            switch_prev: Cell::new(None),
            need_resched: Cell::new(false),
            quiescent: AtomicU64::new(0),
            interrupts: AtomicU64::new(0),
            report_requested: AtomicBool::new(false),
            active_vm: Cell::new(None),
            released_vm: Cell::new(None),
            tagged: [const { Cell::new((0, 0)) }; crate::mm::vm::TAGS],
            next_tag: Cell::new(0),
            flush_requested: AtomicU64::new(0),
            flush_done: AtomicU64::new(0),
            kernel_flush_seen: AtomicU64::new(0),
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

/// Set up the boot CPU. Runs first thing at entry, before the heap exists.
pub(crate) fn init_bsp() {
    arch::cpu::init_boot_early();
    // SAFETY: called once on the boot CPU with interrupts masked.
    unsafe { arch::cpu::install(&BSP, true) };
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
    let cpu: &'static CpuLocal = Box::leak(Box::new(CpuLocal::new(index)));
    // Everything the new CPU needs before its area is installed is
    // prepared here, by a CPU that is fully set up. The new CPU must not
    // allocate or take a lock until then: both rely on the per-CPU area.
    arch::cpu::prepare(cpu)?;
    CPUS[index].store(ptr::from_ref(cpu).cast_mut(), Ordering::Release);
    REGISTERED.store(index + 1, Ordering::Release);
    Some(cpu)
}

/// Set up a CPU other than the boot CPU with the area allocated for it.
///
/// # Safety
/// Must run once, on the new CPU itself, with interrupts masked, and `cpu`
/// must come from [`allocate`] and be given to no other CPU.
pub(crate) unsafe fn init_ap(cpu: &'static CpuLocal) {
    // SAFETY: forwarded from the caller; `allocate` prepared the area.
    unsafe { arch::cpu::install(cpu, false) };
}

/// The calling CPU's area. Holding an [`IrqGuard`] proves the caller cannot
/// be moved to another CPU while it uses the reference.
pub(crate) fn local(_irq: &IrqGuard) -> &CpuLocal {
    // SAFETY: the per-CPU register points at this CPU's area from its
    // installation onwards, and areas live for ever.
    unsafe { &*arch::cpu::local_ptr() }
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
    // SAFETY: as in `local`. If the caller is moved to another CPU between
    // reading the pointer and reading the index, the answer names the CPU
    // it was on a moment ago, which is all a hint promises.
    unsafe { (*arch::cpu::local_ptr()).index }
}

/// How many interrupts CPU `index` has taken, if it is online. A CPU
/// that is sent interrupts ([`kick`]) and whose count does not move has
/// them masked: it is stuck where it cannot be preempted.
pub fn interrupts_taken(index: usize) -> Option<u64> {
    let cpu = get(index)?;
    cpu.online
        .load(Ordering::Acquire)
        .then(|| cpu.interrupts.load(Ordering::Acquire))
}

/// How long CPU `index` has been idle since it started (its idle task's
/// CPU time), if it has started: with the time since, a CPU's load, which
/// a frequency governor works from.
pub fn idle_time(index: usize) -> Option<core::time::Duration> {
    get(index)?.idle_shared.get().map(|idle| idle.cpu_time())
}

/// The hardware id of CPU `index` (its MPIDR affinity on AArch64, its
/// local APIC id on x86-64), if it exists: what the firmware's description
/// of the CPU (the `reg` of its device tree node) names it by.
pub fn hardware_id(index: usize) -> Option<u64> {
    Some(get(index)?.hw_id.load(Ordering::Acquire))
}

/// Ask CPU `index` to print where it is, with an interrupt it cannot
/// mask (a non-maskable interrupt on x86-64), for a CPU that answers no
/// other. False where the architecture has no such interrupt (AArch64:
/// the GIC's pseudo-NMIs are not used) or the CPU is not online.
pub fn request_report(index: usize) -> bool {
    let Some(cpu) = get(index) else {
        return false;
    };
    if !cpu.online.load(Ordering::Acquire) || index == current_id() {
        return false;
    }
    cpu.report_requested.store(true, Ordering::Release);
    intc::send_nmi(cpu.hw_id.load(Ordering::Acquire))
}

/// Non-maskable interrupts that came for a report, since boot.
static REPORTS: AtomicU64 = AtomicU64::new(0);

/// How many CPUs have printed where they were when asked.
pub fn reports_made() -> u64 {
    REPORTS.load(Ordering::Acquire)
}

/// A non-maskable interrupt arrived: whether it was a report another CPU
/// asked for (`request_report`), in which case the caller prints where
/// the CPU was. Counted as an interrupt taken.
#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
pub(crate) fn take_report_request() -> bool {
    let irq = IrqGuard::new();
    let cpu = local(&irq);
    cpu.interrupts.fetch_add(1, Ordering::Release);
    let asked = cpu.report_requested.swap(false, Ordering::AcqRel);
    if asked {
        REPORTS.fetch_add(1, Ordering::Release);
    }
    asked
}

/// Interrupt CPU `index` so that it looks for runnable tasks. Scheduling
/// policies call this after queueing a task for another CPU, which may be
/// halted. Does nothing for the calling CPU or one that is not online.
pub fn kick(index: usize) {
    let Some(cpu) = get(index) else {
        return;
    };
    if index != current_id() && cpu.online.load(Ordering::Acquire) {
        intc::send_ipi(cpu.hw_id.load(Ordering::Acquire), intc::RESCHEDULE);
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

/// Number of CPUs the firmware describes as usable.
pub fn present_count() -> usize {
    arch::platform_cpu_count()
}
