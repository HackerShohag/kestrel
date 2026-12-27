// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! x86-64 support.

use core::arch::asm;

pub(crate) mod apic;
pub(crate) mod boot;
pub(crate) mod context;
pub(crate) mod cpu;
pub(crate) mod fpu;
pub(crate) mod gdt;
pub(crate) mod idt;
pub(crate) mod intc;
pub(crate) mod io;
pub(crate) mod ioapic;
pub(crate) mod iommu;
pub(crate) mod regs;
pub(crate) mod serial;
pub(crate) mod smp;
pub(crate) mod timer;
pub mod trap;
pub mod user;

pub(crate) use boot::{init_platform, platform_cpu_count};
pub(crate) use cpu::{protection_keys, set_key_rights};

/// Physical memory below this address is never handed to the frame pool:
/// firmware data lives there, and starting the other CPUs needs pages of it.
pub(crate) const LOW_MEMORY_RESERVED: usize = 0x10_0000;

/// One set of page tables translates both halves of the address space, so
/// every user address space has to carry the kernel's half.
pub(crate) const USER_SHARES_KERNEL_TABLES: bool = true;

/// The direct map covers all of the physical address space the firmware
/// reported, RAM or not: firmware tables are read through it.
pub(crate) const DIRECT_MAP_RAM_ONLY: bool = false;

/// Make sure that page-table entries written so far are seen by the next
/// instructions. On x86-64 they always are.
pub(crate) fn publish_tables() {}

/// Make sure that instructions written to `len` bytes at `vaddr` are the
/// ones executed from now on. On x86-64 they always are.
pub(crate) fn sync_instruction_cache(_vaddr: usize, _len: usize) {}

/// Order this CPU's memory writes before its later writes, as devices see
/// them. x86 keeps stores in order, also towards devices; only the
/// compiler has to be stopped from moving them.
pub(crate) fn dma_write_barrier() {
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

/// Order this CPU's memory reads after its earlier reads, as devices wrote
/// them. x86 keeps loads in order; only the compiler has to be stopped.
pub(crate) fn dma_read_barrier() {
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}

/// Mask interrupts on this CPU and say whether they were enabled.
pub(crate) fn irq_disable_save() -> bool {
    let flags: u64;
    // SAFETY: reads RFLAGS through the stack and clears IF; masking
    // interrupts cannot violate memory safety.
    unsafe { asm!("pushfq", "pop {flags}", "cli", flags = out(reg) flags) }
    flags & 0x200 != 0
}

/// Enable interrupts on this CPU.
///
/// To the compiler this may use any memory (no `nomem`): what was written
/// with interrupts masked must be there when the next one comes, and not be
/// moved past this.
pub(crate) fn irq_enable() {
    // SAFETY: the caller is at a point where being interrupted is fine.
    unsafe { asm!("sti", options(nostack)) }
}

/// Whether interrupts are enabled on this CPU.
pub(crate) fn irq_enabled() -> bool {
    let flags: u64;
    // SAFETY: reads RFLAGS through the stack; no other effect.
    unsafe { asm!("pushfq", "pop {flags}", flags = out(reg) flags) }
    flags & 0x200 != 0
}

/// Enable interrupts and halt until the next one arrives. The two steps
/// are one uninterruptible sequence, so an interrupt that became pending
/// just before cannot be slept through.
pub(crate) fn irq_enable_and_wait() {
    // SAFETY: `sti` takes effect after the following instruction, so the
    // CPU enters `hlt` with the wake-up already armed. As in `irq_enable`,
    // no `nomem`.
    unsafe { asm!("sti", "hlt", options(nostack)) }
}

/// Make the tables rooted at physical address `root` the kernel's.
///
/// # Safety
/// The tables must map the kernel image, the direct map and the current
/// stack at the addresses in use.
pub(crate) unsafe fn set_kernel_root(root: usize) {
    // SAFETY: forwarded from the caller.
    unsafe { regs::write_cr3(root) }
}

/// Load the user address space whose top-level table is at `root`, its
/// translations cached under `tag` (1 to `mm::vm::TAGS`, the PCID). With
/// `keep`, what the CPU caches under the tag stays; otherwise it goes.
/// Without PCIDs every switch drops the user translations, whatever `keep`
/// says.
///
/// # Safety
/// The tables must also map the kernel's half exactly as the kernel's own
/// tables do. With `keep`, the translations cached under `tag` must be
/// this space's and up to date.
pub(crate) unsafe fn set_user_root(root: usize, tag: usize, keep: bool) {
    const NO_FLUSH: usize = 1 << 63;
    let value = if cpu::pcid() {
        root | tag | if keep { NO_FLUSH } else { 0 }
    } else {
        root
    };
    // SAFETY: forwarded from the caller; the tag fits the 12 bits PCIDs
    // have.
    unsafe { regs::write_cr3(value) }
}

/// Go back to the kernel's own tables: no user address space is loaded.
///
/// # Safety
/// Nothing may be using user addresses on this CPU.
pub(crate) unsafe fn clear_user_root() {
    // SAFETY: the kernel's tables map everything the kernel uses.
    unsafe { regs::write_cr3(crate::mm::kspace::root()) }
}

/// Stop the machine. Under QEMU with the `isa-debug-exit` device this ends
/// the emulator with a status derived from `code`; on real hardware the
/// port write does nothing and the CPU halts.
pub(crate) fn exit(code: u32) -> ! {
    // SAFETY: port 0xF4 is QEMU's debug-exit device when present and is
    // unassigned otherwise; the write cannot affect memory safety.
    unsafe { io::outl(0xF4, code) };
    halt_loop()
}

/// Restart the machine through the reset control register of the
/// chipset. If the machine has none the CPU halts.
pub(crate) fn reset() -> ! {
    // SAFETY: port 0xCF9 is the reset control register on every chipset
    // the kernel runs on; writing "full reset" to it restarts the
    // machine, which is what the caller wants.
    unsafe { io::outb(0xCF9, 0x06) };
    halt_loop()
}

/// Stop this CPU for good.
pub fn halt_loop() -> ! {
    loop {
        // SAFETY: masking interrupts and halting touches no memory.
        unsafe { asm!("cli", "hlt", options(nomem, nostack)) }
    }
}

/// Copy `len` bytes from `source` to `target` with one string instruction.
///
/// The copy is opaque to the compiler, which makes it the right tool for
/// memory that something outside the kernel (user code) may be changing at
/// the same time.
///
/// # Safety
/// `source` must be readable and `target` writable for `len` bytes, and the
/// ranges must not overlap.
pub(crate) unsafe fn copy_bytes(target: *mut u8, source: *const u8, len: usize) {
    // SAFETY: the caller vouches for both ranges; the direction flag is
    // clear in Rust code, so the copy runs upwards.
    unsafe {
        asm!("rep movsb", inout("rcx") len => _, inout("rdi") target => _, inout("rsi") source => _,
             options(nostack, preserves_flags));
    }
}

/// Drop the cached translation of the page at `vaddr` on this CPU.
pub(crate) fn flush_page(vaddr: usize) {
    // SAFETY: invalidating a translation only makes the CPU walk the page
    // tables again.
    unsafe { asm!("invlpg [{}]", in(reg) vaddr, options(nostack, preserves_flags)) }
}

/// Drop every cached translation of user pages on this CPU (with PCIDs,
/// those of the loaded address space's tag; the others' are dealt with
/// when they are loaded again, see `mm::vm::VmSpace::activate`). Kernel
/// pages are mapped global and stay cached.
pub(crate) fn flush_all() {
    // SAFETY: reloading the same table root changes no mapping.
    unsafe { regs::write_cr3(regs::read_cr3()) }
}

/// Drop every cached translation on this CPU, those of kernel pages
/// included.
pub(crate) fn flush_kernel_all() {
    let cr4 = regs::read_cr4();
    // SAFETY: switching global pages off and on again empties the whole
    // translation cache and changes nothing else; the bit was on.
    unsafe {
        regs::write_cr4(cr4 & !regs::CR4_GLOBAL_PAGES);
        regs::write_cr4(cr4);
    }
}

/// Whether the CPU is AMD's or Hygon's: CPUID's vendor string starts with
/// "Auth" (AuthenticAMD) or "Hygo" (HygonGenuine). Some devices behave
/// differently there (the CMOS clock's register A, for one).
pub fn cpu_is_amd() -> bool {
    let start = regs::cpuid(0, 0).ebx;
    start == u32::from_le_bytes(*b"Auth") || start == u32::from_le_bytes(*b"Hygo")
}

/// Raise a breakpoint exception. The trap handler counts it and returns.
pub fn breakpoint() {
    // SAFETY: vector 3 is handled by `trap::trap_dispatch`, which returns to
    // the instruction after `int3` with all registers restored.
    unsafe { asm!("int3", options(nomem, nostack)) }
}
