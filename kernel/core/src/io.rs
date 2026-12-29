// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Handles for talking to devices: I/O ports and memory-mapped registers.
//!
//! A handle is obtained by claiming a range. The core refuses ranges it uses
//! itself, ranges whose misuse would break the machine's memory model, and
//! ranges somebody else holds. With a handle, safe code can read and write
//! device registers and nothing else.
//!
//! A device that masters the bus could be programmed through its registers
//! to write anywhere in physical memory. PCI functions master the bus only
//! when the core lets them (see `pci`). Devices that are not PCI and can
//! master the bus are not claimable, or are trusted with their memory
//! until the IOMMU confines them.

use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use kestrel_bootinfo::MemoryKind;

use crate::arch::intc;
use crate::boot;
use crate::mm::{PAGE_SIZE, align_down, align_up, kspace};
use crate::sync::SpinLock;

/// A claim on a range of ports or device memory: who holds it, and
/// whether it has been taken away.
///
/// A claim made while the task is inside a domain belongs to that domain
/// (its heap's identifier). When the domain's heap is destroyed, its
/// claims are revoked: the range is free again for whoever restarts the
/// driver, and a handle that survived the domain (one smuggled out of it)
/// panics on its next use instead of reaching a device that may belong to
/// somebody else by then.
pub(crate) struct Claim {
    owner: u64,
    revoked: AtomicBool,
}

impl Claim {
    pub(crate) fn new() -> Arc<Claim> {
        // Who is claiming, asked before the switch to the kernel heap,
        // which would make it look like the kernel.
        let owner = crate::mm::domain_heap::current_owner();
        crate::mm::in_kernel_heap(|| {
            Arc::new(Claim {
                owner,
                revoked: AtomicBool::new(false),
            })
        })
    }

    /// Panic if the claim has been revoked.
    pub(crate) fn check(&self) {
        assert!(
            !self.is_revoked(),
            "this device handle was revoked when the domain that claimed it ended"
        );
    }

    pub(crate) fn is_revoked(&self) -> bool {
        self.revoked.load(Ordering::Acquire)
    }

    pub(crate) fn revoke(&self) {
        self.revoked.store(true, Ordering::Release);
    }

    /// The domain heap that made the claim, or 0 for the kernel.
    pub(crate) fn owner(&self) -> u64 {
        self.owner
    }
}

/// Revoke every claim that domain heap `owner` holds. Called when the heap
/// is destroyed.
pub(crate) fn revoke(owner: u64) {
    let revoke = |claim: &Arc<Claim>| {
        let held = claim.owner == owner;
        if held {
            claim.revoke();
        }
        !held
    };
    MEMORY_CLAIMS.lock().retain(|(_, _, claim)| revoke(claim));
    #[cfg(target_arch = "x86_64")]
    ports::PORT_CLAIMS
        .lock()
        .retain(|(_, _, claim)| revoke(claim));
    crate::pci::revoke(owner);
    crate::dma::revoke(owner);
}

/// Device memory the core keeps from `IoMem::claim`: ranges it drives
/// itself, such as PCI configuration space, and the registers behind PCI
/// BARs, which are claimed through their function instead (`bar` set).
static RESERVED: SpinLock<Vec<(usize, usize, bool)>> = SpinLock::new(Vec::new());

/// Keep `start..end` from being claimed directly. With `bar`, it can still
/// be claimed through `PciFunction::bar`.
pub(crate) fn reserve(start: usize, end: usize, bar: bool) {
    RESERVED.lock().push((start, end, bar));
}

/// Why a range could not be claimed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum IoError {
    /// The range is empty or wraps around.
    BadRange,
    /// The core reserves the range.
    Reserved,
    /// Another handle covers part of the range.
    Busy,
    /// No memory or address space to map the range.
    OutOfMemory,
    /// The machine has no IOMMU that covers the device, so it may not
    /// master the bus.
    NoIommu,
    /// The device lacks what was asked of it (an MSI capability, say).
    Unsupported,
    /// The driver domain it belonged to has ended.
    Gone,
}

/// I/O ports exist on x86 only.
#[cfg(target_arch = "x86_64")]
mod ports {
    use alloc::sync::Arc;
    use alloc::vec::Vec;

    use super::{Claim, IoError};
    use crate::arch::io;
    use crate::sync::SpinLock;

    /// Port ranges (first, last) that are never handed out.
    const RESERVED_PORTS: &[(u16, u16)] = &[
        // ISA DMA controllers and page registers: they write to memory.
        (0x00, 0x1F),
        (0x80, 0x8F),
        (0xC0, 0xDF),
        // Interrupt controllers, driven by the core.
        (0x20, 0x21),
        (0xA0, 0xA1),
        // Keyboard controller and system control port A: both can switch off
        // address line 20 and reset the machine.
        (0x60, 0x60),
        (0x64, 0x64),
        (0x92, 0x92),
        // Firmware command port: enters system-management mode.
        (0xB2, 0xB3),
        // The console.
        (0x3F8, 0x3FF),
        // PCI configuration access and the reset control register.
        (0xCF8, 0xCFF),
        // Test-harness exit device.
        (0xF4, 0xF7),
    ];

    pub(super) static PORT_CLAIMS: SpinLock<Vec<(u16, u16, Arc<Claim>)>> =
        SpinLock::new(Vec::new());

    fn overlaps<T: PartialOrd>(first: T, last: T, other_first: T, other_last: T) -> bool {
        first <= other_last && other_first <= last
    }

    /// A claimed range of I/O ports. Dropping the handle releases the range.
    pub struct IoPort {
        base: u16,
        len: u16,
        claim: Arc<Claim>,
    }

    impl IoPort {
        /// Claim `len` ports starting at `base`.
        pub fn claim(base: u16, len: u16) -> Result<IoPort, IoError> {
            let last = len
                .checked_sub(1)
                .and_then(|span| base.checked_add(span))
                .ok_or(IoError::BadRange)?;
            if RESERVED_PORTS
                .iter()
                .any(|&(first, end)| overlaps(base, last, first, end))
            {
                return Err(IoError::Reserved);
            }
            let claim = Claim::new();
            let mut claims = PORT_CLAIMS.lock();
            if claims
                .iter()
                .any(|&(first, end, _)| overlaps(base, last, first, end))
            {
                return Err(IoError::Busy);
            }
            claims.push((base, last, claim.clone()));
            Ok(IoPort { base, len, claim })
        }

        /// First port of the range.
        pub fn base(&self) -> u16 {
            self.base
        }

        /// The port at `offset`, after checking that an access of `width` bytes
        /// stays inside the range. Panics otherwise, like slice indexing.
        fn port(&self, offset: u16, width: u16) -> u16 {
            self.claim.check();
            assert!(
                offset.checked_add(width).is_some_and(|end| end <= self.len),
                "port offset {offset} is outside the claimed range"
            );
            self.base + offset
        }

        /// Read a byte from the port at `offset`.
        pub fn read8(&self, offset: u16) -> u8 {
            // SAFETY: the port belongs to this handle's range, which excludes
            // every port whose use could break memory safety.
            unsafe { io::inb(self.port(offset, 1)) }
        }

        /// Read a 16-bit value from the port at `offset`.
        pub fn read16(&self, offset: u16) -> u16 {
            // SAFETY: as in `read8`.
            unsafe { io::inw(self.port(offset, 2)) }
        }

        /// Read a 32-bit value from the port at `offset`.
        pub fn read32(&self, offset: u16) -> u32 {
            // SAFETY: as in `read8`.
            unsafe { io::inl(self.port(offset, 4)) }
        }

        /// Write a byte to the port at `offset`.
        pub fn write8(&self, offset: u16, value: u8) {
            // SAFETY: as in `read8`.
            unsafe { io::outb(self.port(offset, 1), value) }
        }

        /// Write a 16-bit value to the port at `offset`.
        pub fn write16(&self, offset: u16, value: u16) {
            // SAFETY: as in `read8`.
            unsafe { io::outw(self.port(offset, 2), value) }
        }

        /// Write a 32-bit value to the port at `offset`.
        pub fn write32(&self, offset: u16, value: u32) {
            // SAFETY: as in `read8`.
            unsafe { io::outl(self.port(offset, 4), value) }
        }
    }

    impl Drop for IoPort {
        fn drop(&mut self) {
            // A revoked claim is not in the table any more, and the range
            // may belong to somebody else by now.
            PORT_CLAIMS
                .lock()
                .retain(|(_, _, claim)| !Arc::ptr_eq(claim, &self.claim));
        }
    }
}

#[cfg(target_arch = "x86_64")]
pub use ports::IoPort;

static MEMORY_CLAIMS: SpinLock<Vec<(usize, usize, Arc<Claim>)>> = SpinLock::new(Vec::new());

/// How a claimed range is mapped.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Caching {
    /// As device registers.
    Device,
    /// As memory whose writes are gathered.
    WriteCombining,
}

/// Whole pages at `paddr`, mapped at `vaddr` for good.
struct Mapped {
    paddr: usize,
    len: usize,
    caching: Caching,
    vaddr: usize,
}

/// What was mapped for claims, which outlasts them. A driver that starts
/// again claims the same registers again; were they mapped anew each time,
/// every start would cost addresses and, now and then, a page table.
static MAPPED: SpinLock<Vec<Mapped>> = SpinLock::new(Vec::new());

/// The address of `len` bytes at `paddr`, both whole pages, mapping them if
/// no earlier claim had. The caller holds the claim to the range: an older
/// handle to the same address is stopped by its claim, which has ended.
fn map_once(paddr: usize, len: usize, caching: Caching) -> Result<usize, IoError> {
    let mut mapped = MAPPED.lock();
    let earlier = mapped
        .iter()
        .find(|it| it.caching == caching && it.paddr <= paddr && paddr + len <= it.paddr + it.len);
    if let Some(it) = earlier {
        return Ok(it.vaddr + (paddr - it.paddr));
    }
    mapped.try_reserve(1).map_err(|_| IoError::OutOfMemory)?;
    let vaddr = match caching {
        Caching::Device => kspace::map_device(paddr, len),
        Caching::WriteCombining => kspace::map_write_combining(paddr, len),
    }
    .ok_or(IoError::OutOfMemory)?;
    mapped.push(Mapped {
        paddr,
        len,
        caching,
        vaddr,
    });
    Ok(vaddr)
}

/// Whether physical range `start..end` may hold device registers that
/// safe code drives: it must not touch RAM in any state, nor the interrupt
/// controllers, nor what the core reserved. `through_function` is set for
/// a claim of a PCI BAR made through its function.
fn is_device_memory(start: usize, end: usize, through_function: bool) -> bool {
    let ram = boot::memory_regions().iter().any(|region| {
        region.kind != MemoryKind::RESERVED
            && region.kind != MemoryKind::MMIO
            && (region.start as usize) < end
            && start < region.end() as usize
    });
    let reserved = RESERVED
        .lock()
        .iter()
        .any(|&(first, stop, bar)| first < end && start < stop && !(bar && through_function));
    !ram && !reserved && !intc::owns_memory(start, end)
}

/// A claimed range of memory-mapped device registers. Dropping the handle
/// releases the range.
pub struct IoMem {
    paddr: usize,
    /// Address of the first claimed byte in the kernel's address space.
    vaddr: usize,
    len: usize,
    claim: Arc<Claim>,
}

impl IoMem {
    /// Claim `len` bytes of device memory at physical address `paddr`.
    pub fn claim(paddr: usize, len: usize) -> Result<IoMem, IoError> {
        Self::claim_with(paddr, len, false)
    }

    /// Claim the registers behind a PCI BAR, for `PciFunction::bar`.
    pub(crate) fn claim_bar(paddr: usize, len: usize) -> Result<IoMem, IoError> {
        Self::claim_with(paddr, len, true)
    }

    /// Claim `len` bytes of RAM at `paddr` that the memory map marks
    /// reserved, such as the framebuffer a boot loader left, and map it
    /// write-combining: writes are gathered, which makes drawing many
    /// times faster than through a device mapping. Refused for anything
    /// that is not reserved RAM, where gathered or speculative accesses
    /// could reach device registers.
    pub fn claim_write_combining(paddr: usize, len: usize) -> Result<IoMem, IoError> {
        let end = paddr
            .checked_add(len)
            .filter(|&end| len > 0 && end <= 1 << 52)
            .ok_or(IoError::BadRange)?;
        let (first_page, end_page) = (align_down(paddr, PAGE_SIZE), align_up(end, PAGE_SIZE));
        let reserved_ram = boot::memory_regions().iter().any(|region| {
            region.kind == MemoryKind::RESERVED
                && region.start as usize <= first_page
                && end_page <= region.end() as usize
        });
        if !reserved_ram {
            return Err(IoError::Reserved);
        }
        Self::claim_mapped(paddr, len, false, Caching::WriteCombining)
    }

    fn claim_with(paddr: usize, len: usize, bar: bool) -> Result<IoMem, IoError> {
        Self::claim_mapped(paddr, len, bar, Caching::Device)
    }

    fn claim_mapped(
        paddr: usize,
        len: usize,
        bar: bool,
        caching: Caching,
    ) -> Result<IoMem, IoError> {
        let end = paddr
            .checked_add(len)
            .filter(|&end| len > 0 && end <= 1 << 52)
            .ok_or(IoError::BadRange)?;
        // Mappings are whole pages, so the check covers whole pages too.
        let (first_page, end_page) = (align_down(paddr, PAGE_SIZE), align_up(end, PAGE_SIZE));
        if !is_device_memory(first_page, end_page, bar) {
            return Err(IoError::Reserved);
        }
        let claim = Claim::new();
        let mut claims = MEMORY_CLAIMS.lock();
        if claims
            .iter()
            .any(|&(start, stop, _)| first_page < stop && start < end_page)
        {
            return Err(IoError::Busy);
        }
        let base = map_once(first_page, end_page - first_page, caching)?;
        claims.push((first_page, end_page, claim.clone()));
        Ok(IoMem {
            paddr,
            vaddr: base + (paddr - first_page),
            len,
            claim,
        })
    }

    /// Physical address of the first byte.
    pub fn paddr(&self) -> usize {
        self.paddr
    }

    /// Length of the range in bytes.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the range is empty. It never is.
    pub fn is_empty(&self) -> bool {
        false
    }

    /// Address of the register at `offset`, after checking that an access
    /// of `width` bytes is inside the range and aligned. Panics otherwise.
    fn register(&self, offset: usize, width: usize) -> usize {
        self.claim.check();
        assert!(
            offset.checked_add(width).is_some_and(|end| end <= self.len),
            "register offset {offset:#x} is outside the claimed range"
        );
        assert!(
            (self.paddr + offset).is_multiple_of(width),
            "register offset {offset:#x} is not aligned"
        );
        self.vaddr + offset
    }
}

macro_rules! register_access {
    ($read:ident, $write:ident, $type:ty) => {
        impl IoMem {
            #[doc = concat!("Read the `", stringify!($type), "` register at `offset`. Reads of memory after it see what the device wrote before it answered (Linux's `readl`).")]
            pub fn $read(&self, offset: usize) -> $type {
                let address = self.register(offset, size_of::<$type>()) as *const $type;
                // SAFETY: the address is inside this handle's mapping of
                // device memory, checked for bounds and alignment. Device
                // registers are not Rust objects; a volatile access is the
                // way to reach them.
                let value = unsafe { address.read_volatile() };
                crate::arch::dma_read_barrier();
                value
            }

            #[doc = concat!("Write the `", stringify!($type), "` register at `offset`, after every earlier write to memory is visible to devices (Linux's `writel`): a doorbell finds the descriptors written before it.")]
            pub fn $write(&self, offset: usize, value: $type) {
                let address = self.register(offset, size_of::<$type>()) as *mut $type;
                crate::arch::dma_write_barrier();
                // SAFETY: as for reading. The range was checked at claim
                // time to contain no RAM and none of the core's devices.
                unsafe { address.write_volatile(value) }
            }
        }
    };
}

impl IoMem {
    /// Write `values` to consecutive 32-bit registers from `offset`: a
    /// line of pixels, checked once.
    pub fn write32_slice(&self, offset: usize, values: &[u32]) {
        let start = self.register(offset, 4);
        let len = values.len() * 4;
        assert!(
            offset.checked_add(len).is_some_and(|end| end <= self.len),
            "a write of {len} bytes at {offset:#x} runs past the claimed range"
        );
        for (index, &value) in values.iter().enumerate() {
            // SAFETY: every address is inside this handle's mapping, checked
            // above for the whole run, and aligned, as `offset` is.
            unsafe { ((start + 4 * index) as *mut u32).write_volatile(value) };
        }
    }
}

register_access!(read8, write8, u8);
register_access!(read16, write16, u16);
register_access!(read32, write32, u32);
register_access!(read64, write64, u64);

impl Drop for IoMem {
    fn drop(&mut self) {
        // The mapping stays for the next claim ([`map_once`]); nothing can
        // reach it without a handle. A revoked claim is not in the table
        // any more, and the range may belong to somebody else by now.
        MEMORY_CLAIMS
            .lock()
            .retain(|(_, _, claim)| !Arc::ptr_eq(claim, &self.claim));
    }
}
