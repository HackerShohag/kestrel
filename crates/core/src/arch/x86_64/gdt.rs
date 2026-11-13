//! Global descriptor table and task state segment.
//!
//! Selector layout (the order of the user segments is what `SYSRET` needs):
//!
//! | selector | segment      |
//! |----------|--------------|
//! | `0x08`   | kernel code  |
//! | `0x10`   | kernel data  |
//! | `0x18`   | user data    |
//! | `0x20`   | user code    |
//! | `0x28`   | TSS (2 slots)|

use core::arch::asm;
use core::cell::UnsafeCell;

pub(crate) const KERNEL_CODE: u16 = 0x08;
pub(crate) const KERNEL_DATA: u16 = 0x10;
const TSS: u16 = 0x28;

/// Interrupt-stack-table slot (1-based) used by double faults.
pub(crate) const IST_DOUBLE_FAULT: u8 = 1;
/// Interrupt-stack-table slot used by non-maskable interrupts.
pub(crate) const IST_NMI: u8 = 2;
/// Interrupt-stack-table slot used by machine checks.
pub(crate) const IST_MACHINE_CHECK: u8 = 3;

const IST_STACK_SIZE: usize = 16 * 1024;
const GDT_ENTRIES: usize = 7;
const TSS_BYTES: usize = 104;

/// The 104-byte TSS as 32-bit words. Its 64-bit fields sit at offsets that
/// are 4 but not 8 modulo 8, so they are stored as two words each.
#[repr(C, align(16))]
struct Tss([u32; TSS_BYTES / 4]);

impl Tss {
    const fn new() -> Self {
        let mut words = [0u32; TSS_BYTES / 4];
        // I/O permission bitmap offset = size of the TSS: no bitmap.
        words[25] = (TSS_BYTES as u32) << 16;
        Self(words)
    }

    /// Set interrupt stack `slot` (1..=7) to the stack ending at `top`.
    fn set_ist(&mut self, slot: u8, top: u64) {
        let word = 9 + 2 * (slot as usize - 1);
        self.0[word] = top as u32;
        self.0[word + 1] = (top >> 32) as u32;
    }
}

#[repr(C, align(16))]
struct CpuTables {
    gdt: [u64; GDT_ENTRIES],
    tss: Tss,
}

#[repr(C, align(16))]
struct IstStack([u8; IST_STACK_SIZE]);

/// Storage for the boot CPU's tables, mutated only during single-threaded
/// boot.
struct BootCell<T>(UnsafeCell<T>);

// SAFETY: the contents are written only by `init_bsp`, which runs once on the
// boot CPU before any other CPU or interrupt exists; afterwards the CPU reads
// them and Rust code does not touch them.
unsafe impl<T> Sync for BootCell<T> {}

static BSP_TABLES: BootCell<CpuTables> = BootCell(UnsafeCell::new(CpuTables {
    gdt: [0; GDT_ENTRIES],
    tss: Tss::new(),
}));

static BSP_IST_STACKS: BootCell<[IstStack; 3]> = BootCell(UnsafeCell::new([
    IstStack([0; IST_STACK_SIZE]),
    IstStack([0; IST_STACK_SIZE]),
    IstStack([0; IST_STACK_SIZE]),
]));

#[repr(C, packed)]
struct DescriptorPointer {
    limit: u16,
    base: u64,
}

/// Install the boot CPU's GDT and TSS and reload every segment register.
pub(crate) fn init_bsp() {
    let stacks = BSP_IST_STACKS.0.get() as usize;
    // SAFETY: single-threaded boot (see `BootCell`); this is the only
    // reference to the tables.
    let tables = unsafe { &mut *BSP_TABLES.0.get() };

    for (index, slot) in [IST_DOUBLE_FAULT, IST_NMI, IST_MACHINE_CHECK]
        .into_iter()
        .enumerate()
    {
        let top = stacks + (index + 1) * IST_STACK_SIZE;
        tables.tss.set_ist(slot, top as u64);
    }

    let tss_base = &raw const tables.tss as u64;
    let tss_low = (TSS_BYTES as u64 - 1)
        | ((tss_base & 0xFF_FFFF) << 16)
        | (0x89 << 40) // present, 64-bit available TSS
        | (((tss_base >> 24) & 0xFF) << 56);
    tables.gdt = [
        0,
        0x00AF_9A00_0000_FFFF, // kernel code: long mode, ring 0
        0x00CF_9200_0000_FFFF, // kernel data
        0x00CF_F200_0000_FFFF, // user data
        0x00AF_FA00_0000_FFFF, // user code: long mode, ring 3
        tss_low,
        tss_base >> 32,
    ];

    let pointer = DescriptorPointer {
        limit: (GDT_ENTRIES * 8 - 1) as u16,
        base: tables.gdt.as_ptr() as u64,
    };

    // SAFETY: the GDT and TSS live in statics, so they stay valid for as long
    // as the CPU uses them. The new code and data segments describe the same
    // flat address space the firmware's did, so execution continues unchanged
    // after the far return. FS and GS are unused this early.
    unsafe {
        asm!(
            "lgdt [{pointer}]",
            "push {code}",
            "lea {scratch}, [rip + 2f]",
            "push {scratch}",
            "retfq",
            "2:",
            "mov ds, {data:x}",
            "mov es, {data:x}",
            "mov ss, {data:x}",
            "xor {scratch:e}, {scratch:e}",
            "mov fs, {scratch:x}",
            "mov gs, {scratch:x}",
            "ltr {tss:x}",
            pointer = in(reg) &raw const pointer,
            code = in(reg) KERNEL_CODE as u64,
            data = in(reg) KERNEL_DATA as u64,
            tss = in(reg) TSS as u64,
            scratch = out(reg) _,
        );
    }
}
