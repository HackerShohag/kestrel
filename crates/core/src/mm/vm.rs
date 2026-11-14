// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! User address spaces and the frames mapped into them.
//!
//! User memory is untyped: its contents can change at any moment, because
//! user code on another CPU may be writing to it. The core therefore never
//! forms a Rust reference to it. All access is by copying bytes in and out
//! through the direct map, which also means the kernel never dereferences a
//! user address and supervisor-mode access prevention can stay on.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicU64, Ordering};

use super::kspace::{self, DirectMap};
use super::page_table::{MapError, Mapper, PageSize, PteFlags};
use super::{PAGE_SIZE, frame, phys_to_virt};
use crate::arch::{self, apic, regs};
use crate::cpu::{self, CpuLocal};
use crate::irq::VECTOR_TLB_FLUSH;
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

/// A reference-counted physical frame of untyped memory, for user pages.
#[derive(Clone)]
pub struct UFrame(Arc<FrameOwner>);

impl UFrame {
    /// Allocate a zero-filled frame.
    pub fn alloc_zeroed() -> Option<UFrame> {
        let paddr = frame::alloc_zeroed(0)?;
        Some(UFrame(Arc::new(FrameOwner { paddr })))
    }

    /// Physical address of the frame.
    pub fn paddr(&self) -> usize {
        self.0.paddr
    }

    fn check(offset: usize, len: usize) -> Result<(), VmError> {
        match offset.checked_add(len) {
            Some(end) if end <= PAGE_SIZE => Ok(()),
            _ => Err(VmError::OutOfBounds),
        }
    }

    /// Copy bytes out of the frame, starting at `offset`.
    pub fn read_bytes(&self, offset: usize, buffer: &mut [u8]) -> Result<(), VmError> {
        Self::check(offset, buffer.len())?;
        let source = (phys_to_virt(self.0.paddr) + offset) as *const u8;
        // SAFETY: the source range lies inside this frame, which is alive
        // and mapped by the direct map; the destination is a valid slice.
        // The copy is done by an opaque instruction, so concurrent writes by
        // user code only make the copied bytes unpredictable.
        unsafe { arch::copy_bytes(buffer.as_mut_ptr(), source, buffer.len()) };
        Ok(())
    }

    /// Copy bytes into the frame, starting at `offset`.
    pub fn write_bytes(&self, offset: usize, data: &[u8]) -> Result<(), VmError> {
        Self::check(offset, data.len())?;
        let target = (phys_to_virt(self.0.paddr) + offset) as *mut u8;
        // SAFETY: as in `read_bytes`, with the frame as the destination. No
        // Rust reference to the frame's contents exists anywhere.
        unsafe { arch::copy_bytes(target, data.as_ptr(), data.len()) };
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
    /// CPUs that have this address space loaded, one bit per CPU index.
    active: AtomicU64,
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
#[derive(Clone)]
pub struct VmSpace {
    inner: Arc<VmInner>,
}

impl VmSpace {
    /// Create an empty address space that shares the kernel half.
    pub fn new() -> Option<VmSpace> {
        let mut mapper = Mapper::new(DirectMap)?;
        // SAFETY: the kernel root is a valid top-level table inside the
        // direct map. Its upper-half entries are never changed after
        // `kspace::init`, so the copy stays accurate.
        unsafe { mapper.copy_upper_half_from(kspace::root()) };
        let root = mapper.root();
        Some(VmSpace {
            inner: Arc::new(VmInner {
                tables: SpinLock::new(Tables {
                    mapper: Some(mapper),
                    frames: BTreeMap::new(),
                }),
                root,
                active: AtomicU64::new(0),
            }),
        })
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
        mapper.map(vaddr, frame.paddr(), PageSize::Size4K, perms.flags())?;
        frames.insert(vaddr, (frame, perms));
        // A page that was not present is not cached anywhere: no flush.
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
        self.flush(vaddr);
        Ok(frame)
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
            done += len;
        }
        Ok(())
    }

    /// Load this address space on the calling CPU, if it is not already.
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
        // SAFETY: the tables share the kernel half, so everything the
        // kernel is using stays mapped at the same addresses.
        unsafe { regs::write_cr3(self.inner.root) };
        cpu.active_vm.set(Some(self.inner.clone()));
        if let Some(previous) = current {
            previous.active.fetch_and(!bit, Ordering::SeqCst);
        }
    }

    /// Remove the translation for `vaddr` from every CPU that has this
    /// address space loaded.
    fn flush(&self, vaddr: usize) {
        let irq = IrqGuard::new();
        let cpu = cpu::local(&irq);
        // The page-table write that precedes this call may still sit in
        // this CPU's store buffer, where a plain load of `active` would not
        // wait for it: a CPU that is loading the address space right now
        // could then be missed here and still walk the old entry. A locked
        // read-modify-write drains the store buffer first, so either that
        // CPU's announcement is seen here or its page walks see the new
        // entry.
        let active = self.inner.active.fetch_or(0, Ordering::SeqCst);
        if active & (1 << cpu.index()) != 0 {
            arch::flush_page(vaddr);
        }
        shoot_down(cpu, active & !(1 << cpu.index()));
    }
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
        apic::send_ipi(target.apic_id.load(Ordering::Acquire), VECTOR_TLB_FLUSH);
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

/// Serve the flush requests made to the calling CPU so far.
pub(crate) fn handle_flush_request(cpu: &CpuLocal) {
    let requested = cpu.flush_requested.load(Ordering::SeqCst);
    if cpu.flush_done.load(Ordering::SeqCst) < requested {
        arch::flush_all();
        cpu.flush_done.fetch_max(requested, Ordering::SeqCst);
    }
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
            // SAFETY: the kernel root maps everything the kernel uses.
            unsafe { regs::write_cr3(kspace::root()) };
            previous
                .active
                .fetch_and(!(1 << cpu.index()), Ordering::SeqCst);
        }
        previous
    };
    // Freeing a whole address space can take a while; do it with
    // interrupts enabled again.
    drop(previous);
}
