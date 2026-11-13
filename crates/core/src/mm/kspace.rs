//! The kernel address space.
//!
//! Built once on the boot CPU to replace the loader's tables:
//! - the direct map of physical memory at `PHYS_MAP_BASE` (2 MiB pages,
//!   writable, never executable),
//! - the kernel image at its link address with text read-execute, read-only
//!   data read-only and data read-write.
//!
//! The loader's identity mapping of low memory is not carried over.

use kestrel_bootinfo::BootInfo;

use super::page_table::{ENTRIES, Mapper, PageSize, PteFlags, TableAccess, Translation};
use super::{PAGE_SIZE, frame, phys_to_virt};
use crate::arch::regs;
use crate::sync::SpinLock;

unsafe extern "C" {
    static __text_start: u8;
    static __text_end: u8;
    static __rodata_start: u8;
    static __rodata_end: u8;
    static __data_start: u8;
    static __data_end: u8;
}

/// Page-table frames come from the frame pool and are reached through the
/// direct map.
struct DirectMap;

// SAFETY: `alloc_table` returns a zeroed frame that the pool has handed to
// nobody else, and every such frame, like every table of the kernel address
// space, lies inside the direct map. The mapper is kept behind `KERNEL`'s
// lock, so there is a single writer.
unsafe impl TableAccess for DirectMap {
    fn alloc_table(&mut self) -> Option<usize> {
        frame::alloc_zeroed(0)
    }

    fn table(&self, paddr: usize) -> *mut [u64; ENTRIES] {
        phys_to_virt(paddr) as *mut [u64; ENTRIES]
    }
}

static KERNEL: SpinLock<Option<Mapper<DirectMap>>> = SpinLock::new(None);

const GIB: usize = 1 << 30;

fn map_image(
    mapper: &mut Mapper<DirectMap>,
    info: &BootInfo,
    start: usize,
    end: usize,
    flags: PteFlags,
) {
    let paddr = info.kernel_phys_base as usize + (start - info.kernel_virt_base as usize);
    mapper
        .map_range(
            start,
            paddr,
            end - start,
            PageSize::Size4K,
            flags | PteFlags::GLOBAL,
        )
        .expect("mapping the kernel image");
}

/// Build the kernel address space and switch to it.
pub(crate) fn init(info: &BootInfo) {
    let mut mapper = Mapper::new(DirectMap).expect("no memory for the kernel page table");

    assert!(info.phys_map_len as usize % GIB == 0);
    mapper
        .map_range(
            info.phys_map_base as usize,
            0,
            info.phys_map_len as usize,
            PageSize::Size2M,
            PteFlags::WRITABLE | PteFlags::GLOBAL | PteFlags::NO_EXECUTE,
        )
        .expect("mapping physical memory");

    // SAFETY: the linker script defines these symbols; only their addresses
    // are taken, the bytes behind them are never read through these names.
    #[allow(unused_unsafe)]
    let (text, rodata, data) = unsafe {
        (
            (
                &raw const __text_start as usize,
                &raw const __text_end as usize,
            ),
            (
                &raw const __rodata_start as usize,
                &raw const __rodata_end as usize,
            ),
            (
                &raw const __data_start as usize,
                &raw const __data_end as usize,
            ),
        )
    };
    assert!(text.0 % PAGE_SIZE == 0 && rodata.0 % PAGE_SIZE == 0 && data.0 % PAGE_SIZE == 0);
    map_image(&mut mapper, info, text.0, text.1, PteFlags::NONE);
    map_image(&mut mapper, info, rodata.0, rodata.1, PteFlags::NO_EXECUTE);
    map_image(
        &mut mapper,
        info,
        data.0,
        data.1,
        PteFlags::WRITABLE | PteFlags::NO_EXECUTE,
    );

    // SAFETY: the new tables map the kernel image at the addresses it is
    // running from and the whole direct map, which holds the current stack,
    // the boot info and the frame metadata, all at unchanged addresses.
    // Write protection and global pages are plain feature enables.
    unsafe {
        regs::write_cr0(regs::read_cr0() | regs::CR0_WRITE_PROTECT);
        regs::write_cr4(regs::read_cr4() | regs::CR4_GLOBAL_PAGES);
        regs::write_cr3(mapper.root());
    }
    *KERNEL.lock() = Some(mapper);
}

/// Look up `vaddr` in the kernel address space.
pub fn translate(vaddr: usize) -> Option<Translation> {
    KERNEL.lock().as_ref()?.translate(vaddr)
}
