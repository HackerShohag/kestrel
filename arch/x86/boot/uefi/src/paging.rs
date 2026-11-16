// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Boot page tables. The loader runs identity mapped, so a table's physical
//! address is also the pointer used to edit it.
//!
//! Layout handed to the kernel:
//! - `PML4[0]`   identity map of physical memory (only until the kernel
//!   installs its own tables; the loader itself needs it across the switch),
//! - `PML4[256]` direct map of the same memory at `PHYS_MAP_BASE`, no-execute,
//! - `PML4[511]` the kernel image, 4 KiB pages with per-segment permissions.

use crate::Firmware;

pub const PRESENT: u64 = 1;
pub const WRITABLE: u64 = 1 << 1;
pub const HUGE: u64 = 1 << 7;
pub const NO_EXECUTE: u64 = 1 << 63;

const ADDRESS: u64 = 0x000F_FFFF_FFFF_F000;

pub struct PageTables<'f> {
    firmware: &'f Firmware,
    pub root: *mut u64,
}

impl<'f> PageTables<'f> {
    pub fn new(firmware: &'f Firmware) -> Self {
        Self {
            firmware,
            root: firmware.alloc_pages(1).cast(),
        }
    }

    fn new_table(&self) -> *mut u64 {
        self.firmware.alloc_pages(1).cast()
    }

    fn child(&self, table: *mut u64, index: usize) -> *mut u64 {
        // SAFETY: `table` is a zero-initialised page-table page this loader
        // allocated and `index` is below 512.
        unsafe {
            let entry = table.add(index).read();
            if entry & PRESENT != 0 {
                (entry & ADDRESS) as *mut u64
            } else {
                let next = self.new_table();
                table.add(index).write(next as u64 | PRESENT | WRITABLE);
                next
            }
        }
    }

    /// Map the first `gib` GiB of physical memory with 2 MiB pages, both at
    /// address 0 and at `PHYS_MAP_BASE`. The two share their lower tables.
    pub fn map_physical(&self, gib: usize) {
        assert!(gib <= 512, "more than 512 GiB of physical address space");
        let pdpt = self.new_table();
        for g in 0..gib {
            let pd = self.new_table();
            for i in 0..512usize {
                let phys = ((g as u64) << 30) | ((i as u64) << 21);
                // SAFETY: `pd` is a fresh page-table page and `i` is below 512.
                unsafe { pd.add(i).write(phys | PRESENT | WRITABLE | HUGE) };
            }
            // SAFETY: `pdpt` is a fresh page-table page and `g` is below 512.
            unsafe { pdpt.add(g).write(pd as u64 | PRESENT | WRITABLE) };
        }
        // SAFETY: `root` is the PML4 page; slots 0 and 256 are in range.
        unsafe {
            self.root.write(pdpt as u64 | PRESENT | WRITABLE);
            self.root
                .add(256)
                .write(pdpt as u64 | PRESENT | WRITABLE | NO_EXECUTE);
        }
    }

    /// Map one 4 KiB page. `flags` are leaf flags without `PRESENT`.
    pub fn map_4k(&self, virt: u64, phys: u64, flags: u64) {
        let l3 = self.child(self.root, (virt >> 39) as usize & 511);
        let l2 = self.child(l3, (virt >> 30) as usize & 511);
        let l1 = self.child(l2, (virt >> 21) as usize & 511);
        let index = (virt >> 12) as usize & 511;
        // SAFETY: `l1` is a page-table page and `index` is below 512.
        unsafe {
            assert!(
                l1.add(index).read() & PRESENT == 0,
                "kernel page mapped twice"
            );
            l1.add(index).write(phys | flags | PRESENT);
        }
    }
}
