// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Four-level page-table editing.
//!
//! x86-64 and AArch64 (with a 4 KiB granule and 48-bit addresses) walk
//! their tables the same way: four levels, nine address bits each, 512
//! eight-byte entries per table. What differs is how an entry is encoded.
//! The editor here is written once and takes the encoding from an
//! [`EntryFormat`].
//!
//! It is also generic over [`TableAccess`], which says how to get a new
//! table frame and how to reach a table given its physical address. The
//! kernel implements it with the frame allocator and the direct map; host
//! tests implement it with heap memory.
//!
//! The editor never touches the TLB. Callers flush when they change a
//! mapping in the address space that is currently active.

use core::marker::PhantomData;
use core::ops::BitOr;

/// Number of entries in a table.
pub const ENTRIES: usize = 512;

/// What a mapping allows, independent of the architecture.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PteFlags(u64);

impl PteFlags {
    /// No flags: a read-only, executable, kernel-only mapping.
    pub const NONE: Self = Self(0);
    /// The mapping may be written.
    pub const WRITABLE: Self = Self(1 << 0);
    /// The mapping is reachable from user mode.
    pub const USER: Self = Self(1 << 1);
    /// The mapping is the same in every address space, so it survives
    /// address-space switches.
    pub const GLOBAL: Self = Self(1 << 2);
    /// The mapping may not be executed.
    pub const NO_EXECUTE: Self = Self(1 << 3);
    /// The mapping is device memory: accesses bypass the CPU cache and are
    /// neither reordered nor repeated.
    pub const NO_CACHE: Self = Self(1 << 4);
    /// The mapping is memory that writes may be gathered into and that is
    /// not cached (write-combining): for a framebuffer in RAM. Where the
    /// architecture has no such type it is mapped uncached.
    pub const WRITE_COMBINE: Self = Self(1 << 5);

    /// The protection key the mapping carries, 0 to 15. Key 0 is the
    /// default; on an architecture without keys every mapping has it.
    pub const fn key(key: u8) -> Self {
        Self(((key & 0xF) as u64) << 8)
    }

    /// The protection key of the mapping.
    pub const fn key_of(self) -> u8 {
        (self.0 >> 8 & 0xF) as u8
    }

    /// Whether every flag in `other` is set in `self`.
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    /// The flags of `self` and `other` together, usable in constants.
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    const fn has(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }
}

impl BitOr for PteFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

/// How an architecture encodes page-table entries.
///
/// Levels are numbered from the leaves: level 1 entries map 4 KiB pages,
/// level 2 entries 2 MiB, level 3 entries 1 GiB, and level 4 is the root.
pub trait EntryFormat {
    /// The bits of an entry that hold a physical address.
    const ADDRESS_MASK: u64;

    /// Whether the entry maps or points at anything.
    fn is_present(entry: u64) -> bool;
    /// Whether a present entry at `level` maps memory itself, as opposed to
    /// pointing at the next table.
    fn is_leaf(entry: u64, level: usize) -> bool;
    /// An entry that points at the table at `paddr`. With `user`, mappings
    /// below it may be reachable from user mode.
    fn table(paddr: usize, user: bool) -> u64;
    /// A table entry changed, if necessary, so that mappings below it may
    /// be reachable from user mode.
    fn allow_user(entry: u64) -> u64;
    /// An entry at `level` that maps `paddr` with `flags`.
    fn leaf(paddr: usize, flags: PteFlags, level: usize) -> u64;
    /// The flags of a leaf entry.
    fn flags(entry: u64) -> PteFlags;

    /// The physical address in an entry.
    fn address(entry: u64) -> usize {
        (entry & Self::ADDRESS_MASK) as usize
    }
}

/// The x86-64 encoding.
pub struct X86_64;

impl X86_64 {
    const PRESENT: u64 = 1 << 0;
    const WRITABLE: u64 = 1 << 1;
    const USER: u64 = 1 << 2;
    const CACHE_DISABLE: u64 = 1 << 4;
    const HUGE: u64 = 1 << 7;
    const GLOBAL: u64 = 1 << 8;
    /// The protection key of a leaf, used by supervisor pages when
    /// protection keys for them (PKS) are on.
    const KEY_SHIFT: u32 = 59;
    const NO_EXECUTE: u64 = 1 << 63;
}

impl EntryFormat for X86_64 {
    const ADDRESS_MASK: u64 = 0x000F_FFFF_FFFF_F000;

    fn is_present(entry: u64) -> bool {
        entry & Self::PRESENT != 0
    }

    fn is_leaf(entry: u64, level: usize) -> bool {
        level == 1 || entry & Self::HUGE != 0
    }

    fn table(paddr: usize, user: bool) -> u64 {
        // Intermediate entries are permissive; the leaf decides.
        let entry = paddr as u64 | Self::PRESENT | Self::WRITABLE;
        if user { entry | Self::USER } else { entry }
    }

    fn allow_user(entry: u64) -> u64 {
        entry | Self::USER
    }

    fn leaf(paddr: usize, flags: PteFlags, level: usize) -> u64 {
        let mut entry = paddr as u64 | Self::PRESENT;
        if level > 1 {
            entry |= Self::HUGE;
        }
        if flags.has(PteFlags::WRITABLE) {
            entry |= Self::WRITABLE;
        }
        if flags.has(PteFlags::USER) {
            entry |= Self::USER;
        }
        if flags.has(PteFlags::GLOBAL) {
            entry |= Self::GLOBAL;
        }
        if flags.has(PteFlags::NO_EXECUTE) {
            entry |= Self::NO_EXECUTE;
        }
        if flags.has(PteFlags::NO_CACHE) || flags.has(PteFlags::WRITE_COMBINE) {
            entry |= Self::CACHE_DISABLE;
        }
        entry | u64::from(flags.key_of()) << Self::KEY_SHIFT
    }

    fn flags(entry: u64) -> PteFlags {
        let mut flags = PteFlags::key((entry >> Self::KEY_SHIFT & 0xF) as u8);
        for (bit, flag) in [
            (Self::WRITABLE, PteFlags::WRITABLE),
            (Self::USER, PteFlags::USER),
            (Self::GLOBAL, PteFlags::GLOBAL),
            (Self::NO_EXECUTE, PteFlags::NO_EXECUTE),
            (Self::CACHE_DISABLE, PteFlags::NO_CACHE),
        ] {
            if entry & bit != 0 {
                flags = flags | flag;
            }
        }
        flags
    }
}

/// The AArch64 encoding: stage 1, 4 KiB granule, 48-bit addresses.
///
/// Memory types are selected by index into `MAIR_EL1`, which the boot code
/// sets up to match: index 0 is ordinary memory, index 1 device memory.
pub struct AArch64;

impl AArch64 {
    const VALID: u64 = 1 << 0;
    /// With `VALID`: a table, or at level 1 a page. Without: a block.
    const TABLE_OR_PAGE: u64 = 1 << 1;
    /// Memory attribute index 1: device memory.
    const ATTR_DEVICE: u64 = 1 << 2;
    /// Memory attribute index 2: normal memory, not cached.
    const ATTR_NON_CACHEABLE: u64 = 2 << 2;
    const ATTR_MASK: u64 = 7 << 2;
    /// Reachable from EL0.
    const AP_USER: u64 = 1 << 6;
    /// Read-only.
    const AP_READ_ONLY: u64 = 1 << 7;
    /// Inner shareable, for ordinary memory on a multiprocessor.
    const SHAREABLE: u64 = 0b11 << 8;
    /// Access flag. Set up front: the kernel does not track accesses.
    const ACCESSED: u64 = 1 << 10;
    /// Not global: the mapping belongs to one address space.
    const NOT_GLOBAL: u64 = 1 << 11;
    /// Not executable at EL1.
    const PRIVILEGED_NO_EXECUTE: u64 = 1 << 53;
    /// Not executable at EL0.
    const USER_NO_EXECUTE: u64 = 1 << 54;
}

impl EntryFormat for AArch64 {
    const ADDRESS_MASK: u64 = 0x0000_FFFF_FFFF_F000;

    fn is_present(entry: u64) -> bool {
        entry & Self::VALID != 0
    }

    fn is_leaf(entry: u64, level: usize) -> bool {
        level == 1 || entry & Self::TABLE_OR_PAGE == 0
    }

    fn table(paddr: usize, _user: bool) -> u64 {
        // Table entries carry no restrictions; the leaf decides.
        paddr as u64 | Self::VALID | Self::TABLE_OR_PAGE
    }

    fn allow_user(entry: u64) -> u64 {
        entry
    }

    fn leaf(paddr: usize, flags: PteFlags, level: usize) -> u64 {
        let mut entry = paddr as u64 | Self::VALID | Self::ACCESSED;
        if level == 1 {
            entry |= Self::TABLE_OR_PAGE;
        }
        if flags.has(PteFlags::NO_CACHE) {
            entry |= Self::ATTR_DEVICE;
        } else if flags.has(PteFlags::WRITE_COMBINE) {
            entry |= Self::ATTR_NON_CACHEABLE | Self::SHAREABLE;
        } else {
            entry |= Self::SHAREABLE;
        }
        if !flags.has(PteFlags::WRITABLE) {
            entry |= Self::AP_READ_ONLY;
        }
        if !flags.has(PteFlags::GLOBAL) {
            entry |= Self::NOT_GLOBAL;
        }
        // Code is executable in one mode only: user pages never run in the
        // kernel and kernel pages never run in user mode.
        let executable = !flags.has(PteFlags::NO_EXECUTE);
        if flags.has(PteFlags::USER) {
            entry |= Self::AP_USER | Self::PRIVILEGED_NO_EXECUTE;
            if !executable {
                entry |= Self::USER_NO_EXECUTE;
            }
        } else {
            entry |= Self::USER_NO_EXECUTE;
            if !executable {
                entry |= Self::PRIVILEGED_NO_EXECUTE;
            }
        }
        entry
    }

    fn flags(entry: u64) -> PteFlags {
        let mut flags = PteFlags::NONE;
        let user = entry & Self::AP_USER != 0;
        if entry & Self::AP_READ_ONLY == 0 {
            flags = flags | PteFlags::WRITABLE;
        }
        if user {
            flags = flags | PteFlags::USER;
        }
        if entry & Self::NOT_GLOBAL == 0 {
            flags = flags | PteFlags::GLOBAL;
        }
        let no_execute = if user {
            Self::USER_NO_EXECUTE
        } else {
            Self::PRIVILEGED_NO_EXECUTE
        };
        if entry & no_execute != 0 {
            flags = flags | PteFlags::NO_EXECUTE;
        }
        match entry & Self::ATTR_MASK {
            Self::ATTR_DEVICE => flags = flags | PteFlags::NO_CACHE,
            Self::ATTR_NON_CACHEABLE => flags = flags | PteFlags::WRITE_COMBINE,
            _ => {}
        }
        flags
    }
}

/// The encoding of the architecture the kernel is built for.
#[cfg(not(target_arch = "aarch64"))]
pub type NativeFormat = X86_64;
/// The encoding of the architecture the kernel is built for.
#[cfg(target_arch = "aarch64")]
pub type NativeFormat = AArch64;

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

    const fn at_level(level: usize) -> PageSize {
        match level {
            1 => PageSize::Size4K,
            2 => PageSize::Size2M,
            _ => PageSize::Size1G,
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

/// Result of a successful translation.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Translation {
    /// Physical address the virtual address maps to.
    pub paddr: usize,
    /// Flags of the leaf entry.
    pub flags: PteFlags,
    /// Size of the mapping that covers the address.
    pub size: PageSize,
}

/// How a mapper obtains and reaches page-table frames.
///
/// # Safety
/// - `alloc_table` must return the physical address of a zero-filled frame
///   that nothing else uses.
/// - `table` must return a pointer valid for reads and writes of a whole
///   table for every address previously returned by `alloc_table` and for the
///   root passed to `from_root`, with no other writer for as long as the
///   mapper exists.
pub unsafe trait TableAccess {
    /// Allocate a zeroed table frame and return its physical address.
    fn alloc_table(&mut self) -> Option<usize>;
    /// Pointer to the table stored at physical address `paddr`.
    fn table(&self, paddr: usize) -> *mut [u64; ENTRIES];
}

/// Editor for one address space, with the entry encoding `F`.
pub struct RawMapper<A: TableAccess, F: EntryFormat> {
    root: usize,
    access: A,
    format: PhantomData<F>,
}

/// Editor for one address space in the encoding of the architecture the
/// kernel is built for.
pub type Mapper<A> = RawMapper<A, NativeFormat>;

fn index(vaddr: usize, level: usize) -> usize {
    (vaddr >> (12 + 9 * (level - 1))) & (ENTRIES - 1)
}

fn canonical(vaddr: usize) -> bool {
    let top = vaddr >> 47;
    top == 0 || top == (usize::MAX >> 47)
}

impl<A: TableAccess, F: EntryFormat> RawMapper<A, F> {
    /// Create an empty address space.
    pub fn new(mut access: A) -> Option<Self> {
        let root = access.alloc_table()?;
        Some(Self {
            root,
            access,
            format: PhantomData,
        })
    }

    /// Edit an existing address space.
    ///
    /// # Safety
    /// `root` must be the physical address of a valid top-level table whose
    /// whole tree is reachable through `access` and edited by nobody else.
    pub unsafe fn from_root(root: usize, access: A) -> Self {
        Self {
            root,
            access,
            format: PhantomData,
        }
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
        if paddr as u64 & !F::ADDRESS_MASK != 0 {
            return Err(MapError::BadAddress);
        }
        let user = flags.contains(PteFlags::USER);
        let mut table = self.root;
        for level in (size.level() + 1..=4).rev() {
            let slot = index(vaddr, level);
            let entry = self.read(table, slot);
            if !F::is_present(entry) {
                let next = self.access.alloc_table().ok_or(MapError::OutOfMemory)?;
                self.write(table, slot, F::table(next, user));
                table = next;
            } else if F::is_leaf(entry, level) {
                return Err(MapError::HugeConflict);
            } else {
                if user && F::allow_user(entry) != entry {
                    self.write(table, slot, F::allow_user(entry));
                }
                table = F::address(entry);
            }
        }
        let slot = index(vaddr, size.level());
        if F::is_present(self.read(table, slot)) {
            return Err(MapError::AlreadyMapped);
        }
        self.write(table, slot, F::leaf(paddr, flags, size.level()));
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
        if !F::is_present(self.read(self.root, slot)) {
            let next = self.access.alloc_table().ok_or(MapError::OutOfMemory)?;
            self.write(self.root, slot, F::table(next, false));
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
        let is_table = |entry: u64, level: usize| F::is_present(entry) && !F::is_leaf(entry, level);
        for slot4 in 0..ENTRIES / 2 {
            let entry4 = self.read(self.root, slot4);
            if !F::is_present(entry4) {
                continue;
            }
            let table3 = F::address(entry4);
            for slot3 in 0..ENTRIES {
                let entry3 = self.read(table3, slot3);
                if !is_table(entry3, 3) {
                    continue;
                }
                let table2 = F::address(entry3);
                for slot2 in 0..ENTRIES {
                    let entry2 = self.read(table2, slot2);
                    if is_table(entry2, 2) {
                        release(F::address(entry2));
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
            if !F::is_present(entry) {
                return Err(MapError::NotMapped);
            }
            if F::is_leaf(entry, level) {
                return Err(MapError::HugeConflict);
            }
            table = F::address(entry);
        }
        let slot = index(vaddr, size.level());
        let entry = self.read(table, slot);
        if !F::is_present(entry) || !F::is_leaf(entry, size.level()) {
            return Err(MapError::NotMapped);
        }
        self.write(table, slot, 0);
        Ok(F::address(entry))
    }

    /// Give the mapping of `size` at `vaddr` new `flags`, keeping the page
    /// it points to. The entry is rewritten in one store, so a CPU walking
    /// the tables sees the old entry or the new one, never none; only the
    /// permissions change, which needs no break-before-make on AArch64.
    /// Translation caches may hold the old entry until flushed.
    pub fn protect(
        &mut self,
        vaddr: usize,
        size: PageSize,
        flags: PteFlags,
    ) -> Result<(), MapError> {
        if vaddr & (size.bytes() - 1) != 0 || !canonical(vaddr) {
            return Err(MapError::BadAddress);
        }
        let mut table = self.root;
        for level in (size.level() + 1..=4).rev() {
            let entry = self.read(table, index(vaddr, level));
            if !F::is_present(entry) {
                return Err(MapError::NotMapped);
            }
            if F::is_leaf(entry, level) {
                return Err(MapError::HugeConflict);
            }
            table = F::address(entry);
        }
        let slot = index(vaddr, size.level());
        let entry = self.read(table, slot);
        if !F::is_present(entry) || !F::is_leaf(entry, size.level()) {
            return Err(MapError::NotMapped);
        }
        self.write(table, slot, F::leaf(F::address(entry), flags, size.level()));
        Ok(())
    }

    /// If the lowest-level table that covers `vaddr` exists and maps
    /// nothing, unlink it from its parent and return its physical address.
    ///
    /// The table is the caller's to free, but not at once: a CPU that is
    /// walking the tables may still be looking at it. Free it after every
    /// CPU that can use this address space has flushed its translation
    /// cache.
    pub fn detach_empty_table(&mut self, vaddr: usize) -> Option<usize> {
        if !canonical(vaddr) {
            return None;
        }
        let mut table = self.root;
        for level in (3..=4).rev() {
            let entry = self.read(table, index(vaddr, level));
            if !F::is_present(entry) || F::is_leaf(entry, level) {
                return None;
            }
            table = F::address(entry);
        }
        let slot = index(vaddr, 2);
        let entry = self.read(table, slot);
        if !F::is_present(entry) || F::is_leaf(entry, 2) {
            return None;
        }
        let lowest = F::address(entry);
        if (0..ENTRIES).any(|index| self.read(lowest, index) != 0) {
            return None;
        }
        self.write(table, slot, 0);
        Some(lowest)
    }

    /// Look up the mapping that covers `vaddr`.
    pub fn translate(&self, vaddr: usize) -> Option<Translation> {
        if !canonical(vaddr) {
            return None;
        }
        let mut table = self.root;
        for level in (1..=4).rev() {
            let entry = self.read(table, index(vaddr, level));
            if !F::is_present(entry) {
                return None;
            }
            if level < 4 && F::is_leaf(entry, level) {
                let size = PageSize::at_level(level);
                let offset = vaddr & (size.bytes() - 1);
                let base = F::address(entry) & !(size.bytes() - 1);
                return Some(Translation {
                    paddr: base + offset,
                    flags: F::flags(entry),
                    size,
                });
            }
            table = F::address(entry);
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
    fn an_empty_lowest_table_can_be_detached() {
        let mut mapper = Mapper::new(HostTables::default()).unwrap();
        let base = 0xFFFF_D000_0020_0000;
        // Nothing there yet.
        assert_eq!(mapper.detach_empty_table(base), None);
        mapper.map(base, 0x7000, PageSize::Size4K, RW).unwrap();
        mapper
            .map(base + 0x5000, 0x8000, PageSize::Size4K, RW)
            .unwrap();
        // A neighbour under another lowest-level table.
        mapper
            .map(base + 0x20_0000, 0x9000, PageSize::Size4K, RW)
            .unwrap();
        let tables = mapper.access.frames.len();

        // In use: stays.
        assert_eq!(mapper.detach_empty_table(base), None);
        mapper.unmap(base, PageSize::Size4K).unwrap();
        assert_eq!(mapper.detach_empty_table(base + 0x1000), None);
        mapper.unmap(base + 0x5000, PageSize::Size4K).unwrap();

        // Empty: goes, once.
        let detached = mapper.detach_empty_table(base + 0x1F_F000).unwrap();
        assert!(mapper.access.frames.contains(&(detached as *mut Frame)));
        assert_eq!(mapper.detach_empty_table(base), None);
        assert!(mapper.translate(base).is_none());
        assert_eq!(mapper.translate(base + 0x20_0000).unwrap().paddr, 0x9000);

        // Mapping there again builds a new table.
        mapper.map(base, 0xA000, PageSize::Size4K, RW).unwrap();
        assert_eq!(mapper.access.frames.len(), tables + 1);
        assert_eq!(mapper.translate(base).unwrap().paddr, 0xA000);

        // A large page is not a table.
        let large = 0xFFFF_D000_4000_0000;
        mapper.map(large, 0x20_0000, PageSize::Size2M, RW).unwrap();
        assert_eq!(mapper.detach_empty_table(large), None);
        assert_eq!(mapper.detach_empty_table(0x0000_9000_0000_0000), None);
    }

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
    fn protect_keeps_the_page() {
        let mut mapper = Mapper::new(HostTables::default()).unwrap();
        let vaddr = 0x0000_4000_0001_0000;
        let user_rw = PteFlags(RW.0 | PteFlags::USER.0);
        mapper
            .map(vaddr, 0x7000, PageSize::Size4K, user_rw)
            .unwrap();
        mapper
            .protect(vaddr, PageSize::Size4K, PteFlags::USER)
            .unwrap();
        let hit = mapper.translate(vaddr).unwrap();
        assert_eq!(hit.paddr, 0x7000);
        assert!(!hit.flags.contains(PteFlags::WRITABLE));
        assert!(!hit.flags.contains(PteFlags::NO_EXECUTE));
        assert!(hit.flags.contains(PteFlags::USER));
        assert_eq!(
            mapper.protect(vaddr + 0x1000, PageSize::Size4K, user_rw),
            Err(MapError::NotMapped)
        );
        assert_eq!(
            mapper.protect(vaddr + 1, PageSize::Size4K, user_rw),
            Err(MapError::BadAddress)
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
            assert_ne!(entry & X86_64::USER, 0, "level {level} lacks USER");
            table = X86_64::address(entry);
        }
    }

    #[test]
    fn ensure_top_level_is_idempotent() {
        let mut mapper = Mapper::new(HostTables::default()).unwrap();
        let vaddr = 0xFFFF_C000_0000_0000;
        mapper.ensure_top_level(vaddr).unwrap();
        let entry = mapper.read(mapper.root(), index(vaddr, 4));
        assert!(NativeFormat::is_present(entry));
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

    /// Every combination of the five flags.
    fn all_flags() -> impl Iterator<Item = PteFlags> {
        (0..32u64).map(PteFlags)
    }

    #[test]
    fn flags_survive_encoding_in_both_formats() {
        for flags in all_flags() {
            for level in 1..=3 {
                let paddr = 0x4000_0000;
                assert_eq!(
                    X86_64::flags(X86_64::leaf(paddr, flags, level)),
                    flags,
                    "x86-64 {flags:?} level {level}"
                );
                assert_eq!(
                    AArch64::flags(AArch64::leaf(paddr, flags, level)),
                    flags,
                    "AArch64 {flags:?} level {level}"
                );
                assert_eq!(X86_64::address(X86_64::leaf(paddr, flags, level)), paddr);
                assert_eq!(AArch64::address(AArch64::leaf(paddr, flags, level)), paddr);
                assert!(X86_64::is_leaf(X86_64::leaf(paddr, flags, level), level));
                assert!(AArch64::is_leaf(AArch64::leaf(paddr, flags, level), level));
            }
        }
        // Write-combining memory: its own attribute on AArch64.
        let combined = RW | PteFlags::WRITE_COMBINE;
        assert_eq!(
            AArch64::flags(AArch64::leaf(0x4000_0000, combined, 1)),
            combined
        );
        // Protection keys exist on x86-64, and stay out of the address.
        for key in 0..16 {
            let flags = RW | PteFlags::key(key);
            let entry = X86_64::leaf(0x4000_0000, flags, 1);
            assert_eq!(X86_64::flags(entry), flags);
            assert_eq!(X86_64::address(entry), 0x4000_0000);
            assert_eq!(entry >> 59 & 0xF, u64::from(key));
        }
        for format_table in [X86_64::table(0x5000, false), AArch64::table(0x5000, true)] {
            assert_eq!(format_table & 0xFFFF_FFFF_F000, 0x5000);
        }
        for level in 2..=4 {
            assert!(!X86_64::is_leaf(X86_64::table(0x5000, true), level));
            assert!(!AArch64::is_leaf(AArch64::table(0x5000, true), level));
        }
    }

    #[test]
    fn aarch64_entries_have_the_bits_the_cpu_expects() {
        const VALID_PAGE: u64 = 0b11;
        const ATTR_INDEX: u64 = 0b111 << 2;
        const AP_USER: u64 = 1 << 6;
        const AP_READ_ONLY: u64 = 1 << 7;
        const SHAREABILITY: u64 = 0b11 << 8;
        const ACCESS_FLAG: u64 = 1 << 10;
        const NOT_GLOBAL: u64 = 1 << 11;
        const PXN: u64 = 1 << 53;
        const UXN: u64 = 1 << 54;
        let page = |flags| AArch64::leaf(0x8_0000, flags, 1);

        // Kernel code: read-only, global, runs at EL1 and never at EL0.
        let text = page(PteFlags::GLOBAL);
        assert_eq!(text & 0b11, VALID_PAGE);
        assert_eq!(
            text & ACCESS_FLAG,
            ACCESS_FLAG,
            "an entry without the access flag faults on first use"
        );
        assert_eq!(text & (AP_USER | AP_READ_ONLY), AP_READ_ONLY);
        assert_eq!(text & NOT_GLOBAL, 0);
        assert_eq!(text & (PXN | UXN), UXN);
        assert_eq!(text & ATTR_INDEX, 0);
        assert_eq!(text & SHAREABILITY, SHAREABILITY);

        // Kernel data: writable, runs nowhere.
        let data = page(PteFlags::WRITABLE | PteFlags::GLOBAL | PteFlags::NO_EXECUTE);
        assert_eq!(data & (AP_USER | AP_READ_ONLY), 0);
        assert_eq!(data & (PXN | UXN), PXN | UXN);

        // User code: reachable from EL0, belongs to one address space,
        // runs at EL0 and never at EL1.
        let user_text = page(PteFlags::USER);
        assert_eq!(user_text & (AP_USER | AP_READ_ONLY), AP_USER | AP_READ_ONLY);
        assert_eq!(user_text & NOT_GLOBAL, NOT_GLOBAL);
        assert_eq!(user_text & (PXN | UXN), PXN);

        // User data.
        let user_data = page(PteFlags::USER | PteFlags::WRITABLE | PteFlags::NO_EXECUTE);
        assert_eq!(user_data & (AP_USER | AP_READ_ONLY), AP_USER);
        assert_eq!(user_data & (PXN | UXN), PXN | UXN);

        // Device registers: memory attribute 1, not shareable.
        let device =
            page(PteFlags::WRITABLE | PteFlags::GLOBAL | PteFlags::NO_EXECUTE | PteFlags::NO_CACHE);
        assert_eq!(device & ATTR_INDEX, 1 << 2);
        assert_eq!(device & SHAREABILITY, 0);

        // Blocks are valid without the page bit; tables have it.
        assert_eq!(AArch64::leaf(0x4000_0000, PteFlags::NONE, 3) & 0b11, 0b01);
        assert_eq!(AArch64::leaf(0x20_0000, PteFlags::NONE, 2) & 0b11, 0b01);
        assert_eq!(AArch64::table(0x9000, true), 0x9000 | 0b11);
        assert!(!AArch64::is_present(0) && !AArch64::is_present(0x9000));
    }

    #[test]
    fn the_editor_works_with_the_aarch64_format() {
        let mut mapper: RawMapper<HostTables, AArch64> =
            RawMapper::new(HostTables::default()).unwrap();
        let kernel = 0xFFFF_FFFF_8010_0000;
        mapper
            .map(kernel, 0x4008_0000, PageSize::Size4K, PteFlags::GLOBAL)
            .unwrap();
        mapper
            .map(0xFFFF_8000_4000_0000, 0x4000_0000, PageSize::Size1G, RW)
            .unwrap();
        mapper
            .map(0x40_0000, 0x7000, PageSize::Size4K, PteFlags::USER)
            .unwrap();
        mapper
            .map(
                0x60_0000,
                0x20_0000,
                PageSize::Size2M,
                PteFlags::USER | PteFlags::WRITABLE | PteFlags::NO_EXECUTE,
            )
            .unwrap();

        let text = mapper.translate(kernel + 0x10).unwrap();
        assert_eq!((text.paddr, text.size), (0x4008_0010, PageSize::Size4K));
        assert!(text.flags.contains(PteFlags::GLOBAL) && !text.flags.contains(PteFlags::WRITABLE));
        let direct = mapper.translate(0xFFFF_8000_4123_4567).unwrap();
        assert_eq!((direct.paddr, direct.size), (0x4123_4567, PageSize::Size1G));
        let user = mapper.translate(0x40_0FFF).unwrap();
        assert_eq!(user.paddr, 0x7FFF);
        assert!(user.flags.contains(PteFlags::USER) && !user.flags.contains(PteFlags::NO_EXECUTE));
        let block = mapper.translate(0x61_2345).unwrap();
        assert_eq!((block.paddr, block.size), (0x21_2345, PageSize::Size2M));

        // The same rules as everywhere: no page under a block, no double
        // mapping, unmapping gives the address back.
        assert_eq!(
            mapper.map(0x60_1000, 0x1000, PageSize::Size4K, PteFlags::USER),
            Err(MapError::HugeConflict)
        );
        assert_eq!(
            mapper.map(0x40_0000, 0x8000, PageSize::Size4K, PteFlags::USER),
            Err(MapError::AlreadyMapped)
        );
        assert_eq!(mapper.unmap(0x60_0000, PageSize::Size2M), Ok(0x20_0000));
        assert_eq!(mapper.unmap(0x40_0000, PageSize::Size4K), Ok(0x7000));
        assert!(mapper.translate(0x40_0000).is_none());
        assert_eq!(
            mapper.unmap(0x40_0000, PageSize::Size4K),
            Err(MapError::NotMapped)
        );

        // Tearing down reports the user half's tables and the root: the
        // root, one level-3 table, one level-2 table and one level-1 table.
        let root = mapper.root();
        let mut released = Vec::new();
        mapper.into_user_tables(|table| released.push(table));
        assert_eq!(released.len(), 4);
        assert_eq!(released.last(), Some(&root));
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
