// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! DMA: memory that devices reach, confined by the IOMMU.
//!
//! A device that masters the bus reads and writes memory without the CPU.
//! Without an IOMMU it reaches all of physical memory, so the core lets a
//! PCI function master the bus only while its requests are translated by
//! an IOMMU through an address space of the core's, a [`DmaSpace`]. What a
//! space maps are [`DmaBuffer`]s: memory the core allocated for that, or
//! pages of a program's that are to be read or written ([`PinnedPages`]),
//! which hold no Rust object either. Whatever its driver tells it, a device
//! cannot reach a Rust object, a page table or another domain's memory. A request for an
//! address the space does not map is blocked and recorded ([`faults`]).
//!
//! The handles are names. Spaces and buffers live in tables of the core's,
//! and a handle that outlives what it names panics on use. Destroying a
//! space (dropping its handle, or the end of the domain that made it) first
//! stops every function attached to it from mastering the bus and detaches
//! it, then unmaps and frees everything. That is what makes a space safe to
//! keep in a domain whose heap is thrown away without destructors.
//!
//! What a device wrote can outlive the device's access to it: a
//! [`DmaLease`] keeps a buffer's memory for the CPU to read after the
//! buffer is gone.
//!
//! Devices that are not PCI functions (a phone's controllers) reach the
//! IOMMU through *streams*: the device tree's `iommus` names them. Such a
//! device has no bus-master bit to hold back; instead the IOMMU blocks its
//! streams until they are attached to a space. Its driver claims it as a
//! [`DmaMaster`], once, and only if its streams match no other claimed
//! master's or the core's own.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::ops::Range;
use core::sync::atomic::{AtomicU64, Ordering};

use crate::arch::iommu;
use crate::exchange::{Loaned, View};
use crate::io::{Claim, IoError};
use crate::mm::iova::Ranges;
use crate::mm::pinned::PinnedPages;
use crate::mm::{PAGE_SIZE, frame, in_kernel_heap, kspace, phys_to_virt, shared};
use crate::pci::PciFunction;
pub use crate::streams::Stream;
use crate::streams::streams_of;
use crate::sync::SpinLock;

/// The first IO address handed out. Low, because simple devices drive
/// only a few address bits (QEMU's `edu` device: 28).
const IO_BASE: u64 = 0x10_0000;
/// The largest buffer, in bytes.
pub const MAX_BUFFER: usize = 1 << 20;
/// A device reaches no more than 1 GiB of IO addresses in one space.
const IO_LIMIT: u64 = 1 << 30;

/// A request the IOMMU blocked.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DmaFault {
    /// The requester identifier of the function (bus, device, function),
    /// or the stream identifier of a [`DmaMaster`].
    pub requester: u16,
    /// The IO address it asked for, to the page.
    pub address: u64,
    pub write: bool,
}

/// IO page tables, in the entry format of the architecture's IOMMU.
struct IoTable {
    root: usize,
    levels: usize,
}

impl IoTable {
    fn new() -> Option<IoTable> {
        Some(IoTable {
            root: frame::alloc_zeroed(0)?,
            levels: iommu::levels(),
        })
    }

    fn entry(table: usize, index: usize) -> *mut u64 {
        (phys_to_virt(table) + index * 8) as *mut u64
    }

    fn read(table: usize, index: usize) -> u64 {
        // SAFETY: `table` is a table frame of this tree, allocated by it and
        // in the direct map; `index` is below 512. The IOMMU only reads it.
        unsafe { Self::entry(table, index).read_volatile() }
    }

    /// Write an entry, which the IOMMU sees only after [`Self::sync`].
    fn put(table: usize, index: usize, value: u64) {
        // SAFETY: as in `read`. Only this tree writes its tables, under the
        // lock of the space that owns it.
        unsafe { Self::entry(table, index).write_volatile(value) };
    }

    /// Make the entries `range` of `table` visible to the IOMMU: all at
    /// once, as many share a cache line and each round is a barrier.
    fn sync(table: usize, range: Range<usize>) {
        iommu::sync(Self::entry(table, range.start) as usize, range.len() * 8);
    }

    fn write(table: usize, index: usize, value: u64) {
        Self::put(table, index, value);
        Self::sync(table, index..index + 1);
    }

    /// The `pages` pages from `address` on, cut where another last-level
    /// table begins: the address of each piece and its entries there.
    fn pieces(address: u64, pages: usize) -> impl Iterator<Item = (u64, Range<usize>)> {
        let mut page = 0;
        core::iter::from_fn(move || {
            if page == pages {
                return None;
            }
            let at = address + (page * PAGE_SIZE) as u64;
            let first = Self::index(at, 0);
            let count = (512 - first).min(pages - page);
            page += count;
            Some((at, first..first + count))
        })
    }

    fn index(address: u64, level: usize) -> usize {
        (address >> (12 + 9 * level)) as usize & 511
    }

    /// The last-level table for `address`, made if it is not there.
    fn last_table(&mut self, address: u64) -> Option<usize> {
        let mut table = self.root;
        for level in (1..self.levels).rev() {
            let index = Self::index(address, level);
            let entry = Self::read(table, index);
            table = if entry & 1 != 0 {
                (entry & iommu::ADDRESS_MASK) as usize
            } else {
                let next = frame::alloc_zeroed(0)?;
                iommu::sync(phys_to_virt(next), PAGE_SIZE);
                Self::write(table, index, iommu::table_entry(next));
                next
            };
        }
        Some(table)
    }

    /// Map the pages from `address` on to the frames `paddrs`. On `None`,
    /// for want of memory, some of them are mapped.
    fn map(
        &mut self,
        address: u64,
        mut paddrs: impl ExactSizeIterator<Item = usize>,
        writable: bool,
    ) -> Option<()> {
        for (at, entries) in Self::pieces(address, paddrs.len()) {
            let table = self.last_table(at)?;
            for (index, paddr) in entries.clone().zip(&mut paddrs) {
                Self::put(table, index, iommu::leaf_entry(paddr, writable));
            }
            Self::sync(table, entries);
        }
        Some(())
    }

    /// Unmap the `pages` pages from `address` on. The IOMMU may still have
    /// them cached until the space is flushed.
    fn unmap(&mut self, address: u64, pages: usize) {
        for (at, entries) in Self::pieces(address, pages) {
            let Some(table) = self.find_last_table(at) else {
                continue;
            };
            for index in entries.clone() {
                Self::put(table, index, 0);
            }
            Self::sync(table, entries);
        }
    }

    /// The last-level table for `address`, if it is there.
    fn find_last_table(&self, address: u64) -> Option<usize> {
        let mut table = self.root;
        for level in (1..self.levels).rev() {
            let entry = Self::read(table, Self::index(address, level));
            if entry & 1 == 0 {
                return None;
            }
            table = (entry & iommu::ADDRESS_MASK) as usize;
        }
        Some(table)
    }

    /// Free the tables. Nothing may use them any more.
    fn free(self) {
        fn free_level(table: usize, level: usize) {
            if level > 0 {
                for index in 0..512 {
                    let entry = IoTable::read(table, index);
                    if entry & 1 != 0 {
                        free_level((entry & iommu::ADDRESS_MASK) as usize, level - 1);
                    }
                }
            }
            // SAFETY: the table frame belongs to this tree, which nothing
            // uses any more (the caller's contract).
            unsafe { frame::free(table, 0) };
        }
        free_level(self.root, self.levels - 1);
    }
}

struct Buffer {
    generation: u64,
    /// Where its first page is mapped.
    address: u64,
    /// How many pages it has.
    count: usize,
    /// The handle looks at the memory through a view of this, so it needs
    /// no lock of the space's, and finds the memory gone when this is.
    memory: Loaned<Arc<Pages>>,
}

/// The memory of a buffer. The buffer lets go of it only when no device
/// reaches it any more.
enum Pages {
    Own(OwnPages),
    /// A program's, from byte `offset` of them on. The program may have
    /// unmapped them since: they are held here.
    Program {
        pages: Arc<PinnedPages>,
        offset: usize,
    },
}

/// Memory allocated for a buffer. It is freed when the buffer, everybody
/// copying to or from it and every [`DmaLease`] are gone.
struct OwnPages(Vec<Page>);

impl Drop for OwnPages {
    fn drop(&mut self) {
        for &page in &self.0 {
            if page.vaddr == phys_to_virt(page.paddr) {
                // SAFETY: the frame belonged to the buffer alone. No device
                // reaches it: the page was unmapped and the space flushed,
                // or the space was detached from every function, before the
                // buffer let go of it. No handle does: this is the last
                // reference.
                unsafe { frame::free(page.paddr, 0) };
            } else {
                in_kernel_heap(|| UNCACHED.lock().push(page));
            }
        }
    }
}

impl Pages {
    /// Call `each` with the address, the position in the whole and the
    /// length of each piece of the `len` bytes at `offset`, which must be
    /// inside.
    fn pieces(&self, offset: usize, len: usize, mut each: impl FnMut(usize, usize, usize)) {
        let start = match self {
            Pages::Own(_) => offset,
            Pages::Program { offset: first, .. } => first + offset,
        };
        let mut done = 0;
        while done < len {
            let at = start + done;
            let within = at % PAGE_SIZE;
            let chunk = (PAGE_SIZE - within).min(len - done);
            let page = match self {
                Pages::Own(own) => own.0[at / PAGE_SIZE].vaddr,
                Pages::Program { pages, .. } => pages.vaddr(at / PAGE_SIZE),
            };
            each(page + within, done, chunk);
            done += chunk;
        }
    }

    fn read(&self, offset: usize, bytes: &mut [u8]) {
        let target = bytes.as_mut_ptr();
        self.pieces(offset, bytes.len(), |source, done, len| {
            // SAFETY: the source is inside one of the buffer's frames, which
            // `self` keeps, and which hold no Rust object; the target is
            // inside `bytes`. The copy is opaque, so a device or a program
            // writing at the same time is not a data race in Rust's sense.
            unsafe { shared::read(target.add(done), source as *const u8, len) }
        });
    }

    fn write(&self, offset: usize, bytes: &[u8]) {
        let source = bytes.as_ptr();
        self.pieces(offset, bytes.len(), |target, done, len| {
            // SAFETY: as in `read`, the other way round.
            unsafe { shared::write(target as *mut u8, source.add(done), len) }
        });
    }
}

/// A frame of a buffer, and where the CPU reaches it.
#[derive(Clone, Copy)]
struct Page {
    paddr: usize,
    vaddr: usize,
}

/// Pages mapped uncached for devices that do not snoop the caches, ready
/// for reuse. The CPU reaches such a page only through that mapping, so
/// that what it writes reaches memory and what it reads comes from there.
/// (The direct map's cacheable alias stays; the CPU may load lines through
/// it speculatively, but they are clean, and nothing reads them.) The pool
/// never shrinks: the kernel virtual area is not reused, and keeping the
/// mapping is what lets a page be reused at all.
static UNCACHED: SpinLock<Vec<Page>> = SpinLock::new(Vec::new());

/// A zeroed page for a buffer, from the frame pool or, if the IOMMU's
/// devices do not snoop the caches, from [`UNCACHED`]. Call it in the
/// kernel heap.
fn alloc_page() -> Option<Page> {
    if iommu::coherent() {
        let paddr = frame::alloc_zeroed(0)?;
        return Some(Page {
            paddr,
            vaddr: phys_to_virt(paddr),
        });
    }
    if let Some(page) = UNCACHED.lock().pop() {
        // SAFETY: the page is mapped at `vaddr` and belongs to no buffer
        // and no device: it went back to the pool after its space stopped
        // reaching it.
        unsafe { core::ptr::write_bytes(page.vaddr as *mut u8, 0, PAGE_SIZE) };
        return Some(page);
    }
    let paddr = frame::alloc_zeroed(0)?;
    // The zeros are in the cache; put them in memory, where the device and
    // the uncached mapping look, and drop the lines.
    iommu::sync(phys_to_virt(paddr), PAGE_SIZE);
    let Some(vaddr) = kspace::map_write_combining(paddr, PAGE_SIZE) else {
        // SAFETY: the frame was just allocated and nothing maps it: a single
        // page's mapping fails before its entry is written.
        unsafe { frame::free(paddr, 0) };
        return None;
    };
    Some(Page { paddr, vaddr })
}

/// What to map for a buffer.
struct Mapping<I> {
    paddrs: I,
    writable: bool,
    /// Where the buffer starts in the first page.
    offset: usize,
    len: usize,
}

struct Space {
    generation: u64,
    /// The domain heap that made it, or 0 for the kernel.
    owner: u64,
    hardware: iommu::Space,
    table: IoTable,
    /// The IO addresses no buffer has.
    free: Ranges,
    buffers: Vec<Option<Buffer>>,
}

static SPACES: SpinLock<Vec<Option<Space>>> = SpinLock::new(Vec::new());

/// A claimed master: its streams and the space they are attached to.
struct Master {
    claim: Arc<Claim>,
    path: String,
    streams: Vec<Stream>,
    space: Option<(usize, u64)>,
}

static MASTERS: SpinLock<Vec<Option<Master>>> = SpinLock::new(Vec::new());
static GENERATION: AtomicU64 = AtomicU64::new(1);
static FAULTS: SpinLock<Vec<DmaFault>> = SpinLock::new(Vec::new());

/// A device the boot loader left reaching memory: its streams and the
/// physical ranges it reads.
pub(crate) type BootMaster = (Vec<Stream>, Vec<(usize, usize)>);

/// Streams the core keeps for devices of its own ([`IdentitySpace`]).
static CORE_STREAMS: SpinLock<Vec<Stream>> = SpinLock::new(Vec::new());

/// Find the IOMMU and switch translation on with nothing mapped. Runs once
/// on the boot CPU, after PCI enumeration stopped every function from
/// mastering the bus. Devices the boot loader left reading memory that
/// must go on doing so (a display scanning out the framebuffer) keep
/// reaching what they read, and nothing else; every other device the boot
/// loader left reaching memory is blocked.
pub(crate) fn init() {
    iommu::init();
    for (streams, ranges) in iommu::boot_masters() {
        let Some(space) = IdentitySpace::new(streams) else {
            crate::warn!("DMA: no space for a device the boot loader left running");
            continue;
        };
        let mapped = ranges
            .iter()
            .all(|&(paddr, len)| space.map(paddr, len, false));
        if !mapped || !space.attach() {
            crate::warn!("DMA: cannot keep a device the boot loader left running");
        }
        // The boot loader's device runs on; its space stays.
        core::mem::forget(space);
    }
    iommu::seal();
}

/// Order the calling CPU's writes to DMA memory before its later ones as
/// devices see them: a descriptor before the index that publishes it.
/// Register writes (`IoMem`) order themselves.
pub fn write_barrier() {
    crate::arch::dma_write_barrier();
}

/// Order the calling CPU's reads of DMA memory after its earlier ones as
/// devices wrote them: what a descriptor says after the index that says it
/// is done.
pub fn read_barrier() {
    crate::arch::dma_read_barrier();
}

/// Whether the machine has an IOMMU the core drives.
pub fn available() -> bool {
    iommu::levels() > 0
}

/// Whether the IOMMU's devices snoop the CPU caches. If they do not, the
/// CPU reaches [`DmaBuffer`]s uncached, so either side sees what the other
/// wrote as soon as it is written.
pub fn coherent() -> bool {
    iommu::coherent()
}

/// The device tree paths of the claimed [`DmaMaster`]s whose streams are
/// attached to a space, for diagnostics.
pub fn masters() -> Vec<String> {
    in_kernel_heap(|| {
        MASTERS
            .lock()
            .iter()
            .flatten()
            .filter(|master| master.space.is_some())
            .map(|master| master.path.clone())
            .collect()
    })
}

/// Faults kept for whoever asks. A device that floods the IOMMU with bad
/// requests does not get to use up memory with them.
const MAX_FAULTS: usize = 256;

/// Collect what the IOMMU recorded, dropping the oldest beyond
/// [`MAX_FAULTS`].
fn collect_faults(faults: &mut Vec<DmaFault>) {
    in_kernel_heap(|| iommu::take_faults(faults));
    let excess = faults.len().saturating_sub(MAX_FAULTS);
    faults.drain(..excess);
}

/// The requests the IOMMU blocked since the last call, oldest first,
/// without those [`faults_of`] handed out.
pub fn faults() -> Vec<DmaFault> {
    let mut faults = FAULTS.lock();
    collect_faults(&mut faults);
    core::mem::take(&mut *faults)
}

/// The blocked requests of the device with requester identifier
/// `requester` since the last call, oldest first: for whoever watches over
/// one device. Everybody else's stay for [`faults`].
pub fn faults_of(requester: u16) -> Vec<DmaFault> {
    let mut faults = FAULTS.lock();
    collect_faults(&mut faults);
    in_kernel_heap(|| {
        let (of_it, others) = core::mem::take(&mut *faults)
            .into_iter()
            .partition(|fault| fault.requester == requester);
        *faults = others;
        of_it
    })
}

/// An address space for devices. Dropping the handle destroys it.
/// So does the end of the domain that made it, whoever holds the handle
/// then: it gives [`IoError::Gone`].
pub struct DmaSpace {
    slot: usize,
    generation: u64,
}

/// Memory in a [`DmaSpace`] that its devices may read and write. Dropping
/// the handle unmaps and frees it.
pub struct DmaBuffer {
    space: usize,
    space_generation: u64,
    slot: usize,
    generation: u64,
    address: u64,
    len: usize,
    memory: View<Arc<Pages>>,
}

/// The memory of a [`DmaBuffer`], for the CPU to read, for as long as
/// this exists: also after the buffer or its whole space is gone, which
/// ends the device's access at once either way.
///
/// It can be handed to whoever reads what the device wrote, with no copy
/// and with no tie to the device's driver. Until the driver sees that the
/// lease has ended ([`DmaBuffer::is_leased`]) it should not let the device
/// write the buffer again; if it does, the reader gets a mixture.
pub struct DmaLease {
    memory: Arc<Pages>,
    len: usize,
}

impl DmaLease {
    /// Length in bytes.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether there is nothing in it. There always is.
    pub fn is_empty(&self) -> bool {
        false
    }

    /// Read `bytes.len()` bytes at `offset`. Panics if they are not all
    /// inside.
    pub fn read(&self, offset: usize, bytes: &mut [u8]) {
        check_range(offset, bytes.len(), self.len);
        self.memory.read(offset, bytes);
    }
}

/// Copies of at most this many bytes (ring indices, descriptors) go
/// through the stack, see [`DmaBuffer::read`].
const SMALL: usize = 64;

fn check_range(offset: usize, len: usize, size: usize) {
    assert!(
        offset.checked_add(len).is_some_and(|end| end <= size),
        "DMA buffer access outside the buffer"
    );
}

fn space(spaces: &mut [Option<Space>], slot: usize, generation: u64) -> Option<&mut Space> {
    spaces
        .get_mut(slot)?
        .as_mut()
        .filter(|space| space.generation == generation)
}

/// A new space that maps nothing, made by domain heap `owner` (0: the
/// kernel).
fn new_space(owner: u64) -> Result<(usize, u64), IoError> {
    in_kernel_heap(|| {
        let mut spaces = SPACES.lock();
        let slot = spaces
            .iter()
            .position(Option::is_none)
            .unwrap_or(spaces.len());
        if slot >= iommu::max_spaces() {
            return Err(IoError::OutOfMemory);
        }
        let table = IoTable::new().ok_or(IoError::OutOfMemory)?;
        let Some(hardware) = iommu::create(slot as u16 + 1, table.root) else {
            table.free();
            return Err(IoError::OutOfMemory);
        };
        let generation = GENERATION.fetch_add(1, Ordering::Relaxed);
        let space = Space {
            generation,
            owner,
            hardware,
            table,
            free: Ranges::new(IO_BASE, IO_LIMIT),
            buffers: Vec::new(),
        };
        if slot == spaces.len() {
            spaces.push(Some(space));
        } else {
            spaces[slot] = Some(space);
        }
        Ok((slot, generation))
    })
}

impl DmaSpace {
    /// A new space that maps nothing.
    pub fn new() -> Result<DmaSpace, IoError> {
        if !available() {
            return Err(IoError::NoIommu);
        }
        // Who is asking, before the switch to the kernel heap.
        let owner = crate::mm::domain_heap::current_owner();
        new_space(owner).map(|(slot, generation)| DmaSpace { slot, generation })
    }

    /// Allocate `len` bytes of zeroed memory, mapped for the space's
    /// devices at an IO address the core chooses. Read-only buffers are
    /// for data that goes to the device.
    pub fn allocate(&self, len: usize, writable: bool) -> Result<DmaBuffer, IoError> {
        if len == 0 || len > MAX_BUFFER {
            return Err(IoError::BadRange);
        }
        let pages = len.div_ceil(PAGE_SIZE);
        in_kernel_heap(|| {
            let mut spaces = SPACES.lock();
            let space = space(&mut spaces, self.slot, self.generation).ok_or(IoError::Gone)?;
            let mut own = OwnPages(Vec::with_capacity(pages));
            for _ in 0..pages {
                own.0.push(alloc_page().ok_or(IoError::OutOfMemory)?);
            }
            let paddrs: Vec<usize> = own.0.iter().map(|page| page.paddr).collect();
            let mapping = Mapping {
                paddrs: paddrs.into_iter(),
                writable,
                offset: 0,
                len,
            };
            self.insert(space, mapping, Pages::Own(own))
        })
    }

    /// Map `len` bytes of a program's memory from byte `offset` of `pages`
    /// on, for the space's devices to read, and to write if `writable`,
    /// until the buffer is dropped or the space is destroyed. A device
    /// reaches whole pages, so also what the program has beside those
    /// bytes in the first and the last.
    ///
    /// `Unsupported` where devices do not snoop the CPU's caches, through
    /// which the program sees its memory. `BadRange` if the bytes are not
    /// all inside, are more than [`MAX_BUFFER`] or none, or are to be
    /// written but were not pinned for that.
    pub fn map(
        &self,
        pages: &Arc<PinnedPages>,
        offset: usize,
        len: usize,
        writable: bool,
    ) -> Result<DmaBuffer, IoError> {
        if !iommu::coherent() {
            return Err(IoError::Unsupported);
        }
        let end = offset
            .checked_add(len)
            .filter(|&end| end <= pages.len())
            .ok_or(IoError::BadRange)?;
        if len == 0 || len > MAX_BUFFER || (writable && !pages.is_written()) {
            return Err(IoError::BadRange);
        }
        in_kernel_heap(|| {
            let mut spaces = SPACES.lock();
            let space = space(&mut spaces, self.slot, self.generation).ok_or(IoError::Gone)?;
            let mapping = Mapping {
                paddrs: (offset / PAGE_SIZE..end.div_ceil(PAGE_SIZE)).map(|page| pages.paddr(page)),
                writable,
                offset: offset % PAGE_SIZE,
                len,
            };
            let held = Pages::Program {
                pages: pages.clone(),
                offset,
            };
            self.insert(space, mapping, held)
        })
    }

    /// Map a buffer over `memory` in `space`, which this names.
    fn insert(
        &self,
        space: &mut Space,
        mapping: Mapping<impl ExactSizeIterator<Item = usize>>,
        memory: Pages,
    ) -> Result<DmaBuffer, IoError> {
        let Mapping {
            paddrs,
            writable,
            offset,
            len,
        } = mapping;
        let count = paddrs.len();
        // An unmapped page after each buffer catches a device that runs
        // past its end.
        let size = (count as u64 + 1) * PAGE_SIZE as u64;
        let address = space.free.take(size).ok_or(IoError::OutOfMemory)?;
        let mapped = space.table.map(address, paddrs, writable);
        let memory = match mapped {
            Some(()) => Loaned::try_new(Arc::new(memory)),
            None => Err(Arc::new(memory)),
        };
        let memory = match memory {
            Ok(memory) => memory,
            Err(memory) => {
                unmap(space, address, count);
                space.free.give(address, size);
                drop(memory);
                return Err(IoError::OutOfMemory);
            }
        };
        let view = memory.view();
        let generation = GENERATION.fetch_add(1, Ordering::Relaxed);
        let buffer = Buffer {
            generation,
            address,
            count,
            memory,
        };
        let slot = match space.buffers.iter().position(Option::is_none) {
            Some(slot) => {
                space.buffers[slot] = Some(buffer);
                slot
            }
            None => {
                space.buffers.push(Some(buffer));
                space.buffers.len() - 1
            }
        };
        Ok(DmaBuffer {
            space: self.slot,
            space_generation: self.generation,
            slot,
            generation,
            address: address + offset as u64,
            len,
            memory: view,
        })
    }

    /// Translate `function`'s requests through this space from now on, and
    /// let it master the bus when its driver asks
    /// ([`PciFunction::set_bus_master`]). A function is in one space at a
    /// time: attaching it elsewhere moves it.
    pub fn attach(&self, function: &PciFunction) -> Result<(), IoError> {
        let mut spaces = SPACES.lock();
        let space = space(&mut spaces, self.slot, self.generation).ok_or(IoError::Gone)?;
        let hardware = space.hardware;
        function.attach((self.slot, self.generation), |segment, requester| {
            iommu::attach(hardware, segment, requester)
        })
    }

    /// Translate `master`'s streams through this space from now on. A
    /// master is in one space at a time: attaching it elsewhere moves it.
    pub fn attach_master(&self, master: &DmaMaster) -> Result<(), IoError> {
        let spaces = SPACES.lock();
        let hardware = spaces
            .get(self.slot)
            .and_then(Option::as_ref)
            .filter(|space| space.generation == self.generation)
            .ok_or(IoError::Gone)?
            .hardware;
        let mut masters = MASTERS.lock();
        let record = master.record(&mut masters);
        if !iommu::attach_streams(hardware, &record.streams) {
            return Err(IoError::NoIommu);
        }
        record.space = Some((self.slot, self.generation));
        Ok(())
    }
}

impl Drop for DmaSpace {
    fn drop(&mut self) {
        destroy(self.slot, self.generation);
    }
}

/// Destroy a space: its functions stop mastering the bus and leave it,
/// then its buffers and tables go.
fn destroy(slot: usize, generation: u64) {
    let removed = {
        let mut spaces = SPACES.lock();
        match spaces.get_mut(slot) {
            Some(entry)
                if entry
                    .as_ref()
                    .is_some_and(|space| space.generation == generation) =>
            {
                entry.take()
            }
            _ => None,
        }
    };
    let Some(space) = removed else {
        return;
    };
    // No function translates through the space any more; after the flush
    // nothing cached does either.
    crate::pci::detach_space((slot, generation));
    for master in MASTERS.lock().iter_mut().flatten() {
        if master.space == Some((slot, generation)) {
            iommu::detach_streams(&master.streams);
            master.space = None;
        }
    }
    iommu::flush(space.hardware);
    iommu::destroy(space.hardware);
    drop(space.buffers);
    space.table.free();
}

/// Unmap the `pages` pages at `address`. When this returns, no device
/// reaches them.
fn unmap(space: &mut Space, address: u64, pages: usize) {
    space.table.unmap(address, pages);
    iommu::flush(space.hardware);
}

/// Destroy the spaces domain heap `owner` made, and let go of the masters
/// it claimed. Called when the heap is destroyed.
pub(crate) fn revoke(owner: u64) {
    for entry in MASTERS.lock().iter_mut() {
        if entry
            .as_ref()
            .is_some_and(|master| master.claim.owner() == owner)
        {
            let master = entry.take().expect("checked above");
            master.claim.revoke();
            if master.space.is_some() {
                iommu::detach_streams(&master.streams);
            }
        }
    }
    let doomed: Vec<(usize, u64)> = in_kernel_heap(|| {
        SPACES
            .lock()
            .iter()
            .enumerate()
            .filter_map(|(slot, space)| {
                space
                    .as_ref()
                    .filter(|space| space.owner == owner)
                    .map(|space| (slot, space.generation))
            })
            .collect()
    });
    for (slot, generation) in doomed {
        destroy(slot, generation);
    }
}

const FREED: &str = "this DMA buffer was freed with its space";

impl DmaBuffer {
    /// Where the space's devices find the buffer.
    pub fn io_address(&self) -> u64 {
        self.address
    }

    /// Length in bytes, as allocated.
    pub fn len(&self) -> usize {
        self.len
    }

    /// Whether the buffer is empty. It never is.
    pub fn is_empty(&self) -> bool {
        false
    }

    /// Read `bytes.len()` bytes at `offset`. Panics if they are not all
    /// inside the buffer or the buffer is gone.
    pub fn read(&self, offset: usize, bytes: &mut [u8]) {
        self.try_read(offset, bytes).expect(FREED);
    }

    /// Write `bytes` at `offset`: an aligned number of 2, 4 or 8 bytes all
    /// at once, as the device sees it. Panics if they do not all fit or the
    /// buffer is gone.
    pub fn write(&self, offset: usize, bytes: &[u8]) {
        self.try_write(offset, bytes).expect(FREED);
    }

    /// [`read`](DmaBuffer::read) for those who use the buffer of a domain
    /// that may end at any time: [`IoError::Gone`] if it has.
    pub fn try_read(&self, offset: usize, bytes: &mut [u8]) -> Result<(), IoError> {
        check_range(offset, bytes.len(), self.len);
        let len = bytes.len();
        if len > SMALL {
            return self
                .memory
                .try_with(|pages| pages.read(offset, bytes))
                .ok_or(IoError::Gone);
        }
        // `bytes` is touched outside the locked part: it may be in the heap
        // of a domain that is gone, and that has to be an ordinary fault.
        let mut small = [0; SMALL];
        self.memory
            .try_with_locked(|pages| pages.read(offset, &mut small[..len]))
            .ok_or(IoError::Gone)?;
        bytes.copy_from_slice(&small[..len]);
        Ok(())
    }

    /// [`write`](DmaBuffer::write), or [`IoError::Gone`].
    pub fn try_write(&self, offset: usize, bytes: &[u8]) -> Result<(), IoError> {
        check_range(offset, bytes.len(), self.len);
        let len = bytes.len();
        if len > SMALL {
            return self
                .memory
                .try_with(|pages| pages.write(offset, bytes))
                .ok_or(IoError::Gone);
        }
        let mut small = [0; SMALL];
        small[..len].copy_from_slice(bytes);
        self.memory
            .try_with_locked(|pages| pages.write(offset, &small[..len]))
            .ok_or(IoError::Gone)
    }

    /// Keep the memory for reading, whatever happens to the buffer. `None`
    /// if the buffer is gone.
    pub fn lease(&self) -> Option<DmaLease> {
        Some(DmaLease {
            memory: self.memory.try_with(Arc::clone)?,
            len: self.len,
        })
    }

    /// Whether a lease of the memory still exists.
    pub fn is_leased(&self) -> bool {
        self.memory
            .try_with_locked(|pages| Arc::strong_count(pages) > 1)
            .unwrap_or(false)
    }
}

impl Drop for DmaBuffer {
    fn drop(&mut self) {
        let mut spaces = SPACES.lock();
        let Some(space) = space(&mut spaces, self.space, self.space_generation) else {
            return;
        };
        let Some(entry) = space.buffers.get_mut(self.slot) else {
            return;
        };
        if entry
            .as_ref()
            .is_none_or(|buffer| buffer.generation != self.generation)
        {
            return;
        }
        let buffer = entry.take().expect("checked above");
        // Once this is done no device reaches the frames, nor the
        // addresses, which another buffer may have from now on. The free
        // ranges are the kernel's, whoever drops the buffer.
        unmap(space, buffer.address, buffer.count);
        let size = (buffer.count as u64 + 1) * PAGE_SIZE as u64;
        in_kernel_heap(|| space.free.give(buffer.address, size));
        drop(spaces);
        drop(buffer.memory);
    }
}

/// A space of the core's own whose IO addresses are physical addresses,
/// for a device whose addresses were chosen without the IOMMU: a display
/// the boot loader left scanning out of the framebuffer. It maps
/// only what the core maps in it, and its streams are the core's: no
/// [`DmaMaster`] can claim them. Dropping it blocks them and destroys the
/// space.
pub(crate) struct IdentitySpace {
    slot: usize,
    generation: u64,
    streams: Vec<Stream>,
}

impl IdentitySpace {
    /// A space for `streams`, which nothing has claimed. They are not
    /// translated through it until [`attach`](IdentitySpace::attach).
    pub(crate) fn new(streams: Vec<Stream>) -> Option<IdentitySpace> {
        if !available() || streams.is_empty() {
            return None;
        }
        let claimed = MASTERS.lock().iter().flatten().any(|master| {
            master
                .streams
                .iter()
                .any(|&held| streams.iter().any(|&stream| stream.overlaps(held)))
        });
        if claimed {
            return None;
        }
        let (slot, generation) = new_space(0).ok()?;
        in_kernel_heap(|| CORE_STREAMS.lock().extend_from_slice(&streams));
        Some(IdentitySpace {
            slot,
            generation,
            streams,
        })
    }

    /// Let the streams reach the `len` bytes at physical address `paddr`
    /// (page aligned) at the same IO address. False if there is no memory
    /// for the tables.
    pub(crate) fn map(&self, paddr: usize, len: usize, writable: bool) -> bool {
        let mut spaces = SPACES.lock();
        let space = space(&mut spaces, self.slot, self.generation).expect("identity spaces stay");
        let frames = (0..len.div_ceil(PAGE_SIZE)).map(|page| paddr + page * PAGE_SIZE);
        let mapped = in_kernel_heap(|| space.table.map(paddr as u64, frames, writable).is_some());
        iommu::flush(space.hardware);
        mapped
    }

    /// Translate the streams through the space from now on.
    pub(crate) fn attach(&self) -> bool {
        let mut spaces = SPACES.lock();
        let space = space(&mut spaces, self.slot, self.generation).expect("identity spaces stay");
        iommu::attach_streams(space.hardware, &self.streams)
    }
}

impl Drop for IdentitySpace {
    fn drop(&mut self) {
        iommu::detach_streams(&self.streams);
        destroy(self.slot, self.generation);
        CORE_STREAMS
            .lock()
            .retain(|held| !self.streams.contains(held));
    }
}

/// A device that reaches memory through streams of the IOMMU: a device
/// tree node with `iommus`. Dropping the handle blocks its streams again
/// and lets go of it.
pub struct DmaMaster {
    slot: usize,
    claim: Arc<Claim>,
}

impl DmaMaster {
    /// Claim the device at device tree path `path`. `NoIommu` if it has no
    /// stream on the IOMMU the core drives, `Busy` if one of its streams is
    /// another claimed master's or the core's own, `BadRange` if there is
    /// no such node or its `iommus` is malformed.
    pub fn claim(path: &str) -> Result<DmaMaster, IoError> {
        let tree = crate::boot::device_tree().ok_or(IoError::NoIommu)?;
        let iommu = iommu::phandle().ok_or(IoError::NoIommu)?;
        let node = tree.find(path).ok_or(IoError::BadRange)?;
        let streams = streams_of(&tree, &node, iommu).ok_or(IoError::BadRange)?;
        if streams.is_empty() {
            return Err(IoError::NoIommu);
        }
        let core = CORE_STREAMS.lock();
        if streams
            .iter()
            .any(|&stream| core.iter().any(|&held| held.overlaps(stream)))
        {
            return Err(IoError::Busy);
        }
        drop(core);
        let claim = Claim::new();
        in_kernel_heap(|| {
            let mut masters = MASTERS.lock();
            let taken = masters.iter().flatten().any(|master| {
                master
                    .streams
                    .iter()
                    .any(|&held| streams.iter().any(|&stream| stream.overlaps(held)))
            });
            if taken {
                return Err(IoError::Busy);
            }
            let master = Master {
                claim: claim.clone(),
                path: String::from(path),
                streams,
                space: None,
            };
            let slot = match masters.iter().position(Option::is_none) {
                Some(slot) => {
                    masters[slot] = Some(master);
                    slot
                }
                None => {
                    masters.push(Some(master));
                    masters.len() - 1
                }
            };
            Ok(DmaMaster { slot, claim })
        })
    }

    /// The master's record, which this handle's claim still holds.
    fn record<'a>(&self, masters: &'a mut [Option<Master>]) -> &'a mut Master {
        self.claim.check();
        masters[self.slot]
            .as_mut()
            .filter(|master| Arc::ptr_eq(&master.claim, &self.claim))
            .expect("a DMA master's record outlives its claim")
    }

    /// Its device tree path.
    pub fn path(&self) -> String {
        self.record(&mut MASTERS.lock()).path.clone()
    }

    /// Its streams.
    pub fn streams(&self) -> Vec<Stream> {
        self.record(&mut MASTERS.lock()).streams.clone()
    }
}

impl Drop for DmaMaster {
    fn drop(&mut self) {
        let mut masters = MASTERS.lock();
        let Some(entry) = masters.get_mut(self.slot) else {
            return;
        };
        if entry
            .as_ref()
            .is_none_or(|master| !Arc::ptr_eq(&master.claim, &self.claim))
        {
            return;
        }
        let master = entry.take().expect("checked above");
        if master.space.is_some() {
            iommu::detach_streams(&master.streams);
        }
    }
}
