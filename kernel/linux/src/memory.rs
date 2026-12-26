// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! A process's memory: regions of its address space and what they allow,
//! with pages put behind them when first touched.
//!
//! A region is a range the program may use: a segment of its executable,
//! its heap (`brk`), its stack, or an `mmap`. Pages are mapped when the
//! program first touches them (a page fault the kernel resolves) or when
//! the kernel copies into them, so a large mapping costs nothing until it
//! is used.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;

use kestrel_core::mm::PAGE_SIZE;
use kestrel_core::mm::pinned::PinnedPages;
use kestrel_core::mm::vm::{Access, UFrame, USER_END, VmError, VmPerms, VmSpace};
use kestrel_vfs::{Errno, Result};

use crate::file::File;
use crate::pagecache::Pages;

pub const PAGE: u64 = PAGE_SIZE as u64;

/// The top of the stack, and how far it may grow.
pub const STACK_TOP: u64 = 0x7FFF_FFFF_0000;
pub const STACK_SIZE: u64 = 8 << 20;
/// `mmap` without an address picks from here downwards.
pub const MMAP_TOP: u64 = STACK_TOP - STACK_SIZE - (1 << 30);
/// How far `brk` may take the heap.
const BRK_MAX: u64 = 1 << 32;

/// What a region allows; `None` is `PROT_NONE`. Pages that may be
/// written or run may be read too, as on x86 and AArch64; whether the
/// program asked for reading is kept apart, for `/proc/<pid>/maps`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Protection(pub Option<VmPerms>, pub bool);

impl Protection {
    /// From `mmap`'s `PROT_*` bits (read 1, write 2, execute 4).
    pub fn from_bits(bits: u64) -> Protection {
        if bits & 7 == 0 {
            return Protection(None, false);
        }
        Protection(
            Some(VmPerms {
                write: bits & 2 != 0,
                execute: bits & 4 != 0,
            }),
            bits & 1 != 0,
        )
    }

    /// Readable, and what `perms` allow besides.
    pub fn of(perms: VmPerms) -> Protection {
        Protection(Some(perms), true)
    }
}

/// What a shared mapping shares: its pages are the same frames in every
/// process that has them (after `fork`), and in every mapping of the same
/// file; a file's are written back.
#[derive(Clone)]
struct Shared {
    /// The file and where in it the mapping's first page is.
    file: Option<(Arc<dyn File>, u64)>,
    /// The address of the mapping's first page.
    base: u64,
    /// Its pages, by page of the file (or of the anonymous memory).
    pages: Arc<Pages>,
    /// Made from a file open for reading only (or a read-only System V
    /// attachment): it may never become writable.
    read_only: bool,
}

impl Region {
    /// Whether its pages may be shared read-only after `fork` and copied
    /// when written: private and not held by the kernel.
    fn copies_on_write(&self) -> bool {
        self.shared.is_none() && !self.pinned
    }
}

impl Shared {
    /// The page of `pages` behind address `page`. Wrapping: a mapping
    /// moved by `mremap` keeps its pages with a base that may lie below
    /// address 0.
    fn index(&self, page: u64) -> u64 {
        let offset = self.file.as_ref().map_or(0, |(_, offset)| *offset);
        offset.wrapping_add(page.wrapping_sub(self.base)) / PAGE
    }
}

#[derive(Clone)]
struct Region {
    end: u64,
    protection: Protection,
    shared: Option<Shared>,
    /// A private copy of a file (`mmap` without `MAP_SHARED`), which
    /// Kestrel fills in when it is made.
    from_file: bool,
    /// What `fork` does with it (`madvise`).
    fork: Fork,
    /// `mlock`ed: its pages stay in memory. There is no swap, so that
    /// holds for every page anyway; what it changes is what `VmLck` says.
    locked: bool,
    /// The kernel holds its frames too (`kq` queues): `fork` copies its
    /// pages at once instead of sharing them copy-on-write, so the
    /// kernel's frames stay the parent's.
    pinned: bool,
}

/// What `fork` gives the child of a region.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fork {
    /// Its pages: copies, or the same frames if shared.
    Copy,
    /// The region, with no pages: zeros (`MADV_WIPEONFORK`).
    Wipe,
    /// Nothing: the child has no region there (`MADV_DONTFORK`).
    Skip,
}

/// What kind of mapping a region is, for `madvise`.
#[derive(Clone, Copy, Debug)]
pub struct Kind {
    pub shared: bool,
    pub file: bool,
    pub writable: bool,
    pub locked: bool,
}

/// A process's address space.
pub struct Memory {
    pub vm: VmSpace,
    regions: BTreeMap<u64, Region>,
    brk_start: u64,
    brk: u64,
    /// `mlockall(MCL_FUTURE)`: regions made from now on are locked.
    lock_future: bool,
    /// The program file this address space runs (`ETXTBSY` while it does).
    pub program: Option<crate::file::text::Running>,
}

pub fn page_down(address: u64) -> u64 {
    address & !(PAGE - 1)
}

pub fn page_up(address: u64) -> Option<u64> {
    address.checked_add(PAGE - 1).map(|end| end & !(PAGE - 1))
}

fn vm_error(error: VmError) -> Errno {
    match error {
        VmError::OutOfMemory => Errno::ENOMEM,
        _ => Errno::EFAULT,
    }
}

impl Memory {
    pub fn new() -> Result<Memory> {
        Ok(Memory {
            vm: VmSpace::new().ok_or(Errno::ENOMEM)?,
            regions: BTreeMap::new(),
            brk_start: 0,
            brk: 0,
            lock_future: false,
            program: None,
        })
    }

    /// A copy of this address space: the child's for `fork`. Writes by
    /// either side are not seen by the other: private pages are shared
    /// read-only by both, and the first to write one gets it for itself
    /// (copy-on-write, in `fault`).
    pub fn duplicate(&self) -> Result<Memory> {
        // Locks are not inherited, as on Linux.
        let mut regions = self.regions.clone();
        regions.retain(|_, region| region.fork != Fork::Skip);
        for region in regions.values_mut() {
            region.locked = false;
        }
        let copy = Memory {
            vm: VmSpace::new().ok_or(Errno::ENOMEM)?,
            regions,
            brk_start: self.brk_start,
            brk: self.brk,
            lock_future: false,
            program: self.program.clone(),
        };
        let mut pages = Vec::new();
        let mut protect = Vec::new();
        for (address, frame, perms) in self.vm.pages() {
            let Some((_, region)) = self.region(address as u64) else {
                continue;
            };
            if region.fork != Fork::Copy {
                continue;
            }
            // A shared mapping's page is the same frame in the child.
            let page = if region.shared.is_some() {
                (frame, perms)
            } else if region.pinned || frame.is_pinned() {
                // Or a device writes to it: what it writes is the
                // parent's, which must not lose the page to a copy.
                (frame.duplicate().ok_or(Errno::ENOMEM)?, perms)
            } else {
                if perms.write {
                    protect.push(address);
                }
                let read_only = VmPerms {
                    write: false,
                    ..perms
                };
                (frame, read_only)
            };
            pages.push((address, page));
        }
        // The parent's side first: once the child has a page, neither may
        // write it in place.
        self.vm
            .protect(&protect, |perms, _| VmPerms {
                write: false,
                ..perms
            })
            .map_err(vm_error)?;
        for (address, (frame, perms)) in pages {
            copy.vm.map(address, frame, perms).map_err(vm_error)?;
        }
        Ok(copy)
    }

    /// Map `frames` read-write at a free address, as one region, and say
    /// where. For memory the kernel shares with the program (`kq` queues):
    /// the kernel keeps its own handles to the frames, so whatever the
    /// program does with the mapping afterwards cannot take them away.
    pub fn map_frames(&mut self, frames: &[UFrame]) -> Result<u64> {
        let len = frames.len() as u64 * PAGE;
        let start = self.find_space(len).ok_or(Errno::ENOMEM)?;
        self.add(start, start + len, Protection::of(VmPerms::READ_WRITE))?;
        self.regions.get_mut(&start).expect("just added").pinned = true;
        for (index, frame) in frames.iter().enumerate() {
            self.vm
                .map(
                    (start + index as u64 * PAGE) as usize,
                    frame.clone(),
                    VmPerms::READ_WRITE,
                )
                .map_err(vm_error)?;
        }
        Ok(start)
    }

    /// Every region: start, end, and what it allows.
    /// Every region: start, end, protection, and whether it is shared.
    pub fn regions(&self) -> Vec<(u64, u64, Protection, bool)> {
        self.regions
            .iter()
            .map(|(&start, region)| {
                (
                    start,
                    region.end,
                    region.protection,
                    region.shared.is_some(),
                )
            })
            .collect()
    }

    /// System V shared memory (`shmat`): `frames` as a shared region at
    /// `start` (or wherever there is room), readable and writable unless
    /// `read_only`. Returns where it went. A shared region, so `fork` shares
    /// the frames.
    pub fn attach_frames(
        &mut self,
        start: Option<u64>,
        frames: &[UFrame],
        read_only: bool,
    ) -> Result<u64> {
        let len = frames.len() as u64 * PAGE;
        let start = match start {
            Some(start) => start,
            None => self.find_space(len).ok_or(Errno::ENOMEM)?,
        };
        let perms = if read_only {
            VmPerms::READ
        } else {
            VmPerms::READ_WRITE
        };
        self.add(start, start + len, Protection::of(perms))?;
        for (index, frame) in frames.iter().enumerate() {
            self.vm
                .map((start + index as u64 * PAGE) as usize, frame.clone(), perms)
                .map_err(vm_error)?;
        }
        let region = self.regions.get_mut(&start).expect("just added");
        region.shared = Some(Shared {
            file: None,
            base: start,
            pages: Pages::of_frames(frames),
            read_only,
        });
        Ok(start)
    }

    /// Whether regions cover every page of `start..end`.
    pub fn covers(&self, start: u64, end: u64) -> bool {
        let mut at = start;
        while at < end {
            match self.region(at) {
                Some((_, region)) => at = region.end,
                None => return false,
            }
        }
        true
    }

    /// Whether the page at `address` has a frame now (`mincore`).
    pub fn resident(&self, address: u64) -> bool {
        // A shared page another process brought in is in memory too.
        let shared = self.region(address).is_some_and(|(_, region)| {
            region
                .shared
                .as_ref()
                .is_some_and(|shared| shared.pages.has(shared.index(page_down(address))))
        });
        shared || self.vm.query(address as usize).is_some()
    }

    /// The bytes all regions cover.
    pub fn mapped(&self) -> u64 {
        self.regions
            .iter()
            .map(|(&start, region)| region.end - start)
            .sum()
    }

    /// `MADV_DONTNEED`: the private pages of `start..end` go; touching them
    /// again finds zeros. (Linux reads a private file mapping's pages from
    /// the file again; Kestrel copies the file in at `mmap`, so those come
    /// back as zeros too.) Shared pages stay, as on Linux.
    pub fn discard(&mut self, start: u64, end: u64) -> Result<()> {
        if !self.covers(start, end) {
            return Err(Errno::ENOMEM);
        }
        // Locked pages may not go (`EINVAL`, as on Linux).
        let mut at = start;
        while let Some((_, region)) = self.region(at).filter(|_| at < end) {
            if region.locked {
                return Err(Errno::EINVAL);
            }
            at = region.end;
        }
        // One flush for them all.
        let mut gather = self.vm.gather();
        let mut page = start;
        while page < end {
            let shared = self
                .region(page)
                .is_some_and(|(_, region)| region.shared.is_some());
            if !shared && self.vm.query(page as usize).is_some() {
                gather.unmap(page as usize).map_err(vm_error)?;
            }
            page += PAGE;
        }
        gather.finish();
        Ok(())
    }

    /// `mlock` (`locked`) or `munlock` the regions in `start..end`, which
    /// they have to cover (`ENOMEM`). Locking puts a page behind every
    /// page it may, unless `on_fault` (`MLOCK_ONFAULT`).
    pub fn set_locked(&mut self, start: u64, end: u64, locked: bool, on_fault: bool) -> Result<()> {
        if !self.covers(start, end) {
            return Err(Errno::ENOMEM);
        }
        self.split(start);
        self.split(end);
        for (_, region) in self.regions.range_mut(start..end) {
            region.locked = locked;
        }
        if locked && !on_fault {
            let mut page = start;
            while page < end {
                // A page that may not be read (PROT_NONE) stays absent.
                self.fault(page, Access::Read);
                page += PAGE;
            }
        }
        Ok(())
    }

    /// `mlockall`: every region now (`current`), and every region made
    /// from now on (`future`).
    pub fn lock_all(&mut self, current: bool, future: bool, on_fault: bool) {
        self.lock_future = future;
        if current {
            let ranges: Vec<(u64, u64)> = self
                .regions
                .iter()
                .map(|(&start, region)| (start, region.end))
                .collect();
            for (start, end) in ranges {
                let _ = self.set_locked(start, end, true, on_fault);
            }
        }
    }

    /// `munlockall`.
    pub fn unlock_all(&mut self) {
        self.lock_future = false;
        for region in self.regions.values_mut() {
            region.locked = false;
        }
    }

    /// For each region, by start: the bytes of it in memory, and whether
    /// it is locked (`/proc/<pid>/smaps`).
    pub fn usage(&self) -> BTreeMap<u64, (u64, bool)> {
        let mut resident: Vec<u64> = self
            .vm
            .pages()
            .into_iter()
            .map(|(address, _, _)| address as u64)
            .collect();
        resident.sort_unstable();
        self.regions
            .iter()
            .map(|(&start, region)| {
                let from = resident.partition_point(|&page| page < start);
                let to = resident.partition_point(|&page| page < region.end);
                (start, ((to - from) as u64 * PAGE, region.locked))
            })
            .collect()
    }

    /// The pages that are in memory, by address (for a core file, which
    /// leaves the others as holes).
    pub fn present_pages(&self) -> Vec<u64> {
        let mut pages: Vec<u64> = self
            .vm
            .pages()
            .into_iter()
            .map(|(address, _, _)| address as u64)
            .collect();
        pages.sort_unstable();
        pages
    }

    /// The page at `address` as it is, if it is in memory.
    pub fn page_if_present(&self, address: u64) -> Option<alloc::vec::Vec<u8>> {
        let (frame, _) = self.vm.query(page_down(address) as usize)?;
        let mut page = alloc::vec![0u8; PAGE as usize];
        frame.read_bytes(0, &mut page).ok()?;
        Some(page)
    }

    /// The bytes of locked regions (`VmLck`).
    pub fn locked(&self) -> u64 {
        self.regions
            .iter()
            .filter(|(_, region)| region.locked)
            .map(|(&start, region)| region.end - start)
            .sum()
    }

    /// What `fork` does with `start..end`, which regions cover.
    pub fn set_fork(&mut self, start: u64, end: u64, fork: Fork) {
        self.split(start);
        self.split(end);
        for (_, region) in self.regions.range_mut(start..end) {
            region.fork = fork;
        }
    }

    /// Mark the region at `start` as a private copy of a file.
    pub fn set_from_file(&mut self, start: u64) {
        if let Some(region) = self.regions.get_mut(&start) {
            region.from_file = true;
        }
    }

    /// What `madvise` needs to know of each region in `start..end`:
    /// whether it is shared, backed by a file, writable and locked.
    pub fn kinds(&self, start: u64, end: u64) -> Vec<Kind> {
        let mut kinds = Vec::new();
        let mut at = start;
        while let Some((_, region)) = self.region(at).filter(|_| at < end) {
            kinds.push(Kind {
                shared: region.shared.is_some(),
                file: region.from_file
                    || region
                        .shared
                        .as_ref()
                        .is_some_and(|shared| shared.file.is_some()),
                writable: region.protection.0.is_some_and(|perms| perms.write),
                locked: region.locked,
            });
            at = region.end;
        }
        kinds
    }

    /// Whether any region lies in `start..end`.
    pub fn is_used(&self, start: u64, end: u64) -> bool {
        self.regions
            .range(..end)
            .next_back()
            .is_some_and(|(_, region)| region.end > start)
    }

    /// `mmap` with `MAP_SHARED`: a region whose pages are put in place now,
    /// zeroed or read from `file` at `offset`, so that `fork` shares them.
    pub fn add_shared(
        &mut self,
        start: u64,
        end: u64,
        protection: Protection,
        file: Option<(Arc<dyn File>, u64)>,
        read_only: bool,
    ) -> Result<()> {
        self.add(start, end, protection)?;
        // The pages come in as they are touched (`fault`).
        let pages = match &file {
            Some((file, _)) => Pages::of_file(file),
            None => Pages::anonymous(),
        };
        let region = self.regions.get_mut(&start).expect("just added");
        region.shared = Some(Shared {
            file,
            base: start,
            pages,
            read_only,
        });
        Ok(())
    }

    /// Where `address` is in physical memory, if it is in a shared mapping:
    /// what makes a futex there the same for every process that maps it.
    /// The page need not be mapped in this process yet: it is the shared
    /// page, whoever touched it.
    pub fn shared_frame(&self, address: u64) -> Option<u64> {
        let (_, region) = self.region(address)?;
        let shared = region.shared.as_ref()?;
        let frame = shared.pages.frame(shared.index(page_down(address)))?;
        Some(frame.paddr() as u64 + address % PAGE)
    }

    /// Write the pages of shared file mappings in `start..end` back to
    /// their files: `msync`, `munmap`, and the end of the process.
    pub fn write_back(&self, start: u64, end: u64) -> Result<()> {
        for (&at, region) in self.regions.range(..end) {
            let Some(Shared {
                file: Some((file, offset)),
                base,
                ..
            }) = &region.shared
            else {
                continue;
            };
            // A file open for reading only was never mapped writable, so
            // nothing was written to the mapping (access mode 0).
            if file.access_mode() == 0 {
                continue;
            }
            let (from, to) = (at.max(start), region.end.min(end));
            let mut page = from;
            while page < to {
                if let Some((frame, _)) = self.vm.query(page as usize) {
                    let mut data = alloc::vec![0u8; PAGE as usize];
                    frame.read_bytes(0, &mut data).map_err(vm_error)?;
                    // Not past the end of the file: a mapping may reach beyond it.
                    let position = offset + (page - base);
                    let size = file.metadata().size;
                    let len = size.saturating_sub(position).min(PAGE) as usize;
                    if len > 0 {
                        file.write_at(position, &data[..len])?;
                    }
                }
                page += PAGE;
            }
        }
        Ok(())
    }

    /// Whether a region covers `address`, whatever it allows.
    pub fn is_mapped(&self, address: u64) -> bool {
        self.region(address).is_some()
    }

    /// The region that holds `address`.
    fn region(&self, address: u64) -> Option<(u64, Region)> {
        let (&start, region) = self.regions.range(..=address).next_back()?;
        (address < region.end).then(|| (start, region.clone()))
    }

    /// Make sure a region starts at `address`, splitting one if needed.
    fn split(&mut self, address: u64) {
        if let Some((start, region)) = self.region(address)
            && start != address
        {
            self.regions.insert(
                start,
                Region {
                    end: address,
                    ..region.clone()
                },
            );
            self.regions.insert(address, region);
        }
    }

    /// Remove every region in `start..end` and unmap its pages.
    fn clear(&mut self, start: u64, end: u64) -> Result<()> {
        self.split(start);
        self.split(end);
        // Unmapping does not fail because the file refused what was
        // written to the mapping; msync is how a program finds out.
        let _ = self.write_back(start, end);
        let doomed: Vec<u64> = self.regions.range(start..end).map(|(&at, _)| at).collect();
        for at in doomed {
            self.regions.remove(&at);
        }
        self.vm
            .unmap_range(start as usize, (end - start) as usize)
            .map_err(vm_error)?;
        Ok(())
    }

    /// Add the region `start..end` (page aligned), replacing what was
    /// there.
    pub fn add(&mut self, start: u64, end: u64, protection: Protection) -> Result<()> {
        if start >= end
            || end > USER_END as u64
            || !start.is_multiple_of(PAGE)
            || !end.is_multiple_of(PAGE)
        {
            return Err(Errno::EINVAL);
        }
        self.clear(start, end)?;
        self.regions.insert(
            start,
            Region {
                end,
                protection,
                shared: None,
                from_file: false,
                fork: Fork::Copy,
                locked: self.lock_future,
                pinned: false,
            },
        );
        Ok(())
    }

    /// Put a zeroed page behind `address` if a region allows it there and
    /// none is mapped yet. Returns whether the program can retry `access`:
    /// a page is there now that allows it. A page already there means
    /// another thread mapped it first, or the access is not allowed.
    pub fn fault(&mut self, address: u64, access: Access) -> bool {
        let Some((_, region)) = self.region(address) else {
            return false;
        };
        let Some(perms) = region.protection.0 else {
            return false;
        };
        let page = page_down(address);
        // The frame handle `query` gives is dropped at once: `own` needs
        // to see whether anyone else holds the frame.
        if let Some(mapped) = self.vm.query(page as usize).map(|(_, perms)| perms) {
            return match access {
                Access::Read => true,
                Access::Write if mapped.write => true,
                // Shared copy-on-write after `fork`.
                Access::Write => perms.write && region.copies_on_write() && self.own(page, perms),
                Access::Execute => mapped.execute,
            };
        }
        // A shared mapping's page is the one every mapping of it has.
        let frame = match &region.shared {
            Some(shared) => shared.pages.frame(shared.index(page)),
            None => UFrame::alloc_zeroed(),
        };
        let Some(frame) = frame else {
            return false;
        };
        self.vm.map(page as usize, frame, perms).is_ok()
    }

    /// Give the private page at `page` a frame of its own, mapped with
    /// `perms`: the one it has if nothing else holds it, a copy otherwise.
    /// Whether it worked.
    fn own(&self, page: u64, perms: VmPerms) -> bool {
        let page = page as usize;
        let mut alone = false;
        let taken = self.vm.protect(&[page], |now, sole| {
            alone = sole;
            if sole { perms } else { now }
        });
        if taken.is_err() {
            return false;
        }
        if alone {
            return true;
        }
        let Some(copy) = self.vm.query(page).and_then(|(frame, _)| frame.duplicate()) else {
            return false;
        };
        // Other threads that touch the page meanwhile fault, and wait for
        // the memory lock this runs under.
        self.vm.unmap(page).is_ok() && self.vm.map(page, copy, perms).is_ok()
    }

    /// The frame behind the page at `address`, mapping one if the region
    /// allows; for the kernel's own copies, which may write to a page the
    /// program may only read (the loader filling a code segment, a
    /// debugger's `PTRACE_POKETEXT`). A private page shared copy-on-write
    /// is made the process's own first.
    pub fn frame(&mut self, address: u64) -> Result<UFrame> {
        let page = page_down(address) as usize;
        let private = self
            .region(address)
            .is_some_and(|(_, region)| region.copies_on_write());
        if let Some(perms) = self.vm.query(page).map(|(_, perms)| perms) {
            if private && !self.own(page as u64, perms) {
                return Err(Errno::ENOMEM);
            }
            return self
                .vm
                .query(page)
                .map(|(frame, _)| frame)
                .ok_or(Errno::EFAULT);
        }
        if !self.fault(address, Access::Read) {
            return Err(Errno::EFAULT);
        }
        self.vm
            .query(page)
            .map(|(frame, _)| frame)
            .ok_or(Errno::EFAULT)
    }

    /// Hold the pages of `len` bytes from `address` on for a device, which
    /// writes to them if `written`, as far as the program could: the
    /// program's own pages then, not shared copy-on-write.
    pub fn pin(&mut self, address: u64, len: usize, written: bool) -> Result<Arc<PinnedPages>> {
        let first = page_down(address);
        let end = address
            .checked_add(len as u64)
            .and_then(page_up)
            .filter(|&end| end > first && end <= USER_END as u64)
            .ok_or(Errno::EFAULT)?;
        let count = ((end - first) / PAGE) as usize;
        let mut frames = self.vm.frames(first as usize, count, written);
        if frames.is_none() {
            for page in (first..end).step_by(PAGE as usize) {
                let there = self.vm.query(page as usize).map(|(_, perms)| perms);
                if there.is_none() && !self.fault(page, Access::Read) {
                    return Err(Errno::EFAULT);
                }
                if written && !self.fault(page, Access::Write) {
                    return Err(Errno::EFAULT);
                }
            }
            frames = self.vm.frames(first as usize, count, written);
        }
        Ok(PinnedPages::new(frames.ok_or(Errno::EFAULT)?, written))
    }

    /// Copy from the program's memory, as the program could read it.
    pub fn read(&mut self, address: u64, buffer: &mut [u8]) -> Result<()> {
        let mut done = 0;
        while done < buffer.len() {
            let at = address.checked_add(done as u64).ok_or(Errno::EFAULT)?;
            let len = (PAGE - at % PAGE).min((buffer.len() - done) as u64) as usize;
            let chunk = &mut buffer[done..done + len];
            match self.vm.read_bytes(at as usize, chunk) {
                Ok(()) => done += len,
                Err(VmError::NotMapped) if self.fault(at, Access::Read) => {}
                Err(_) => return Err(Errno::EFAULT),
            }
        }
        Ok(())
    }

    /// Copy into the program's memory, as the program could write it.
    pub fn write(&mut self, address: u64, data: &[u8]) -> Result<()> {
        let mut done = 0;
        while done < data.len() {
            let at = address.checked_add(done as u64).ok_or(Errno::EFAULT)?;
            let len = (PAGE - at % PAGE).min((data.len() - done) as u64) as usize;
            match self.vm.write_bytes(at as usize, &data[done..done + len]) {
                Ok(()) => done += len,
                Err(VmError::NotMapped) if self.fault(at, Access::Read) => {}
                Err(VmError::NotWritable) if self.fault(at, Access::Write) => {}
                Err(_) => return Err(Errno::EFAULT),
            }
        }
        Ok(())
    }

    /// Atomically replace the 32-bit word at `address` with `new` if it is
    /// `current`, as the program could (the page has to be writable): `Ok`
    /// with the old value if replaced, `Err` with the value found if not.
    /// `EINVAL` if the address is not 4-byte aligned, as futexes have it.
    pub fn compare_exchange_u32(
        &mut self,
        address: u64,
        current: u32,
        new: u32,
    ) -> Result<core::result::Result<u32, u32>> {
        if !address.is_multiple_of(4) {
            return Err(Errno::EINVAL);
        }
        loop {
            match self.vm.compare_exchange_u32(address as usize, current, new) {
                Ok(result) => return Ok(result),
                Err(VmError::NotMapped) if self.fault(address, Access::Read) => {}
                Err(VmError::NotWritable) if self.fault(address, Access::Write) => {}
                Err(_) => return Err(Errno::EFAULT),
            }
        }
    }

    /// Copy into the program's memory whatever the protection: the loader
    /// filling segments.
    pub fn fill(&mut self, address: u64, data: &[u8]) -> Result<()> {
        let mut done = 0;
        while done < data.len() {
            let at = address + done as u64;
            let len = (PAGE - at % PAGE).min((data.len() - done) as u64) as usize;
            let frame = self.frame(at)?;
            frame
                .write_bytes((at % PAGE) as usize, &data[done..done + len])
                .map_err(vm_error)?;
            done += len;
        }
        Ok(())
    }

    /// Read a NUL-terminated string of at most `max` bytes.
    pub fn read_string(&mut self, address: u64, max: usize) -> Result<Vec<u8>> {
        let mut text = Vec::new();
        let mut at = address;
        loop {
            let len = (PAGE - at % PAGE) as usize;
            let mut chunk = alloc::vec![0; len];
            self.read(at, &mut chunk)?;
            if let Some(end) = chunk.iter().position(|&byte| byte == 0) {
                text.extend_from_slice(&chunk[..end]);
                // `max` counts the terminating zero, as PATH_MAX does.
                if text.len() >= max {
                    return Err(Errno::ENAMETOOLONG);
                }
                return Ok(text);
            }
            text.extend_from_slice(&chunk);
            if text.len() >= max {
                return Err(Errno::ENAMETOOLONG);
            }
            at += len as u64;
        }
    }

    /// Where the heap starts: just above the executable.
    pub fn set_brk_start(&mut self, address: u64) {
        self.brk_start = address;
        self.brk = address;
    }

    /// Whether no region overlaps `start..end`.
    fn is_free(&self, start: u64, end: u64) -> bool {
        self.regions
            .range(..end)
            .next_back()
            .is_none_or(|(_, region)| region.end <= start)
    }

    /// `brk`: move the end of the heap, and return where it is. The heap
    /// starts at the first page after the executable; it may be split
    /// into several regions (a C library's guard page, `mprotect`), so it
    /// grows by a region after its end (or the last one made longer) and
    /// shrinks as `munmap` does.
    pub fn brk(&mut self, wanted: u64) -> u64 {
        let base = page_up(self.brk_start).unwrap_or(self.brk_start);
        if wanted < self.brk_start || wanted > self.brk_start + BRK_MAX {
            return self.brk;
        }
        let old_end = page_up(self.brk).unwrap_or(base).max(base);
        let new_end = page_up(wanted).unwrap_or(base).max(base);
        let heap = Region {
            end: new_end,
            protection: Protection::of(VmPerms::READ_WRITE),
            shared: None,
            from_file: false,
            fork: Fork::Copy,
            locked: self.lock_future,
            pinned: false,
        };
        if new_end > old_end {
            if !self.is_free(old_end, new_end) {
                return self.brk;
            }
            let last = self
                .regions
                .range_mut(..old_end)
                .next_back()
                .filter(|(_, region)| {
                    region.end == old_end
                        && region.protection == heap.protection
                        && region.shared.is_none()
                        && !region.from_file
                        && region.fork == heap.fork
                        && region.locked == heap.locked
                });
            match last {
                Some((_, region)) => region.end = new_end,
                None => {
                    self.regions.insert(old_end, heap);
                }
            }
        } else if new_end < old_end && self.clear(new_end, old_end).is_err() {
            return self.brk;
        }
        self.brk = wanted;
        self.brk
    }

    /// Find `len` bytes of free address space for `mmap`, below the top
    /// and above the heap's reach.
    pub fn find_space(&self, len: u64) -> Option<u64> {
        let floor = self.brk_start + BRK_MAX;
        let mut end = MMAP_TOP;
        for (&start, region) in self.regions.range(..MMAP_TOP).rev() {
            if region.end <= end && end - region.end >= len {
                break;
            }
            end = end.min(start);
        }
        let start = end.checked_sub(len)?;
        (start >= floor).then_some(start)
    }

    /// `mremap`: the mapping at `old` (`old_len` bytes, within one
    /// region) becomes `new_len` bytes long, in place if it can, else
    /// moved if `may_move` (to `fixed` if given, replacing what is there).
    /// `keep_old` (`MREMAP_DONTUNMAP`) leaves the old range mapped, empty.
    /// Returns where it is now.
    pub fn remap(
        &mut self,
        old: u64,
        old_len: u64,
        new_len: u64,
        may_move: bool,
        fixed: Option<u64>,
        keep_old: bool,
    ) -> Result<u64> {
        let old_end = old.checked_add(old_len).ok_or(Errno::EFAULT)?;
        let (_, region) = self.region(old).ok_or(Errno::EFAULT)?;
        if region.end < old_end {
            return Err(Errno::EFAULT);
        }
        if fixed.is_none() && !keep_old {
            if new_len <= old_len {
                // Shrinking: the tail goes.
                if new_len < old_len {
                    self.clear(old + new_len, old_end)?;
                }
                return Ok(old);
            }
            let grown = old.checked_add(new_len).ok_or(Errno::ENOMEM)?;
            if grown <= USER_END as u64 && self.is_free(old_end, grown) {
                // Growing in place: the same kind of region, after it.
                self.split(old_end);
                self.regions.insert(
                    old_end,
                    Region {
                        end: grown,
                        ..region
                    },
                );
                return Ok(old);
            }
        }
        if !may_move {
            return Err(Errno::ENOMEM);
        }
        let to = match fixed {
            Some(to) => {
                let to_end = to.checked_add(new_len).ok_or(Errno::EINVAL)?;
                if to_end > USER_END as u64 {
                    return Err(Errno::EINVAL);
                }
                self.clear(to, to_end)?;
                to
            }
            None => self.find_space(new_len).ok_or(Errno::ENOMEM)?,
        };
        // The region goes to its new place, with its pages.
        let moved = old_len.min(new_len);
        let mut region = region;
        region.end = to + new_len;
        if let Some(shared) = &mut region.shared {
            shared.base = shared.base.wrapping_sub(old).wrapping_add(to);
        }
        self.regions.insert(to, region);
        // The pages move with one flush, not one each.
        let mut gather = self.vm.gather();
        let mut page = 0;
        while page < moved {
            if let Some((_, perms)) = self.vm.query((old + page) as usize) {
                let frame = gather.unmap((old + page) as usize).map_err(vm_error)?;
                self.vm
                    .map((to + page) as usize, frame, perms)
                    .map_err(vm_error)?;
            }
            page += PAGE;
        }
        gather.finish();
        if keep_old {
            // The old range stays, with no pages: zeros when touched.
            self.vm
                .unmap_range(old as usize, old_len as usize)
                .map_err(vm_error)?;
        } else {
            self.split(old);
            self.split(old_end);
            let doomed: Vec<u64> = self
                .regions
                .range(old..old_end)
                .map(|(&at, _)| at)
                .collect();
            for at in doomed {
                self.regions.remove(&at);
            }
            self.vm
                .unmap_range(old as usize, old_len as usize)
                .map_err(vm_error)?;
        }
        Ok(to)
    }

    /// `munmap`.
    pub fn unmap(&mut self, start: u64, len: u64) -> Result<()> {
        let end = page_up(start.checked_add(len).ok_or(Errno::EINVAL)?).ok_or(Errno::EINVAL)?;
        if !start.is_multiple_of(PAGE) || len == 0 || end > USER_END as u64 {
            return Err(Errno::EINVAL);
        }
        self.clear(start, end)
    }

    /// `mprotect`: every page of the range has to be in a region.
    pub fn protect(&mut self, start: u64, len: u64, protection: Protection) -> Result<()> {
        let end = page_up(start.checked_add(len).ok_or(Errno::ENOMEM)?).ok_or(Errno::ENOMEM)?;
        if !start.is_multiple_of(PAGE) {
            return Err(Errno::EINVAL);
        }
        let mut at = start;
        while at < end {
            let (_, region) = self.region(at).ok_or(Errno::ENOMEM)?;
            // A shared mapping of a file opened for reading only cannot
            // become writable.
            let read_only = region
                .shared
                .as_ref()
                .is_some_and(|shared| shared.read_only);
            if read_only && protection.0.is_some_and(|perms| perms.write) {
                return Err(Errno::EACCES);
            }
            at = region.end;
        }
        self.split(start);
        self.split(end);
        let starts: Vec<u64> = self.regions.range(start..end).map(|(&at, _)| at).collect();
        for at in starts {
            if let Some(region) = self.regions.get_mut(&at) {
                region.protection = protection;
            }
        }
        // Pages already there change too.
        let Some(perms) = protection.0 else {
            self.vm
                .unmap_range(start as usize, (end - start) as usize)
                .map_err(vm_error)?;
            return Ok(());
        };
        let mapped: Vec<usize> = self
            .vm
            .pages()
            .into_iter()
            .map(|(address, _, _)| address)
            .filter(|&address| (start..end).contains(&(address as u64)))
            .collect();
        for (&at, region) in self.regions.range(start..end) {
            let pages: Vec<usize> = mapped
                .iter()
                .copied()
                .filter(|&address| (at..region.end).contains(&(address as u64)))
                .collect();
            // A page still shared copy-on-write stays read-only until
            // written.
            let copies = region.copies_on_write();
            self.vm
                .protect(&pages, |_, alone| {
                    if perms.write && copies && !alone {
                        VmPerms {
                            write: false,
                            ..perms
                        }
                    } else {
                        perms
                    }
                })
                .map_err(vm_error)?;
        }
        Ok(())
    }
}

impl Drop for Memory {
    /// The process's end, or `execve`: shared file mappings go to their
    /// files.
    fn drop(&mut self) {
        let _ = self.write_back(0, USER_END as u64);
    }
}
