// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! User address spaces and the frames mapped into them.
//!
//! User memory is untyped: its contents can change at any moment, because
//! user code on another CPU may be writing to it. The core therefore never
//! forms a Rust reference to it. All access is by copying bytes in and out
//! through the direct map, which also means the kernel never dereferences a
//! user address and supervisor-mode access prevention can stay on. The one
//! exception is a word that user code shares with the kernel as a lock
//! (a futex): it is compared and exchanged in one atomic instruction.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering, fence};

use super::kspace::{self, DirectMap};
use super::page_table::{MapError, Mapper, PageSize, PteFlags};
use super::{PAGE_SIZE, frame, phys_to_virt, shared};
use crate::arch::{self, intc};
use crate::cpu::{self, CpuLocal};
use crate::sync::{IrqGuard, SpinLock};

/// First address above user space. The last page below the canonical hole
/// is left out so that no user range can end exactly at the boundary.
pub const USER_END: usize = 0x0000_7FFF_FFFF_F000;

/// Why a memory operation was refused.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum VmError {
    /// No memory for a frame or a page table.
    OutOfMemory,
    /// The address is not page aligned or not in user space.
    BadAddress,
    /// The page is already mapped.
    AlreadyMapped,
    /// The page is not mapped.
    NotMapped,
    /// The access would run past the end of a frame.
    OutOfBounds,
    /// The page is mapped read-only.
    NotWritable,
}

impl From<MapError> for VmError {
    fn from(error: MapError) -> Self {
        match error {
            MapError::OutOfMemory => VmError::OutOfMemory,
            MapError::BadAddress => VmError::BadAddress,
            MapError::AlreadyMapped | MapError::HugeConflict => VmError::AlreadyMapped,
            MapError::NotMapped => VmError::NotMapped,
        }
    }
}

/// What user code may do with a mapped page. Mapped pages are always
/// readable.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct VmPerms {
    /// The page may be written.
    pub write: bool,
    /// The page may be executed.
    pub execute: bool,
}

impl VmPerms {
    /// Read-only data.
    pub const READ: Self = Self {
        write: false,
        execute: false,
    };
    /// Writable data.
    pub const READ_WRITE: Self = Self {
        write: true,
        execute: false,
    };
    /// Code.
    pub const READ_EXECUTE: Self = Self {
        write: false,
        execute: true,
    };

    fn flags(self) -> PteFlags {
        let mut flags = PteFlags::USER;
        if self.write {
            flags = flags | PteFlags::WRITABLE;
        }
        if !self.execute {
            flags = flags | PteFlags::NO_EXECUTE;
        }
        flags
    }
}

struct FrameOwner {
    paddr: usize,
    /// How many of its holders are [`PinnedPages`](super::pinned) that a
    /// device writes.
    pins: AtomicU32,
}

impl Drop for FrameOwner {
    fn drop(&mut self) {
        // SAFETY: this is the last owner. A frame is only reachable through
        // `UFrame` handles and through address spaces, and an address space
        // holds a handle for every frame it maps and gives it up only after
        // the mapping is gone from every CPU's translation cache.
        unsafe { frame::free(self.paddr, 0) };
    }
}

/// What a faulting user access tried to do.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Access {
    Read,
    Write,
    Execute,
}

/// A reference-counted physical frame of untyped memory, for user pages.
#[derive(Clone)]
pub struct UFrame(Arc<FrameOwner>);

impl UFrame {
    /// Allocate a zero-filled frame.
    pub fn alloc_zeroed() -> Option<UFrame> {
        let paddr = frame::alloc_zeroed(0)?;
        // Address spaces keep frames alive: the record is the kernel's.
        Some(UFrame(super::in_kernel_heap(|| {
            Arc::new(FrameOwner {
                paddr,
                pins: AtomicU32::new(0),
            })
        })))
    }

    /// A new frame with the same contents: copying a page for `fork`.
    pub fn duplicate(&self) -> Option<UFrame> {
        let copy = UFrame::alloc_zeroed()?;
        // SAFETY: both ranges are whole live frames, mapped by the direct
        // map, and distinct (the copy was just allocated). User code may
        // write the source meanwhile; that only makes the copied bytes
        // unpredictable, as in `read_bytes`.
        unsafe {
            arch::copy_bytes(
                phys_to_virt(copy.paddr()) as *mut u8,
                phys_to_virt(self.paddr()) as *const u8,
                PAGE_SIZE,
            )
        };
        Some(copy)
    }

    /// Physical address of the frame.
    pub fn paddr(&self) -> usize {
        self.0.paddr
    }

    /// Count a pin for writing, which holds the frame.
    pub(super) fn pin(&self) {
        self.0.pins.fetch_add(1, Ordering::Relaxed);
    }

    /// The pin goes, and lets go of the frame after this.
    pub(super) fn unpin(&self) {
        self.0.pins.fetch_sub(1, Ordering::Relaxed);
    }

    /// Whether a device may be writing to it
    /// ([`PinnedPages`](super::pinned::PinnedPages)).
    pub fn is_pinned(&self) -> bool {
        self.0.pins.load(Ordering::Relaxed) > 0
    }

    /// Whether this is its only holder, apart from pins for writing.
    ///
    /// A pin that goes meanwhile can only make a frame look shared that is
    /// not: it is off the count of pins before it lets go of the frame
    /// (with release ordering, as `Arc` drops), and is looked for there
    /// after the holders were counted.
    fn is_alone(&self) -> bool {
        let holders = Arc::strong_count(&self.0);
        fence(Ordering::Acquire);
        holders == 1 + self.0.pins.load(Ordering::Relaxed) as usize
    }

    fn check(offset: usize, len: usize) -> Result<(), VmError> {
        match offset.checked_add(len) {
            Some(end) if end <= PAGE_SIZE => Ok(()),
            _ => Err(VmError::OutOfBounds),
        }
    }

    /// Copy bytes out of the frame, starting at `offset`: an aligned number
    /// of 2, 4 or 8 bytes as it was at one moment.
    pub fn read_bytes(&self, offset: usize, buffer: &mut [u8]) -> Result<(), VmError> {
        Self::check(offset, buffer.len())?;
        let source = (phys_to_virt(self.0.paddr) + offset) as *const u8;
        // SAFETY: the source range lies inside this frame, which is alive
        // and mapped by the direct map; the destination is a valid slice.
        // The copy is done by an opaque instruction, so concurrent writes by
        // user code only make the copied bytes unpredictable.
        unsafe { shared::read(buffer.as_mut_ptr(), source, buffer.len()) };
        Ok(())
    }

    /// Atomically replace the aligned 32-bit word at `offset` with `new` if
    /// it is `current`, as one atomic instruction that user code on other
    /// CPUs sees as such: `Ok` with the old value if it was replaced, `Err`
    /// with the value found if not. For words user code uses as locks.
    pub fn compare_exchange_u32(
        &self,
        offset: usize,
        current: u32,
        new: u32,
    ) -> Result<Result<u32, u32>, VmError> {
        Self::check(offset, 4)?;
        if !offset.is_multiple_of(4) {
            return Err(VmError::BadAddress);
        }
        let word = (phys_to_virt(self.0.paddr) + offset) as *mut u32;
        // SAFETY: the word lies inside this frame, which is alive and
        // mapped by the direct map, and it is 4-byte aligned, as `AtomicU32`
        // needs. Nothing in the kernel holds a Rust reference to the frame's
        // contents (see the module comment), and user code is not Rust: it
        // can only make the value unpredictable, which an atomic operation
        // copes with.
        let word = unsafe { AtomicU32::from_ptr(word) };
        Ok(word.compare_exchange(current, new, Ordering::SeqCst, Ordering::SeqCst))
    }

    /// Copy bytes into the frame, starting at `offset`: an aligned number of
    /// 2, 4 or 8 bytes all at once, for whoever else looks.
    pub fn write_bytes(&self, offset: usize, data: &[u8]) -> Result<(), VmError> {
        Self::check(offset, data.len())?;
        let target = (phys_to_virt(self.0.paddr) + offset) as *mut u8;
        // SAFETY: as in `read_bytes`, with the frame as the destination. No
        // Rust reference to the frame's contents exists anywhere.
        unsafe { shared::write(target, data.as_ptr(), data.len()) };
        Ok(())
    }
}

struct Tables {
    /// `None` only while the address space is being dropped.
    mapper: Option<Mapper<DirectMap>>,
    /// The frame behind every mapped page, keeping it alive.
    frames: BTreeMap<usize, (UFrame, VmPerms)>,
}

pub(crate) struct VmInner {
    tables: SpinLock<Tables>,
    /// Physical address of the top-level table.
    root: usize,
    /// A number no other address space ever has, for the CPUs' tags.
    number: u64,
    /// Bumped by every flush of its translations. A CPU that caches them
    /// under a tag knows which generation they are of; an older one is
    /// stale (see `activate`).
    generation: AtomicU64,
    /// CPUs that have this address space loaded, one bit per CPU index.
    active: AtomicU64,
    /// Set when the last [`VmSpace`] handle is gone. CPUs that still have
    /// the space loaded give it up when they see this.
    retired: AtomicBool,
}

/// Shared by all [`VmSpace`] handles of one address space; its drop is the
/// drop of the last handle.
struct Handles(Arc<VmInner>);

impl Drop for Handles {
    fn drop(&mut self) {
        retire(&self.0);
    }
}

impl Drop for VmInner {
    fn drop(&mut self) {
        // Every CPU that has the space loaded holds a reference, so nobody
        // is running on these tables any more.
        debug_assert!(*self.active.get_mut() == 0);
        if let Some(mapper) = self.tables.get_mut().mapper.take() {
            mapper.into_user_tables(|table| {
                // SAFETY: the table frame came from the frame pool through
                // `DirectMap::alloc_table`, belongs to this address space
                // alone, and is referenced by no CPU.
                unsafe { frame::free(table, 0) }
            });
        }
    }
}

/// A user address space. Cloning yields another handle to the same space.
///
/// When the last handle is dropped the space is taken off every CPU that
/// still has it loaded and its memory is freed. Like [`VmSpace::unmap`],
/// that waits for other CPUs, so do not drop the last handle while holding
/// a spin lock.
#[derive(Clone)]
pub struct VmSpace {
    inner: Arc<VmInner>,
    _handles: Arc<Handles>,
}

impl VmSpace {
    /// Create an empty address space that shares the kernel half.
    pub fn new() -> Option<VmSpace> {
        let mut mapper = Mapper::new(DirectMap)?;
        if arch::USER_SHARES_KERNEL_TABLES {
            // SAFETY: the kernel root is a valid top-level table inside
            // the direct map. Its upper-half entries are never changed
            // after `kspace::init`, so the copy stays accurate.
            unsafe { mapper.copy_upper_half_from(kspace::root()) };
        }
        let root = mapper.root();
        // CPUs keep an address space loaded after its creator is gone:
        // the record is the kernel's.
        Some(super::in_kernel_heap(|| {
            let inner = Arc::new(VmInner {
                tables: SpinLock::new(Tables {
                    mapper: Some(mapper),
                    frames: BTreeMap::new(),
                }),
                root,
                number: NUMBERS.fetch_add(1, Ordering::Relaxed),
                generation: AtomicU64::new(0),
                active: AtomicU64::new(0),
                retired: AtomicBool::new(false),
            });
            VmSpace {
                _handles: Arc::new(Handles(inner.clone())),
                inner,
            }
        }))
    }

    fn check_page(vaddr: usize) -> Result<(), VmError> {
        if !vaddr.is_multiple_of(PAGE_SIZE) || vaddr >= USER_END {
            return Err(VmError::BadAddress);
        }
        Ok(())
    }

    /// Map `frame` at user address `vaddr`.
    pub fn map(&self, vaddr: usize, frame: UFrame, perms: VmPerms) -> Result<(), VmError> {
        Self::check_page(vaddr)?;
        let mut tables = self.inner.tables.lock();
        let Tables { mapper, frames } = &mut *tables;
        let mapper = mapper.as_mut().expect("the address space is alive");
        if perms.execute {
            // What the frame holds now is what the program must execute.
            arch::sync_instruction_cache(phys_to_virt(frame.paddr()), PAGE_SIZE);
        }
        mapper.map(vaddr, frame.paddr(), PageSize::Size4K, perms.flags())?;
        frames.insert(vaddr, (frame, perms));
        // A page that was not present is not cached anywhere: no flush.
        arch::publish_tables();
        Ok(())
    }

    /// Remove the mapping at `vaddr` and return its frame. When this
    /// returns, no CPU can reach the frame through this address space any
    /// more.
    ///
    /// Do not call this while holding a spin lock: it waits for other CPUs,
    /// which cannot answer while they spin on that lock.
    pub fn unmap(&self, vaddr: usize) -> Result<UFrame, VmError> {
        Self::check_page(vaddr)?;
        let frame = {
            let mut tables = self.inner.tables.lock();
            let Tables { mapper, frames } = &mut *tables;
            mapper
                .as_mut()
                .expect("the address space is alive")
                .unmap(vaddr, PageSize::Size4K)?;
            frames
                .remove(&vaddr)
                .expect("every mapped page has a frame")
                .0
        };
        self.flush(&[vaddr]);
        Ok(frame)
    }

    /// Start unmapping pages one by one with a single round of flush
    /// requests at the end: see [`Gather`].
    pub fn gather(&self) -> Gather<'_> {
        Gather {
            vm: self,
            pages: Vec::new(),
            frames: Vec::new(),
        }
    }

    /// Remove every mapping in `len` bytes starting at `start` and return
    /// the frames, in address order. Pages in the range that are not mapped
    /// are skipped. When this returns, no CPU can reach any of the frames
    /// through this address space any more.
    ///
    /// The whole range costs one round of flush requests to the other
    /// CPUs, however many pages it holds; unmapping page by page costs one
    /// round per page.
    ///
    /// Do not call this while holding a spin lock; see [`unmap`].
    ///
    /// [`unmap`]: VmSpace::unmap
    pub fn unmap_range(&self, start: usize, len: usize) -> Result<Vec<UFrame>, VmError> {
        Self::check_page(start)?;
        let end = start
            .checked_add(len)
            .filter(|&end| len.is_multiple_of(PAGE_SIZE) && end <= USER_END)
            .ok_or(VmError::BadAddress)?;
        let mut pages = Vec::new();
        let mut removed = Vec::new();
        {
            let mut tables = self.inner.tables.lock();
            let Tables { mapper, frames } = &mut *tables;
            let mapper = mapper.as_mut().expect("the address space is alive");
            // Collect first: the map cannot be changed while it is walked.
            pages.extend(frames.range(start..end).map(|(&vaddr, _)| vaddr));
            for &vaddr in &pages {
                mapper.unmap(vaddr, PageSize::Size4K)?;
                let (frame, _) = frames
                    .remove(&vaddr)
                    .expect("every mapped page has a frame");
                removed.push(frame);
            }
        }
        if !pages.is_empty() {
            self.flush(&pages);
        }
        Ok(removed)
    }

    /// Change the permissions of the mapped pages among `pages` (page
    /// addresses; unmapped ones are skipped) to what `perms` says for each,
    /// keeping their frames, with one round of flush requests for all of
    /// them. `perms` is told each page's permissions now and whether its
    /// frame is held only by this mapping: no other address space maps it
    /// and nobody else has a handle to it, but for the pins of devices that
    /// write it for this one. That is what copy-on-write needs:
    /// a page shared after `fork` is mapped read-only on both sides, and the
    /// side that writes it may take it back writable once it is the sole
    /// holder, or else has to copy it.
    pub fn protect(
        &self,
        pages: &[usize],
        mut perms: impl FnMut(VmPerms, bool) -> VmPerms,
    ) -> Result<(), VmError> {
        // All checked first: a page changed has to be flushed.
        for &vaddr in pages {
            Self::check_page(vaddr)?;
        }
        let mut changed = Vec::new();
        {
            let mut tables = self.inner.tables.lock();
            let Tables { mapper, frames } = &mut *tables;
            let mapper = mapper.as_mut().expect("the address space is alive");
            for &vaddr in pages {
                let Some((frame, now)) = frames.get_mut(&vaddr) else {
                    continue;
                };
                // The tables' lock is held: no handle can be taken from
                // this mapping meanwhile, so a count of one stays one.
                let alone = frame.is_alone();
                let new = perms(*now, alone);
                if new == *now {
                    continue;
                }
                if new.execute && !now.execute {
                    arch::sync_instruction_cache(phys_to_virt(frame.paddr()), PAGE_SIZE);
                }
                mapper
                    .protect(vaddr, PageSize::Size4K, new.flags())
                    .expect("every page with a frame is mapped");
                *now = new;
                changed.push(vaddr);
            }
        }
        if !changed.is_empty() {
            self.flush(&changed);
        }
        Ok(())
    }

    /// Every mapped page: its address, frame and permissions, in address
    /// order. For copying an address space.
    pub fn pages(&self) -> Vec<(usize, UFrame, VmPerms)> {
        let tables = self.inner.tables.lock();
        tables
            .frames
            .iter()
            .map(|(&vaddr, (frame, perms))| (vaddr, frame.clone(), *perms))
            .collect()
    }

    /// The frame and permissions of the page at `vaddr`, if mapped.
    pub fn query(&self, vaddr: usize) -> Option<(UFrame, VmPerms)> {
        self.inner
            .tables
            .lock()
            .frames
            .get(&super::align_down(vaddr, PAGE_SIZE))
            .cloned()
    }

    /// The frames of the `count` pages from `vaddr` on, if all are mapped,
    /// and writable if `writable`.
    pub fn frames(&self, vaddr: usize, count: usize, writable: bool) -> Option<Vec<UFrame>> {
        Self::check_page(vaddr).ok()?;
        let end = count.checked_mul(PAGE_SIZE)?.checked_add(vaddr)?;
        let mut frames = Vec::with_capacity(count.min(1024));
        let tables = self.inner.tables.lock();
        frames.extend(
            tables
                .frames
                .range(vaddr..end)
                .filter(|(_, (_, perms))| perms.write || !writable)
                .map(|(_, (frame, _))| frame.clone())
                .take(count),
        );
        (frames.len() == count).then_some(frames)
    }

    /// Copy bytes out of user memory starting at `vaddr`. Fails with
    /// `NotMapped` at the first unmapped page; earlier pages have been
    /// copied by then.
    pub fn read_bytes(&self, vaddr: usize, buffer: &mut [u8]) -> Result<(), VmError> {
        let mut done = 0;
        while done < buffer.len() {
            let address = vaddr.checked_add(done).ok_or(VmError::BadAddress)?;
            let offset = address % PAGE_SIZE;
            let len = (PAGE_SIZE - offset).min(buffer.len() - done);
            let (frame, _) = self.query(address).ok_or(VmError::NotMapped)?;
            frame.read_bytes(offset, &mut buffer[done..done + len])?;
            done += len;
        }
        Ok(())
    }

    /// Copy bytes into user memory starting at `vaddr`, honouring page
    /// permissions. Fails at the first page that is unmapped or read-only;
    /// earlier pages have been written by then.
    pub fn write_bytes(&self, vaddr: usize, data: &[u8]) -> Result<(), VmError> {
        let mut done = 0;
        while done < data.len() {
            let address = vaddr.checked_add(done).ok_or(VmError::BadAddress)?;
            let offset = address % PAGE_SIZE;
            let len = (PAGE_SIZE - offset).min(data.len() - done);
            let (frame, perms) = self.query(address).ok_or(VmError::NotMapped)?;
            if !perms.write {
                return Err(VmError::NotWritable);
            }
            frame.write_bytes(offset, &data[done..done + len])?;
            if perms.execute {
                arch::sync_instruction_cache(phys_to_virt(frame.paddr()) + offset, len);
            }
            done += len;
        }
        Ok(())
    }

    /// [`UFrame::compare_exchange_u32`] on the word at user address
    /// `vaddr`, honouring page permissions: the page has to be mapped and
    /// writable, as it would have to be for the program.
    pub fn compare_exchange_u32(
        &self,
        vaddr: usize,
        current: u32,
        new: u32,
    ) -> Result<Result<u32, u32>, VmError> {
        let (frame, perms) = self.query(vaddr).ok_or(VmError::NotMapped)?;
        if !perms.write {
            return Err(VmError::NotWritable);
        }
        frame.compare_exchange_u32(vaddr % PAGE_SIZE, current, new)
    }

    /// Load this address space on the calling CPU, if it is not already.
    ///
    /// Where the CPU tags its cached translations by address space, those
    /// of the spaces it ran recently survive the switch, and switching
    /// back keeps them, but only if no flush happened since: a CPU that
    /// does not have a space loaded is not asked to flush it, so it learns
    /// of a flush from the space's generation. The space is announced
    /// before the generation is read, and `flush` bumps the generation
    /// before it reads who has the space loaded: either the flush sees
    /// this CPU and asks it, or this CPU sees the new generation and drops
    /// the tag's translations as it loads the tables.
    pub(crate) fn activate(&self, cpu: &CpuLocal) {
        let bit = 1u64 << cpu.index();
        let current = cpu.active_vm.take();
        if current
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &self.inner))
        {
            cpu.active_vm.set(current);
            return;
        }
        // Announce first, load second: see `flush` for why the order and
        // the sequentially consistent operations matter.
        self.inner.active.fetch_or(bit, Ordering::SeqCst);
        let generation = self.inner.generation.load(Ordering::SeqCst);
        let number = self.inner.number;
        let (tag, keep) = match cpu.tagged.iter().position(|slot| slot.get().0 == number) {
            Some(tag) => (tag, cpu.tagged[tag].get().1 == generation),
            None => {
                let tag = cpu.next_tag.get();
                cpu.next_tag.set((tag + 1) % TAGS);
                (tag, false)
            }
        };
        cpu.tagged[tag].set((number, generation));
        // SAFETY: the tables share the kernel half, so everything the
        // kernel is using stays mapped at the same addresses. The tag's
        // translations are kept only when they are this space's and of
        // its current generation (see above); otherwise they go.
        unsafe { arch::set_user_root(self.inner.root, tag + 1, keep) };
        cpu.active_vm.set(Some(self.inner.clone()));
        if let Some(previous) = current {
            previous.active.fetch_and(!bit, Ordering::SeqCst);
        }
        drop(cpu.released_vm.take());
    }

    /// Remove the translations for `pages` from every CPU that has this
    /// address space loaded.
    fn flush(&self, pages: &[usize]) {
        let irq = IrqGuard::new();
        let cpu = cpu::local(&irq);
        // The page-table write that precedes this call may still sit in
        // this CPU's store buffer, where a plain load of `active` would not
        // wait for it: a CPU that is loading the address space right now
        // could then be missed here and still walk the old entry. A locked
        // read-modify-write drains the store buffer first, so either that
        // CPU's announcement is seen here or its page walks see the new
        // entry.
        // Bumping the generation first tells the CPUs that have the space
        // cached under a tag but not loaded (see `activate`).
        self.inner.generation.fetch_add(1, Ordering::SeqCst);
        let active = self.inner.active.fetch_or(0, Ordering::SeqCst);
        if active & (1 << cpu.index()) != 0 {
            // Page by page while that is cheaper than dropping everything.
            if pages.len() <= LOCAL_FLUSH_LIMIT {
                pages.iter().for_each(|&vaddr| arch::flush_page(vaddr));
            } else {
                arch::flush_all();
            }
        }
        shoot_down(cpu, active & !(1 << cpu.index()));
    }
}

/// Pages unmapped one by one, for one flush at the end: what unmapping
/// scattered pages wants (`unmap` flushes for each).
///
/// [`unmap`](Gather::unmap) takes the mapping away at once; the frame is
/// kept here until [`finish`](Gather::finish), or the drop, has flushed
/// every CPU that has the space loaded. Until then a CPU may still reach
/// the old page through its cached translation, which is safe because
/// the frame is alive. Forgetting the gather leaks those frames, nothing
/// worse.
pub struct Gather<'a> {
    vm: &'a VmSpace,
    pages: Vec<usize>,
    frames: Vec<UFrame>,
}

impl Gather<'_> {
    /// Take the mapping at `vaddr` away, keeping its frame until the flush.
    /// The frame is also returned, for a caller that maps it elsewhere.
    pub fn unmap(&mut self, vaddr: usize) -> Result<UFrame, VmError> {
        VmSpace::check_page(vaddr)?;
        let frame = {
            let mut tables = self.vm.inner.tables.lock();
            let Tables { mapper, frames } = &mut *tables;
            mapper
                .as_mut()
                .expect("the address space is alive")
                .unmap(vaddr, PageSize::Size4K)?;
            frames
                .remove(&vaddr)
                .expect("every mapped page has a frame")
                .0
        };
        self.pages.push(vaddr);
        self.frames.push(frame.clone());
        Ok(frame)
    }

    /// Flush once for every page unmapped, then let their frames go.
    /// Like [`VmSpace::unmap`], this waits for other CPUs.
    pub fn finish(self) {}
}

impl Drop for Gather<'_> {
    fn drop(&mut self) {
        if !self.pages.is_empty() {
            self.vm.flush(&self.pages);
        }
        // Only now: no CPU can reach them any more.
        self.frames.clear();
    }
}

/// Tags per CPU: the address spaces whose translations a CPU keeps when it
/// switches away (x86-64's PCIDs, AArch64's ASIDs, 1 to 8, where the CPU
/// has them; see `activate`). Tag 0 is the kernel's own tables.
pub(crate) const TAGS: usize = 8;

/// Numbers of address spaces; 0 is no space.
static NUMBERS: AtomicU64 = AtomicU64::new(1);

/// Up to this many pages are flushed one by one on the local CPU; beyond
/// it, dropping the whole cache is cheaper.
const LOCAL_FLUSH_LIMIT: usize = 32;

/// Flush requests sent to other CPUs since boot.
static FLUSH_REQUESTS: AtomicU64 = AtomicU64::new(0);

/// How many times a CPU has been asked by another to flush its translation
/// cache. One unmap operation costs one request per CPU that has the
/// address space loaded.
pub fn flush_request_count() -> u64 {
    FLUSH_REQUESTS.load(Ordering::Relaxed)
}

/// Make every CPU in `targets` flush its translation cache and wait until
/// all of them have.
fn shoot_down(cpu: &CpuLocal, targets: u64) {
    let mut wanted = [0u64; cpu::MAX_CPUS];
    for index in (0..cpu::MAX_CPUS).filter(|index| targets & (1 << index) != 0) {
        let Some(target) = cpu::get(index) else {
            continue;
        };
        wanted[index] = target.flush_requested.fetch_add(1, Ordering::SeqCst) + 1;
        FLUSH_REQUESTS.fetch_add(1, Ordering::Relaxed);
        intc::send_ipi(target.hw_id.load(Ordering::Acquire), intc::TLB_FLUSH);
    }
    for index in (0..cpu::MAX_CPUS).filter(|index| targets & (1 << index) != 0) {
        let Some(target) = cpu::get(index) else {
            continue;
        };
        while target.flush_done.load(Ordering::SeqCst) < wanted[index] {
            // Interrupts are masked here, so answer requests aimed at this
            // CPU by hand; two CPUs flushing each other would otherwise
            // wait forever.
            handle_flush_request(cpu);
            core::hint::spin_loop();
        }
    }
}

/// Number of the latest flush of kernel translations asked for.
static KERNEL_FLUSH: AtomicU64 = AtomicU64::new(0);

/// Do the flush of kernel translations on the calling CPU if one was
/// asked for since its last.
fn serve_kernel_flush(cpu: &CpuLocal) {
    let wanted = KERNEL_FLUSH.load(Ordering::SeqCst);
    if cpu.kernel_flush_seen.load(Ordering::Relaxed) < wanted {
        arch::flush_kernel_all();
        cpu.kernel_flush_seen.store(wanted, Ordering::Relaxed);
    }
}

/// Make every CPU forget its cached translations of kernel pages, and
/// return when all have. Call it after removing kernel mappings and
/// before giving their frames to anybody else.
///
/// Kernel pages are mapped global, so the flushes that follow an unmap in
/// a user address space leave them alone; this is the heavy kind. Like
/// those, it waits for other CPUs: do not call it with a spin lock held.
pub(crate) fn flush_kernel() {
    let irq = IrqGuard::new();
    let cpu = cpu::local(&irq);
    KERNEL_FLUSH.fetch_add(1, Ordering::SeqCst);
    serve_kernel_flush(cpu);
    let others = (0..cpu::count())
        .filter(|&index| index != cpu.index())
        .filter(|&index| cpu::get(index).is_some_and(|other| other.online.load(Ordering::Acquire)))
        .fold(0u64, |set, index| set | 1 << index);
    shoot_down(cpu, others);
}

/// If the address space loaded on the calling CPU has lost its last handle,
/// switch to the kernel's own address space and return the CPU's reference
/// to it. No task can be in user mode in such a space: entering user mode
/// borrows a handle.
fn evict_if_retired(cpu: &CpuLocal) -> Option<Arc<VmInner>> {
    let current = cpu.active_vm.take()?;
    if !current.retired.load(Ordering::SeqCst) {
        cpu.active_vm.set(Some(current));
        return None;
    }
    // SAFETY: the kernel's own tables map everything the kernel uses.
    unsafe { arch::clear_user_root() };
    current
        .active
        .fetch_and(!(1 << cpu.index()), Ordering::SeqCst);
    Some(current)
}

/// The last handle of `inner` is gone: take the space off every CPU that
/// still has it loaded, so that its memory is freed now and not whenever
/// those CPUs next load another address space.
fn retire(inner: &Arc<VmInner>) {
    inner.retired.store(true, Ordering::SeqCst);
    let released = {
        let irq = IrqGuard::new();
        let cpu = cpu::local(&irq);
        let released = evict_if_retired(cpu);
        // The other CPUs do the same when they serve the flush request.
        let active = inner.active.fetch_or(0, Ordering::SeqCst);
        shoot_down(cpu, active & !(1 << cpu.index()));
        released
    };
    // Freeing a whole address space can take a while; do it with the
    // caller's interrupt state restored.
    drop(released);
}

/// Drop the calling CPU's cached translations of the address space it has
/// loaded, and note that its tag is now up to date with the generation
/// read before the flush (every change that generation stands for is in
/// the tables by then).
fn flush_loaded(cpu: &CpuLocal) {
    let current = cpu.active_vm.take();
    let seen = current
        .as_ref()
        .map(|current| (current.number, current.generation.load(Ordering::SeqCst)));
    cpu.active_vm.set(current);
    arch::flush_all();
    if let Some((number, generation)) = seen
        && let Some(slot) = cpu.tagged.iter().find(|slot| slot.get().0 == number)
    {
        slot.set((number, generation));
    }
}

/// Serve the flush requests made to the calling CPU so far.
pub(crate) fn handle_flush_request(cpu: &CpuLocal) {
    let requested = cpu.flush_requested.load(Ordering::SeqCst);
    if cpu.flush_done.load(Ordering::SeqCst) < requested {
        let released = evict_if_retired(cpu);
        flush_loaded(cpu);
        serve_kernel_flush(cpu);
        cpu.flush_done.fetch_max(requested, Ordering::SeqCst);
        // Possibly the last reference: the space is freed here, with
        // interrupts masked.
        drop(released);
    }
    drop(cpu.released_vm.take());
}

/// Serve the flush requests aimed at the calling CPU while it waits for a
/// spin lock. Spin locks mask interrupts, and a CPU that holds the lock
/// may be in [`shoot_down`] waiting for this one: without this, neither
/// would ever go on.
///
/// The CPU may be anywhere inside the kernel here, in the middle of
/// changing its frame or heap cache for instance, so nothing is freed: an
/// address space evicted now waits in `released_vm` for the next interrupt
/// that serves a flush or the next address-space switch.
pub(crate) fn serve_flush_while_spinning() {
    let irq = IrqGuard::new();
    let cpu = cpu::local(&irq);
    let requested = cpu.flush_requested.load(Ordering::SeqCst);
    if cpu.flush_done.load(Ordering::SeqCst) >= requested {
        return;
    }
    let current = cpu.active_vm.take();
    let retired = current
        .as_ref()
        .is_some_and(|current| current.retired.load(Ordering::SeqCst));
    cpu.active_vm.set(current);
    if retired {
        // An earlier eviction still waits to be freed; storing this one
        // would free that one here. Leave the request to the interrupt.
        // (It cannot happen: a space is loaded only by `activate`, which
        // frees the waiting one first.)
        let waiting = cpu.released_vm.take();
        let occupied = waiting.is_some();
        cpu.released_vm.set(waiting);
        if occupied {
            return;
        }
        cpu.released_vm.set(evict_if_retired(cpu));
    }
    flush_loaded(cpu);
    serve_kernel_flush(cpu);
    cpu.flush_done.fetch_max(requested, Ordering::SeqCst);
}

/// Switch the calling CPU back to the kernel's own address space and drop
/// its hold on the user address space it had loaded, if any. Call this when
/// a task is done with user mode, so that the address space can be freed.
pub fn leave_user_space() {
    let previous = {
        let irq = IrqGuard::new();
        let cpu = cpu::local(&irq);
        let previous = cpu.active_vm.take();
        if let Some(previous) = &previous {
            // SAFETY: the kernel's own tables map everything the kernel uses.
            unsafe { arch::clear_user_root() };
            previous
                .active
                .fetch_and(!(1 << cpu.index()), Ordering::SeqCst);
        }
        (previous, cpu.released_vm.take())
    };
    // Freeing a whole address space can take a while; do it with
    // interrupts enabled again.
    drop(previous);
}
