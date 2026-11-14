// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! x86-64 four-level page-table editing.
//!
//! The editor is generic over [`TableAccess`], which says how to get a new
//! table frame and how to reach a table given its physical address. The kernel
//! implements it with the frame allocator and the direct map; host tests
//! implement it with heap memory.
//!
//! The editor never touches the TLB. Callers flush when they change a mapping
//! in the address space that is currently active.

use core::ops::BitOr;

/// Number of entries in a table.
pub const ENTRIES: usize = 512;

const ADDRESS_MASK: u64 = 0x000F_FFFF_FFFF_F000;

/// Flags of a page-table entry.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PteFlags(u64);

impl PteFlags {
    /// No flags: a read-only, executable, kernel-only mapping.
    pub const NONE: Self = Self(0);
    /// The mapping may be written.
    pub const WRITABLE: Self = Self(1 << 1);
    /// The mapping is reachable from user mode.
    pub const USER: Self = Self(1 << 2);
    /// The mapping survives address-space switches.
    pub const GLOBAL: Self = Self(1 << 8);
    /// The mapping may not be executed.
    pub const NO_EXECUTE: Self = Self(1 << 63);
    /// Accesses bypass the CPU cache. For device memory.
    pub const NO_CACHE: Self = Self(1 << 4);

    const PRESENT: u64 = 1;
    const HUGE: u64 = 1 << 7;
    const ALL: u64 =
        Self::WRITABLE.0 | Self::USER.0 | Self::GLOBAL.0 | Self::NO_EXECUTE.0 | Self::NO_CACHE.0;

    /// Whether every flag in `other` is set in `self`.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

impl BitOr for PteFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

/// Size of a mapping.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PageSize {
    /// 4 KiB, mapped by a level-1 entry.
    Size4K,
    /// 2 MiB, mapped by a level-2 entry.
    Size2M,
    /// 1 GiB, mapped by a level-3 entry.
    Size1G,
}

impl PageSize {
    /// Size in bytes.
    pub const fn bytes(self) -> usize {
        1 << (12 + 9 * (self.level() - 1))
    }

    const fn level(self) -> usize {
        match self {
            PageSize::Size4K => 1,
            PageSize::Size2M => 2,
            PageSize::Size1G => 3,
        }
    }
}

/// Why a page-table edit was refused.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MapError {
    /// No frame was available for an intermediate table.
    OutOfMemory,
    /// An address is not a multiple of the page size, or not canonical.
    BadAddress,
    /// The virtual page is already mapped.
    AlreadyMapped,
    /// The virtual page is not mapped (at this size).
    NotMapped,
    /// A larger page already covers the address.
    HugeConflict,
}

/// Result of a successful [`Mapper::translate`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Translation {
    /// Physical address the virtual address maps to.
    pub paddr: usize,
    /// Flags of the leaf entry.
    pub flags: PteFlags,
    /// Size of the mapping that covers the address.
    pub size: PageSize,
}

/// How a [`Mapper`] obtains and reaches page-table frames.
///
/// # Safety
/// - `alloc_table` must return the physical address of a zero-filled frame
///   that nothing else uses.
/// - `table` must return a pointer valid for reads and writes of a whole
///   table for every address previously returned by `alloc_table` and for the
///   root passed to [`Mapper::from_root`], with no other writer for as long
///   as the mapper exists.
pub unsafe trait TableAccess {
    /// Allocate a zeroed table frame and return its physical address.
    fn alloc_table(&mut self) -> Option<usize>;
    /// Pointer to the table stored at physical address `paddr`.
    fn table(&self, paddr: usize) -> *mut [u64; ENTRIES];
}

/// Editor for one address space.
pub struct Mapper<A: TableAccess> {
    root: usize,
    access: A,
}

fn index(vaddr: usize, level: usize) -> usize {
    (vaddr >> (12 + 9 * (level - 1))) & (ENTRIES - 1)
}

fn canonical(vaddr: usize) -> bool {
    let top = vaddr >> 47;
    top == 0 || top == (usize::MAX >> 47)
}

impl<A: TableAccess> Mapper<A> {
    /// Create an empty address space.
    pub fn new(mut access: A) -> Option<Self> {
        let root = access.alloc_table()?;
        Some(Self { root, access })
    }

    /// Edit an existing address space.
    ///
    /// # Safety
    /// `root` must be the physical address of a valid top-level table whose
    /// whole tree is reachable through `access` and edited by nobody else.
    pub unsafe fn from_root(root: usize, access: A) -> Self {
        Self { root, access }
    }

    /// Physical address of the top-level table.
    pub fn root(&self) -> usize {
        self.root
    }

    fn read(&self, table: usize, index: usize) -> u64 {
        // SAFETY: `table` is the root or came from a present intermediate
        // entry written by this mapper, so `TableAccess::table` yields a
        // valid pointer; `index` is below `ENTRIES`.
        unsafe { (*self.access.table(table))[index] }
    }

    fn write(&mut self, table: usize, index: usize, entry: u64) {
        // SAFETY: as in `read`; `&mut self` makes this the only writer.
        unsafe { (*self.access.table(table))[index] = entry }
    }

    /// Map one page of `size` at `vaddr` to `paddr`.
    pub fn map(
        &mut self,
        vaddr: usize,
        paddr: usize,
        size: PageSize,
        flags: PteFlags,
    ) -> Result<(), MapError> {
        let mask = size.bytes() - 1;
        if vaddr & mask != 0 || paddr & mask != 0 || !canonical(vaddr) {
            return Err(MapError::BadAddress);
        }
        if paddr as u64 & !ADDRESS_MASK != 0 {
            return Err(MapError::BadAddress);
        }
        let user = flags.contains(PteFlags::USER);
        let mut table = self.root;
        for level in (size.level() + 1..=4).rev() {
            let slot = index(vaddr, level);
            let entry = self.read(table, slot);
            if entry & PteFlags::PRESENT == 0 {
                let next = self.access.alloc_table().ok_or(MapError::OutOfMemory)?;
                // Intermediate entries are permissive; the leaf decides.
                let mut bits = next as u64 | PteFlags::PRESENT | PteFlags::WRITABLE.0;
                if user {
                    bits |= PteFlags::USER.0;
                }
                self.write(table, slot, bits);
                table = next;
            } else if entry & PteFlags::HUGE != 0 {
                return Err(MapError::HugeConflict);
            } else {
                if user && entry & PteFlags::USER.0 == 0 {
                    self.write(table, slot, entry | PteFlags::USER.0);
                }
                table = (entry & ADDRESS_MASK) as usize;
            }
        }
        let slot = index(vaddr, size.level());
        if self.read(table, slot) & PteFlags::PRESENT != 0 {
            return Err(MapError::AlreadyMapped);
        }
        let mut bits = paddr as u64 | flags.0 | PteFlags::PRESENT;
        if size != PageSize::Size4K {
            bits |= PteFlags::HUGE;
        }
        self.write(table, slot, bits);
        Ok(())
    }

    /// Make sure the top-level entry that covers `vaddr` points at a table.
    ///
    /// Address spaces that share the kernel half copy its top-level entries,
    /// so an entry has to exist before the first copy is taken for later
    /// mappings under it to be visible everywhere.
    pub fn ensure_top_level(&mut self, vaddr: usize) -> Result<(), MapError> {
        if !canonical(vaddr) {
            return Err(MapError::BadAddress);
        }
        let slot = index(vaddr, 4);
        if self.read(self.root, slot) & PteFlags::PRESENT == 0 {
            let next = self.access.alloc_table().ok_or(MapError::OutOfMemory)?;
            self.write(
                self.root,
                slot,
                next as u64 | PteFlags::PRESENT | PteFlags::WRITABLE.0,
            );
        }
        Ok(())
    }

    /// Share the upper (kernel) half of another address space by copying
    /// its top-level entries. Tables below them are then common to both.
    ///
    /// # Safety
    /// `source_root` must be the physical address of a valid top-level
    /// table that is reachable through this mapper's `TableAccess`, and the
    /// tables under its upper half must outlive this address space.
    pub unsafe fn copy_upper_half_from(&mut self, source_root: usize) {
        for slot in ENTRIES / 2..ENTRIES {
            let entry = self.read(source_root, slot);
            self.write(self.root, slot, entry);
        }
    }

    /// Take the address space apart: report the root and every page-table
    /// frame under its lower (user) half to `release`. The mapped pages
    /// themselves and the shared upper half are not reported.
    pub fn into_user_tables(self, mut release: impl FnMut(usize)) {
        let present_table =
            |entry: u64| entry & PteFlags::PRESENT != 0 && entry & PteFlags::HUGE == 0;
        for slot4 in 0..ENTRIES / 2 {
            let entry4 = self.read(self.root, slot4);
            if entry4 & PteFlags::PRESENT == 0 {
                continue;
            }
            let table3 = (entry4 & ADDRESS_MASK) as usize;
            for slot3 in 0..ENTRIES {
                let entry3 = self.read(table3, slot3);
                if !present_table(entry3) {
                    continue;
                }
                let table2 = (entry3 & ADDRESS_MASK) as usize;
                for slot2 in 0..ENTRIES {
                    let entry2 = self.read(table2, slot2);
                    if present_table(entry2) {
                        release((entry2 & ADDRESS_MASK) as usize);
                    }
                }
                release(table2);
            }
            release(table3);
        }
        release(self.root);
    }

    /// Map `len` bytes starting at `vaddr` to `paddr` with pages of `size`.
    pub fn map_range(
        &mut self,
        vaddr: usize,
        paddr: usize,
        len: usize,
        size: PageSize,
        flags: PteFlags,
    ) -> Result<(), MapError> {
        if len & (size.bytes() - 1) != 0 {
            return Err(MapError::BadAddress);
        }
        for offset in (0..len).step_by(size.bytes()) {
            self.map(vaddr + offset, paddr + offset, size, flags)?;
        }
        Ok(())
    }

    /// Remove the mapping of `size` at `vaddr` and return the physical
    /// address it pointed to. Intermediate tables are kept.
    pub fn unmap(&mut self, vaddr: usize, size: PageSize) -> Result<usize, MapError> {
        if vaddr & (size.bytes() - 1) != 0 || !canonical(vaddr) {
            return Err(MapError::BadAddress);
        }
        let mut table = self.root;
        for level in (size.level() + 1..=4).rev() {
            let entry = self.read(table, index(vaddr, level));
            if entry & PteFlags::PRESENT == 0 {
                return Err(MapError::NotMapped);
            }
            if entry & PteFlags::HUGE != 0 {
                return Err(MapError::HugeConflict);
            }
            table = (entry & ADDRESS_MASK) as usize;
        }
        let slot = index(vaddr, size.level());
        let entry = self.read(table, slot);
        let is_leaf = size == PageSize::Size4K || entry & PteFlags::HUGE != 0;
        if entry & PteFlags::PRESENT == 0 || !is_leaf {
            return Err(MapError::NotMapped);
        }
        self.write(table, slot, 0);
        Ok((entry & ADDRESS_MASK) as usize)
    }

    /// Look up the mapping that covers `vaddr`.
    pub fn translate(&self, vaddr: usize) -> Option<Translation> {
        if !canonical(vaddr) {
            return None;
        }
        let mut table = self.root;
        for level in (1..=4).rev() {
            let entry = self.read(table, index(vaddr, level));
            if entry & PteFlags::PRESENT == 0 {
                return None;
            }
            let size = match level {
                1 => Some(PageSize::Size4K),
                2 if entry & PteFlags::HUGE != 0 => Some(PageSize::Size2M),
                3 if entry & PteFlags::HUGE != 0 => Some(PageSize::Size1G),
                _ => None,
            };
            if let Some(size) = size {
                let offset = vaddr & (size.bytes() - 1);
                let base = (entry & ADDRESS_MASK) as usize & !(size.bytes() - 1);
                return Some(Translation {
                    paddr: base + offset,
                    flags: PteFlags(entry & PteFlags::ALL),
                    size,
                });
            }
            table = (entry & ADDRESS_MASK) as usize;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A page-aligned table, like a physical frame.
    #[repr(C, align(4096))]
    struct Frame([u64; ENTRIES]);

    /// Tables live in heap frames; a "physical address" is the frame's
    /// address. The frames are held as raw pointers, not boxes: the mapper
    /// reaches them through addresses, and a pointer made from an address
    /// may only do what the pointer the address came from could do. A
    /// pointer taken through a shared borrow of a box could not write.
    #[derive(Default)]
    struct HostTables {
        frames: Vec<*mut Frame>,
        limit: Option<usize>,
    }

    impl Drop for HostTables {
        fn drop(&mut self) {
            for &frame in &self.frames {
                // SAFETY: every entry came from `Box::into_raw` in
                // `alloc_table` and is freed only here.
                drop(unsafe { Box::from_raw(frame) });
            }
        }
    }

    // SAFETY: every table is a live, zeroed, exclusively owned allocation
    // that is kept for as long as the mapper that owns this value.
    unsafe impl TableAccess for HostTables {
        fn alloc_table(&mut self) -> Option<usize> {
            if self.limit.is_some_and(|limit| self.frames.len() >= limit) {
                return None;
            }
            let frame = Box::into_raw(Box::new(Frame([0; ENTRIES])));
            self.frames.push(frame);
            Some(frame as usize)
        }

        fn table(&self, paddr: usize) -> *mut [u64; ENTRIES] {
            paddr as *mut [u64; ENTRIES]
        }
    }

    const RW: PteFlags = PteFlags(PteFlags::WRITABLE.0 | PteFlags::NO_EXECUTE.0);

    #[test]
    fn map_translate_unmap_4k() {
        let mut mapper = Mapper::new(HostTables::default()).unwrap();
        let vaddr = 0xFFFF_9000_0012_3000;
        mapper.map(vaddr, 0x7000, PageSize::Size4K, RW).unwrap();
        let hit = mapper.translate(vaddr + 0x123).unwrap();
        assert_eq!(hit.paddr, 0x7123);
        assert_eq!(hit.size, PageSize::Size4K);
        assert!(hit.flags.contains(PteFlags::WRITABLE));
        assert!(hit.flags.contains(PteFlags::NO_EXECUTE));
        assert!(!hit.flags.contains(PteFlags::USER));
        assert!(mapper.translate(vaddr + 0x1000).is_none());
        assert_eq!(mapper.unmap(vaddr, PageSize::Size4K), Ok(0x7000));
        assert!(mapper.translate(vaddr).is_none());
        assert_eq!(
            mapper.unmap(vaddr, PageSize::Size4K),
            Err(MapError::NotMapped)
        );
    }

    #[test]
    fn huge_pages() {
        let mut mapper = Mapper::new(HostTables::default()).unwrap();
        mapper
            .map(0x4020_0000, 0x1_0020_0000, PageSize::Size2M, PteFlags::NONE)
            .unwrap();
        mapper
            .map(
                0x80_0000_0000,
                0x40_0000_0000,
                PageSize::Size1G,
                PteFlags::NONE,
            )
            .unwrap();
        let small = mapper.translate(0x4020_0000 + 0x1F_FFFF).unwrap();
        assert_eq!((small.paddr, small.size), (0x1_003F_FFFF, PageSize::Size2M));
        let large = mapper.translate(0x80_0000_0000 + 0x1234_5678).unwrap();
        assert_eq!(
            (large.paddr, large.size),
            (0x40_1234_5678, PageSize::Size1G)
        );
        // A 4 KiB page cannot be mapped underneath a huge page.
        assert_eq!(
            mapper.map(0x4020_1000, 0x1000, PageSize::Size4K, PteFlags::NONE),
            Err(MapError::HugeConflict)
        );
        assert_eq!(
            mapper.unmap(0x4020_0000, PageSize::Size2M),
            Ok(0x1_0020_0000)
        );
    }

    #[test]
    fn rejects_bad_requests() {
        let mut mapper = Mapper::new(HostTables::default()).unwrap();
        assert_eq!(
            mapper.map(0x1001, 0x2000, PageSize::Size4K, PteFlags::NONE),
            Err(MapError::BadAddress)
        );
        assert_eq!(
            mapper.map(0x20_0000, 0x1000, PageSize::Size2M, PteFlags::NONE),
            Err(MapError::BadAddress)
        );
        assert_eq!(
            mapper.map(
                0x0000_8000_0000_0000,
                0x1000,
                PageSize::Size4K,
                PteFlags::NONE
            ),
            Err(MapError::BadAddress)
        );
        mapper
            .map(0x1000, 0x2000, PageSize::Size4K, PteFlags::NONE)
            .unwrap();
        assert_eq!(
            mapper.map(0x1000, 0x3000, PageSize::Size4K, PteFlags::NONE),
            Err(MapError::AlreadyMapped)
        );
    }

    #[test]
    fn user_flag_propagates_to_intermediate_tables() {
        let mut mapper = Mapper::new(HostTables::default()).unwrap();
        mapper
            .map(0x40_0000, 0x1000, PageSize::Size4K, PteFlags::NONE)
            .unwrap();
        mapper
            .map(0x40_1000, 0x2000, PageSize::Size4K, PteFlags::USER)
            .unwrap();
        // The second mapping shares all intermediate tables with the first,
        // which were created without the user bit.
        let mut table = mapper.root();
        for level in (2..=4).rev() {
            let entry = mapper.read(table, index(0x40_1000, level));
            assert_ne!(entry & PteFlags::USER.0, 0, "level {level} lacks USER");
            table = (entry & ADDRESS_MASK) as usize;
        }
    }

    #[test]
    fn ensure_top_level_is_idempotent() {
        let mut mapper = Mapper::new(HostTables::default()).unwrap();
        let vaddr = 0xFFFF_C000_0000_0000;
        mapper.ensure_top_level(vaddr).unwrap();
        let entry = mapper.read(mapper.root(), index(vaddr, 4));
        assert_ne!(entry & PteFlags::PRESENT, 0);
        mapper.ensure_top_level(vaddr + 0x1000).unwrap();
        assert_eq!(mapper.read(mapper.root(), index(vaddr, 4)), entry);
        assert!(mapper.translate(vaddr).is_none());
        mapper.map(vaddr, 0x5000, PageSize::Size4K, RW).unwrap();
        assert_eq!(mapper.read(mapper.root(), index(vaddr, 4)), entry);
    }

    #[test]
    fn upper_half_is_shared_and_user_tables_are_reported() {
        let mut kernel = Mapper::new(HostTables::default()).unwrap();
        let high = 0xFFFF_8000_0000_0000;
        kernel.map(high, 0x9000, PageSize::Size4K, RW).unwrap();
        let kernel_root = kernel.root();

        let mut user = Mapper::new(HostTables::default()).unwrap();
        // SAFETY: host "physical addresses" are plain pointers, so any
        // mapper can reach the kernel's tables, which outlive `user` here.
        unsafe { user.copy_upper_half_from(kernel_root) };
        assert_eq!(user.translate(high + 5).unwrap().paddr, 0x9005);
        // A later kernel mapping under the same top-level entry shows up.
        kernel
            .map(high + 0x1000, 0xA000, PageSize::Size4K, RW)
            .unwrap();
        assert_eq!(user.translate(high + 0x1000).unwrap().paddr, 0xA000);

        // Two user pages far apart: root + 2 * (3 levels) tables.
        user.map(0x40_0000, 0x1000, PageSize::Size4K, PteFlags::USER)
            .unwrap();
        user.map(0x7F00_0000_0000, 0x2000, PageSize::Size4K, PteFlags::USER)
            .unwrap();
        let root = user.root();
        let mut released = Vec::new();
        user.into_user_tables(|table| released.push(table));
        assert_eq!(released.len(), 7);
        assert_eq!(released.last(), Some(&root));
        released.sort();
        released.dedup();
        assert_eq!(released.len(), 7, "a table was reported twice");
        // None of the kernel's tables were reported.
        assert!(!released.contains(&kernel_root));
        assert_eq!(kernel.translate(high).unwrap().paddr, 0x9000);
    }

    #[test]
    fn reports_out_of_memory() {
        let mut tables = HostTables::default();
        tables.limit = Some(2);
        let mut mapper = Mapper::new(tables).unwrap();
        assert_eq!(
            mapper.map(0x1000, 0x2000, PageSize::Size4K, PteFlags::NONE),
            Err(MapError::OutOfMemory)
        );
    }

    #[test]
    fn map_range_covers_every_page() {
        let mut mapper = Mapper::new(HostTables::default()).unwrap();
        mapper
            .map_range(0x10_0000, 0x50_0000, 16 * 4096, PageSize::Size4K, RW)
            .unwrap();
        for page in 0..16 {
            let hit = mapper.translate(0x10_0000 + page * 4096).unwrap();
            assert_eq!(hit.paddr, 0x50_0000 + page * 4096);
        }
        assert!(mapper.translate(0x10_0000 + 16 * 4096).is_none());
    }
}
