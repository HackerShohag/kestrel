// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! AArch64 support.
//!
//! The kernel runs in EL1 with a 48-bit address space split in two: the
//! kernel's tables translate the upper half (`TTBR1_EL1`), a user address
//! space the lower (`TTBR0_EL1`). The machine is described by a device
//! tree; the interrupt controller is a GIC version 3, the clock the
//! generic timer, and other CPUs are started through PSCI.

use core::arch::asm;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

pub(crate) mod boot;
pub(crate) mod context;
pub(crate) mod cpu;
pub(crate) mod fpu;
pub(crate) mod intc;
pub(crate) mod iommu;
pub(crate) mod regs;
pub(crate) mod scm;
pub(crate) mod serial;
pub(crate) mod smmuv2;
pub(crate) mod smmuv3;
pub(crate) mod smp;
pub(crate) mod timer;
pub mod trap;
pub mod user;

pub(crate) use boot::{init_platform, platform_cpu_count};

/// Protection keys for kernel pages: this port has none (the permission
/// overlays of Armv8.9 are not used).
pub(crate) fn protection_keys() -> bool {
    false
}

/// Without protection keys there are no rights to set.
pub(crate) fn set_key_rights(_rights: u32) {}

/// No low memory is set aside: nothing on this architecture needs it.
pub(crate) const LOW_MEMORY_RESERVED: usize = 0;

/// The two halves of the address space have separate tables, so a user
/// address space carries nothing of the kernel's.
pub(crate) const USER_SHARES_KERNEL_TABLES: bool = false;

/// The direct map covers RAM only. Device registers lie between the RAM
/// ranges and must not be mapped as ordinary memory, which the CPU may
/// read ahead of the program.
pub(crate) const DIRECT_MAP_RAM_ONLY: bool = true;

/// The interrupt mask bit in `DAIF`.
const DAIF_IRQ: u64 = 1 << 7;

/// Mask interrupts on this CPU and say whether they were enabled.
pub(crate) fn irq_disable_save() -> bool {
    let flags: u64;
    // SAFETY: reads the interrupt mask and sets it; masking interrupts
    // cannot violate memory safety.
    unsafe {
        asm!("mrs {flags}, daif", "msr daifset, #2", flags = out(reg) flags,
             options(nostack, preserves_flags));
    }
    flags & DAIF_IRQ == 0
}

/// Enable interrupts on this CPU.
///
/// To the compiler this and [`irq_disable_save`] may use any memory (no
/// `nomem`): what is done with interrupts masked must not be moved out from
/// between them, where an interrupt would see half of it.
pub(crate) fn irq_enable() {
    // SAFETY: the caller is at a point where being interrupted is fine.
    unsafe { asm!("msr daifclr, #2", options(nostack, preserves_flags)) }
}

/// Whether interrupts are enabled on this CPU.
pub(crate) fn irq_enabled() -> bool {
    let flags: u64;
    // SAFETY: reads the interrupt mask; no other effect.
    unsafe { asm!("mrs {}, daif", out(reg) flags, options(nomem, nostack, preserves_flags)) }
    flags & DAIF_IRQ == 0
}

/// Enable interrupts and halt until the next one arrives. An interrupt
/// that became pending just before cannot be slept through: `wfi` returns
/// for a pending interrupt even while interrupts are masked, and the
/// interrupt is taken when they are unmasked right after.
pub(crate) fn irq_enable_and_wait() {
    // SAFETY: waiting and unmasking change nothing; as in `irq_enable`, no
    // `nomem`.
    unsafe { asm!("wfi", "msr daifclr, #2", options(nostack, preserves_flags)) }
}

/// An empty top-level table for the user half, loaded while no user
/// address space is.
#[repr(C, align(4096))]
struct EmptyTable([u64; 512]);

static EMPTY_TABLE: EmptyTable = EmptyTable([0; 512]);
/// Physical address of [`EMPTY_TABLE`].
static EMPTY_ROOT: AtomicUsize = AtomicUsize::new(0);

/// Physical address of an object in the kernel image.
fn image_phys(vaddr: usize) -> usize {
    let info = crate::boot::boot_info();
    info.kernel_phys_base as usize + (vaddr - info.kernel_virt_base as usize)
}

/// Make the tables rooted at physical address `root` the kernel's, and
/// drop the entry code's identity mapping from the user half.
///
/// # Safety
/// The tables must map the kernel image, the direct map and the current
/// stack at the addresses in use.
pub(crate) unsafe fn set_kernel_root(root: usize) {
    EMPTY_ROOT.store(
        image_phys(&raw const EMPTY_TABLE as usize),
        Ordering::Release,
    );
    smp::set_kernel_root(root);
    // SAFETY: forwarded from the caller. Both sets of tables translate
    // the addresses in use in the same way, so it does not matter which
    // of them the CPU consults until the old translations are dropped.
    unsafe {
        regs::write_ttbr1_el1(root as u64);
        clear_user_root();
        asm!(
            "tlbi vmalle1",
            "dsb nsh",
            "isb",
            options(nostack, preserves_flags)
        );
    }
}

/// Load the user address space whose top-level table is at `root`, its
/// translations cached under address-space identifier `tag` (1 to
/// `mm::vm::TAGS`; TCR_EL1 takes the identifier from TTBR0_EL1, 8 bits
/// wide). With `keep`, what the CPU caches under the tag stays; otherwise
/// it goes.
///
/// # Safety
/// The table must be the root of a user address space. With `keep`, the
/// translations cached under `tag` must be this space's and up to date.
pub(crate) unsafe fn set_user_root(root: usize, tag: usize, keep: bool) {
    // SAFETY: forwarded from the caller; the kernel's half has its own
    // tables and is not affected. Table and identifier change in one
    // write, so no walk pairs the one with the other's predecessor.
    unsafe { regs::write_ttbr0_el1(root as u64 | (tag as u64) << ASID_SHIFT) };
    regs::isb();
    if !keep {
        flush_all();
    }
}

/// Where TTBR0_EL1 and the operand of `tlbi` hold the address-space
/// identifier.
const ASID_SHIFT: u32 = 48;

/// The address-space identifier the CPU tags user translations with now,
/// placed where `tlbi` expects it.
fn current_asid() -> u64 {
    regs::read_ttbr0_el1() & (0xFFFF << ASID_SHIFT)
}

/// Leave the user half of the address space empty: no user address space
/// is loaded. The empty table goes with identifier 0, which no user
/// address space has.
///
/// # Safety
/// Nothing may be using user addresses on this CPU.
pub(crate) unsafe fn clear_user_root() {
    // SAFETY: an empty table translates nothing, and the kernel never
    // uses addresses of the user half.
    unsafe { regs::write_ttbr0_el1(EMPTY_ROOT.load(Ordering::Acquire) as u64) };
    regs::isb();
    flush_all();
}

/// Order this CPU's memory writes before its later writes, as devices
/// see them: what a driver put in DMA memory before it rings a doorbell,
/// or before it publishes an index in that memory. Linux's `dma_wmb`.
pub(crate) fn dma_write_barrier() {
    // SAFETY: a barrier changes no state.
    unsafe { asm!("dmb oshst", options(nostack, preserves_flags)) }
}

/// Order this CPU's memory reads after its earlier reads, as devices
/// wrote them: a descriptor read after the index that says it is done, or
/// after a register that says so. Linux's `dma_rmb`.
pub(crate) fn dma_read_barrier() {
    // SAFETY: a barrier changes no state.
    unsafe { asm!("dmb oshld", options(nostack, preserves_flags)) }
}

/// Make sure that page-table entries written so far are seen by the next
/// instructions. Without this, an access right after a page was mapped can
/// still fault.
pub(crate) fn publish_tables() {
    // SAFETY: barriers change no state.
    unsafe { asm!("dsb ishst", "isb", options(nostack, preserves_flags)) }
}

/// Make sure that instructions written to `len` bytes at `vaddr` are the
/// ones executed from now on, at whatever address the memory is mapped.
///
/// Instructions and data have separate caches on this architecture. What
/// was written sits in the data cache; it is pushed out to where the
/// instruction cache reads from, and then every CPU's instruction cache
/// is emptied.
pub(crate) fn sync_instruction_cache(vaddr: usize, len: usize) {
    /// The smallest cache line any CPU of this architecture can have.
    const LINE: usize = 16;
    let end = vaddr + len;
    let mut line = vaddr & !(LINE - 1);
    while line < end {
        // SAFETY: cleaning a cache line changes no data. The address is
        // mapped: callers pass ranges inside the direct map.
        unsafe { asm!("dc cvau, {}", in(reg) line, options(nostack, preserves_flags)) }
        line += LINE;
    }
    // SAFETY: emptying the instruction caches only makes the CPUs fetch
    // instructions from memory again.
    unsafe {
        asm!(
            "dsb ish",
            "ic ialluis",
            "dsb ish",
            "isb",
            options(nostack, preserves_flags)
        )
    }
}

/// Write back and drop the data cache lines over `len` bytes at `vaddr`,
/// for memory a device that does not snoop the caches is about to use
/// through another, uncached mapping.
pub(crate) fn clean_invalidate_data_cache(vaddr: usize, len: usize) {
    /// The smallest cache line any CPU of this architecture can have.
    const LINE: usize = 16;
    let end = vaddr + len;
    let mut line = vaddr & !(LINE - 1);
    while line < end {
        // SAFETY: cleaning and invalidating a line writes its data back to
        // memory first, so no data changes. Callers pass ranges inside the
        // direct map.
        unsafe { asm!("dc civac, {}", in(reg) line, options(nostack, preserves_flags)) }
        line += LINE;
    }
    // SAFETY: a barrier only orders the maintenance before what follows.
    unsafe { asm!("dsb sy", options(nostack, preserves_flags)) }
}

/// Whether the machine is QEMU's `virt` board, where the emulator can be
/// asked to exit.
static EMULATED: AtomicBool = AtomicBool::new(false);
static EXITING: AtomicBool = AtomicBool::new(false);

/// Stop the machine. Under QEMU started with `-semihosting` this ends the
/// emulator with `code` as its exit status; on real hardware the CPU
/// halts.
pub(crate) fn exit(code: u32) -> ! {
    /// Semihosting operation: report an exception to the debugger.
    const SYS_EXIT: u64 = 0x18;
    /// "The application exited."
    const APPLICATION_EXIT: u64 = 0x2_0026;
    let block = [APPLICATION_EXIT, code as u64];
    // The request is an instruction that is undefined without a debugger
    // attached; a second attempt, from the panic that would cause, goes
    // straight to halting.
    if EMULATED.load(Ordering::Relaxed) && !EXITING.swap(true, Ordering::Relaxed) {
        // SAFETY: `hlt #0xf000` is the semihosting call. The emulator
        // reads the two words of `block` and exits.
        unsafe {
            asm!("hlt #0xf000", inout("x0") SYS_EXIT => _, in("x1") &raw const block,
                 options(nostack));
        }
    }
    halt_loop()
}

/// Restart the machine through the firmware. If that is not possible the
/// CPU halts.
pub(crate) fn reset() -> ! {
    smp::reset_machine();
    halt_loop()
}

/// Stop this CPU for good.
pub fn halt_loop() -> ! {
    loop {
        // SAFETY: masking interrupts and waiting touches no memory.
        unsafe {
            asm!(
                "msr daifset, #0xf",
                "wfi",
                options(nomem, nostack, preserves_flags)
            )
        }
    }
}

/// Copy `len` bytes from `source` to `target`: 16 at a time, then the
/// rest one at a time.
///
/// The copy is opaque to the compiler, which makes it the right tool for
/// memory that something outside the kernel (user code, a device) may be
/// changing at the same time. Wide accesses matter for DMA buffers, which
/// are uncached on machines whose devices do not snoop the caches: there
/// every load is a bus transaction. Unaligned pairs are fine on normal
/// memory (alignment checking is off, see `boot.rs`); the copy is never
/// used on device memory.
///
/// # Safety
/// `source` must be readable and `target` writable for `len` bytes, both
/// normal memory, and the ranges must not overlap.
pub(crate) unsafe fn copy_bytes(target: *mut u8, source: *const u8, len: usize) {
    // SAFETY: the caller vouches for both ranges.
    unsafe {
        asm!(
            "cmp {len}, #16",
            "b.lo 3f",
            "2:",
            "ldp {low}, {high}, [{source}], #16",
            "stp {low}, {high}, [{target}], #16",
            "sub {len}, {len}, #16",
            "cmp {len}, #16",
            "b.hs 2b",
            "3:",
            "cbz {len}, 5f",
            "4:",
            "ldrb {low:w}, [{source}], #1",
            "strb {low:w}, [{target}], #1",
            "subs {len}, {len}, #1",
            "b.ne 4b",
            "5:",
            len = inout(reg) len => _,
            source = inout(reg) source => _,
            target = inout(reg) target => _,
            low = out(reg) _,
            high = out(reg) _,
            options(nostack),
        );
    }
}

/// Drop the cached translation of the page at `vaddr` on this CPU.
pub(crate) fn flush_page(vaddr: usize) {
    // SAFETY: invalidating a translation only makes the CPU walk the page
    // tables again.
    unsafe {
        asm!("dsb ishst", "tlbi vae1, {page}", "dsb nsh", "isb",
             page = in(reg) current_asid() | ((vaddr >> 12) & 0xFFF_FFFF_FFFF) as u64,
             options(nostack, preserves_flags));
    }
}

/// Drop every cached translation of user pages on this CPU: those under
/// the loaded address space's identifier (the others' are dealt with when
/// they are loaded again, see `mm::vm::VmSpace::activate`). Kernel pages
/// are mapped global and stay cached.
pub(crate) fn flush_all() {
    // SAFETY: as in `flush_page`.
    unsafe {
        asm!(
            "dsb ishst",
            "tlbi aside1, {asid}",
            "dsb nsh",
            "isb",
            asid = in(reg) current_asid(),
            options(nostack, preserves_flags)
        );
    }
}

/// Drop every cached translation on this CPU, those of kernel pages
/// included.
pub(crate) fn flush_kernel_all() {
    // SAFETY: as in `flush_page`.
    unsafe {
        asm!(
            "dsb ishst",
            "tlbi vmalle1",
            "dsb nsh",
            "isb",
            options(nostack, preserves_flags)
        );
    }
}

/// Raise a breakpoint exception. The trap handler counts it and returns.
pub fn breakpoint() {
    // SAFETY: `trap::exception_dispatch` handles the exception and
    // returns to the instruction after `brk` with all registers restored.
    unsafe { asm!("brk #0", options(nomem, nostack, preserves_flags)) }
}
