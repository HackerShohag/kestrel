// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Direct memory access: memory a device reads and writes by itself.
//!
//! Linux's `kernel::dma`, on Kestrel's DMA spaces. A device reaches memory
//! only through the IOMMU, and only the [`Coherent`] allocations made for
//! it and the program's memory a request brings along
//! ([`Request::map_data`](crate::block::mq::Request::map_data)): the first
//! allocation for a device claims its streams (the device tree's `iommus`)
//! from the core and points them at an IO address space of the device's
//! own, which lives as long as an allocation does. With no IOMMU that
//! confines the device there is no DMA (`ENODEV`), because an unconfined
//! device reaches all of memory.
//!
//! Where Kestrel differs (see the crate documentation):
//!
//! - The `unsafe` methods are safe: [`Device::dma_set_mask`] and its kin,
//!   since nothing here depends on them for memory safety.
//! - The CPU reaches an allocation by copying, never through a pointer or
//!   a reference: [`Coherent::read`] and [`Coherent::write`] for a single
//!   value, [`Coherent::read_at`], [`Coherent::write_at`],
//!   [`Coherent::read_slice`] and [`Coherent::write_slice`] for a slice.
//!   Linux has `as_ref`/`as_mut` (unsafe) and the `io_project!` family
//!   there. A device may write while the CPU reads, so a reference would
//!   not be sound; a copy is.
//! - [`DmaDevice`] keeps a device's DMA for allocations made later and
//!   by other drivers, where Linux's C drivers pass a `struct device *`.
//! - `CoherentBox`, `Coherent::init` and scatter-gather tables are not
//!   here yet.
//!
//! The memory is zeroed whatever the GFP flags say, and uncached for the
//! CPU when the IOMMU's devices do not snoop the caches, so either side
//! sees the other's writes in order without cache maintenance.

mod pool;

pub use pool::{BufferPool, PoolBuffer};

use core::marker::PhantomData;
use core::sync::atomic::Ordering;

use rust_alloc::sync::Arc;
use rust_alloc::vec;

use crate::device::{self, Bound, Core};
use crate::error::{EINVAL, EIO, ENOMEM, Result};
use crate::transmute::{AsBytes, FromBytes};

/// An address a device uses to reach memory (Linux's `dma_addr_t`).
pub type DmaAddress = u64;

/// What the device may address: the lowest `n` bits set (Linux's
/// `DMA_BIT_MASK(n)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DmaMask(u64);

impl DmaMask {
    /// The mask of the lowest `N` bits; `N` above 64 does not build.
    pub const fn new<const N: u32>() -> Self {
        const { assert!(N <= 64, "Invalid DMA Mask.") };
        match Self::try_new(N) {
            Ok(mask) => mask,
            Err(_) => panic!("Invalid DMA Mask."),
        }
    }

    /// The mask of the lowest `n` bits, or `EINVAL` above 64.
    pub const fn try_new(n: u32) -> Result<Self> {
        Ok(Self(match n {
            0 => 0,
            1..=64 => u64::MAX >> (64 - n),
            _ => return Err(EINVAL),
        }))
    }

    /// The mask's bits.
    pub const fn value(&self) -> u64 {
        self.0
    }
}

/// Attributes of an allocation (Linux's `DMA_ATTR_*`). Kestrel accepts
/// them all and needs none: its allocations are always zeroed, mapped for
/// the CPU, and uncached where that is needed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Attrs(u32);

impl Attrs {
    /// Whether every flag of `flags` is set.
    pub fn contains(self, flags: Attrs) -> bool {
        (self & flags) == flags
    }
}

impl core::ops::BitOr for Attrs {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl core::ops::BitAnd for Attrs {
    type Output = Self;
    fn bitand(self, rhs: Self) -> Self {
        Self(self.0 & rhs.0)
    }
}

impl core::ops::Not for Attrs {
    type Output = Self;
    fn not(self) -> Self {
        Self(!self.0)
    }
}

/// The attribute flags, with Linux's values.
pub mod attrs {
    use super::Attrs;

    /// The device may reorder reads and writes to the memory.
    pub const DMA_ATTR_WEAK_ORDERING: Attrs = Attrs(1 << 1);
    /// Writes may be combined.
    pub const DMA_ATTR_WRITE_COMBINE: Attrs = Attrs(1 << 2);
    /// No CPU mapping is needed.
    pub const DMA_ATTR_NO_KERNEL_MAPPING: Attrs = Attrs(1 << 4);
    /// Leave out the cache maintenance of a mapping.
    pub const DMA_ATTR_SKIP_CPU_SYNC: Attrs = Attrs(1 << 5);
    /// The memory has to be physically contiguous.
    pub const DMA_ATTR_FORCE_CONTIGUOUS: Attrs = Attrs(1 << 6);
    /// Allocate one page at a time.
    pub const DMA_ATTR_ALLOC_SINGLE_PAGES: Attrs = Attrs(1 << 7);
    /// Do not warn when the allocation fails.
    pub const DMA_ATTR_NO_WARN: Attrs = Attrs(1 << 8);
    /// Only privileged accesses of the device may reach the memory.
    pub const DMA_ATTR_PRIVILEGED: Attrs = Attrs(1 << 9);
    /// The memory is a device's registers.
    pub const DMA_ATTR_MMIO: Attrs = Attrs(1 << 10);
}

/// Which way data moves in a mapping.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
#[repr(u32)]
pub enum DataDirection {
    /// Both ways.
    Bidirectional = 0,
    /// From memory to the device.
    ToDevice = 1,
    /// From the device to memory.
    FromDevice = 2,
    /// No data moves.
    None = 3,
}

/// A device on a bus that can do DMA. A bus device implements it with
/// nothing in the body.
pub trait Device<'a>: AsRef<device::Device<Core<'a>>> {
    /// Set what the device can address in streaming mappings.
    fn dma_set_mask(&self, mask: DmaMask) -> Result {
        set_mask(self.as_ref(), mask, false)
    }

    /// Set what the device can address in coherent allocations.
    fn dma_set_coherent_mask(&self, mask: DmaMask) -> Result {
        set_mask(self.as_ref(), mask, true)
    }

    /// Both of the above.
    fn dma_set_mask_and_coherent(&self, mask: DmaMask) -> Result {
        set_mask(self.as_ref(), mask, false)?;
        set_mask(self.as_ref(), mask, true)
    }

    /// Set the largest segment the device takes in one request. Kestrel
    /// has no segmented mappings, so this records nothing.
    fn dma_set_max_seg_size(&self, _size: u32) {}
}

/// A mask that reaches no memory is refused, as Linux refuses a mask its
/// DMA layer cannot honour; any other is kept, and an allocation that
/// falls outside it fails.
fn set_mask(dev: &device::Device<Core<'_>>, mask: DmaMask, coherent: bool) -> Result {
    if mask.value() == 0 {
        return Err(EIO);
    }
    let masks = dev.dma_masks();
    let which = if coherent { &masks.1 } else { &masks.0 };
    which.store(mask.value(), Ordering::Release);
    Ok(())
}

/// The largest buffer the core maps for a device at once: 1 MiB.
pub const MAX_MAPPING_SIZE: usize = 1 << 20;

#[cfg(target_os = "none")]
const _: () = assert!(MAX_MAPPING_SIZE == kestrel_core::dma::MAX_BUFFER);

/// The largest buffer `dev` can have mapped at once (Linux's
/// `dma_max_mapping_size`): [`MAX_MAPPING_SIZE`] for every device, as the
/// core maps buffers for all of them the same way.
pub fn max_mapping_size<Ctx: device::DeviceContext>(dev: &device::Device<Ctx>) -> usize {
    let _ = dev;
    MAX_MAPPING_SIZE
}

/// Order this CPU's writes to DMA memory before its later ones as devices
/// see them (Linux's `dma_wmb`): a descriptor before the index that
/// publishes it.
pub fn dma_wmb() {
    #[cfg(target_os = "none")]
    kestrel_core::dma::write_barrier();
    #[cfg(not(target_os = "none"))]
    core::sync::atomic::fence(Ordering::SeqCst);
}

/// Order this CPU's reads of DMA memory after its earlier ones as devices
/// wrote them (Linux's `dma_rmb`): a descriptor after the index that says
/// it is done.
pub fn dma_rmb() {
    #[cfg(target_os = "none")]
    kestrel_core::dma::read_barrier();
    #[cfg(not(target_os = "none"))]
    core::sync::atomic::fence(Ordering::SeqCst);
}

/// The DMA memory of a device that the CPU reaches too, holding a `T`
/// (or, for `Coherent<[T]>`, a run of them).
///
/// The device must be stopped before the allocation is dropped: after the
/// drop its requests to the memory fault (they are blocked by the IOMMU,
/// not let through to whatever the memory holds next).
pub struct Coherent<T: ?Sized> {
    buffer: backend::Buffer,
    len: usize,
    _type: PhantomData<fn() -> rust_alloc::boxed::Box<T>>,
}

impl<T: ?Sized> Coherent<T> {
    /// The size in bytes.
    pub fn size(&self) -> usize {
        self.buffer.size()
    }

    /// The address that the device uses for the start of the allocation.
    pub fn dma_address(&self) -> DmaAddress {
        self.buffer.address()
    }

    /// Copy `bytes.len()` bytes at byte `offset` out of the allocation.
    /// `EINVAL` if they are not all inside it.
    pub fn read_bytes(&self, offset: usize, bytes: &mut [u8]) -> Result {
        self.check(offset, bytes.len())?;
        self.buffer.try_read(offset, bytes)
    }

    /// Copy `bytes` into the allocation at byte `offset`. `EINVAL` if they
    /// do not all fit.
    pub fn write_bytes(&self, offset: usize, bytes: &[u8]) -> Result {
        self.check(offset, bytes.len())?;
        self.buffer.try_write(offset, bytes)
    }

    fn check(&self, offset: usize, len: usize) -> Result {
        match offset.checked_add(len) {
            Some(end) if end <= self.size() => Ok(()),
            _ => Err(EINVAL),
        }
    }
}

/// A DMA buffer can hold a read's data on its way to the block layer's
/// reader ([`crate::block::mq::Request::lend_data`]).
impl kestrel_blk::Memory for Coherent<[u8]> {
    fn len(&self) -> usize {
        self.size()
    }

    fn read(&self, offset: usize, bytes: &mut [u8]) {
        self.read_bytes(offset, bytes)
            .expect("kestrel_blk::Data reads only inside the memory");
    }

    #[cfg(target_os = "none")]
    fn lease(&self) -> Option<Arc<dyn kestrel_blk::Memory>> {
        Some(Arc::new(Lease(self.buffer.lease()?)))
    }
}

/// A buffer's memory for a reader that may outlive the buffer.
#[cfg(target_os = "none")]
struct Lease(kestrel_core::dma::DmaLease);

#[cfg(target_os = "none")]
impl kestrel_blk::Memory for Lease {
    fn len(&self) -> usize {
        self.0.len()
    }

    fn read(&self, offset: usize, bytes: &mut [u8]) {
        self.0.read(offset, bytes);
    }
}

impl<T: ?Sized> Coherent<T> {
    /// Whether a reader still has a lease of it
    /// ([`kestrel_blk::Memory::lease`]): the device should not write it
    /// again until that has ended. Kestrel's alone.
    pub fn is_leased(&self) -> bool {
        #[cfg(target_os = "none")]
        return self.buffer.is_leased();
        #[cfg(not(target_os = "none"))]
        false
    }
}

impl<T: AsBytes + FromBytes> Coherent<T> {
    fn alloc(dev: &device::Device<Bound>, len: usize) -> Result<backend::Buffer> {
        Self::alloc_in(context(dev)?, dev, len)
    }

    /// `len` `T`s in `context`, the DMA context of `dev`.
    fn alloc_in<C: device::DeviceContext>(
        context: Arc<Context>,
        dev: &device::Device<C>,
        len: usize,
    ) -> Result<backend::Buffer> {
        let size = core::mem::size_of::<T>().checked_mul(len).ok_or(ENOMEM)?;
        if size == 0 {
            return Err(EINVAL);
        }
        let mask = dev.dma_masks().1.load(Ordering::Acquire);
        let buffer = backend::Buffer::new(context, size)?;
        if buffer.address() > mask || size as u64 - 1 > mask - buffer.address() {
            return Err(ENOMEM);
        }
        Ok(buffer)
    }

    /// A zeroed `T` for the device.
    pub fn zeroed_with_attrs(
        dev: &device::Device<Bound>,
        _gfp_flags: crate::alloc::Flags,
        _dma_attrs: Attrs,
    ) -> Result<Self> {
        Ok(Coherent {
            buffer: Self::alloc(dev, 1)?,
            len: 1,
            _type: PhantomData,
        })
    }

    /// [`Coherent::zeroed_with_attrs`] with no attributes.
    pub fn zeroed(dev: &device::Device<Bound>, gfp_flags: crate::alloc::Flags) -> Result<Self> {
        Self::zeroed_with_attrs(dev, gfp_flags, Attrs(0))
    }

    /// `len` zeroed `T`s for the device; `EINVAL` if `len` is 0.
    pub fn zeroed_slice_with_attrs(
        dev: &device::Device<Bound>,
        len: usize,
        _gfp_flags: crate::alloc::Flags,
        _dma_attrs: Attrs,
    ) -> Result<Coherent<[T]>> {
        Ok(Coherent {
            buffer: Self::alloc(dev, len)?,
            len,
            _type: PhantomData,
        })
    }

    /// [`Coherent::zeroed_slice_with_attrs`] with no attributes.
    pub fn zeroed_slice(
        dev: &device::Device<Bound>,
        len: usize,
        gfp_flags: crate::alloc::Flags,
    ) -> Result<Coherent<[T]>> {
        Self::zeroed_slice_with_attrs(dev, len, gfp_flags, Attrs(0))
    }

    /// A copy of `data` for the device.
    pub fn from_slice_with_attrs(
        dev: &device::Device<Bound>,
        data: &[T],
        gfp_flags: crate::alloc::Flags,
        dma_attrs: Attrs,
    ) -> Result<Coherent<[T]>>
    where
        T: Copy,
    {
        let slice = Self::zeroed_slice_with_attrs(dev, data.len(), gfp_flags, dma_attrs)?;
        slice.write_slice(0, data)?;
        Ok(slice)
    }

    /// [`Coherent::from_slice_with_attrs`] with no attributes.
    pub fn from_slice(
        dev: &device::Device<Bound>,
        data: &[T],
        gfp_flags: crate::alloc::Flags,
    ) -> Result<Coherent<[T]>>
    where
        T: Copy,
    {
        Self::from_slice_with_attrs(dev, data, gfp_flags, Attrs(0))
    }

    /// The value, as it is now.
    pub fn read(&self) -> T {
        let mut bytes = vec![0; core::mem::size_of::<T>()];
        self.buffer.read(0, &mut bytes);
        T::from_bytes_copy(&bytes).expect("the buffer is the size of T")
    }

    /// Replace the value.
    pub fn write(&self, value: &T) {
        let mut bytes = vec![0; core::mem::size_of::<T>()];
        value.write_to(&mut bytes);
        self.buffer.write(0, &bytes);
    }
}

impl<T: AsBytes + FromBytes> Coherent<[T]> {
    /// The number of `T`s (not the size in bytes, which is
    /// [`Coherent::size`]).
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.len
    }

    /// The `T` at `index`; `EINVAL` past the end.
    pub fn read_at(&self, index: usize) -> Result<T> {
        let size = core::mem::size_of::<T>();
        if index >= self.len {
            return Err(EINVAL);
        }
        let mut bytes = vec![0; size];
        self.buffer.read(index * size, &mut bytes);
        Ok(T::from_bytes_copy(&bytes).expect("an element is the size of T"))
    }

    /// Replace the `T` at `index`; `EINVAL` past the end.
    pub fn write_at(&self, index: usize, value: &T) -> Result {
        let size = core::mem::size_of::<T>();
        if index >= self.len {
            return Err(EINVAL);
        }
        let mut bytes = vec![0; size];
        value.write_to(&mut bytes);
        self.buffer.try_write(index * size, &bytes)
    }

    /// Copy the `T`s from `index` on into `out`; `EINVAL` if they run past
    /// the end.
    pub fn read_slice(&self, index: usize, out: &mut [T]) -> Result {
        let size = core::mem::size_of::<T>();
        if index
            .checked_add(out.len())
            .is_none_or(|end| end > self.len)
        {
            return Err(EINVAL);
        }
        let mut bytes = vec![0; core::mem::size_of_val(out)];
        self.buffer.try_read(index * size, &mut bytes)?;
        for (item, chunk) in out.iter_mut().zip(bytes.chunks_exact(size)) {
            *item = T::from_bytes_copy(chunk).expect("an element is the size of T");
        }
        Ok(())
    }

    /// Copy `data` into the `T`s from `index` on; `EINVAL` if it runs past
    /// the end.
    pub fn write_slice(&self, index: usize, data: &[T]) -> Result {
        let size = core::mem::size_of::<T>();
        if index
            .checked_add(data.len())
            .is_none_or(|end| end > self.len)
        {
            return Err(EINVAL);
        }
        let mut bytes = vec![0; core::mem::size_of_val(data)];
        for (item, chunk) in data.iter().zip(bytes.chunks_exact_mut(size)) {
            item.write_to(chunk);
        }
        self.buffer.try_write(index * size, &bytes)
    }
}

/// DMA memory that only the device reaches: the CPU has no way in.
pub struct CoherentHandle {
    buffer: backend::Buffer,
}

impl CoherentHandle {
    /// `size` bytes of zeroed memory for the device; `EINVAL` if `size` is
    /// 0.
    pub fn alloc_with_attrs(
        dev: &device::Device<Bound>,
        size: usize,
        _gfp_flags: crate::alloc::Flags,
        _dma_attrs: Attrs,
    ) -> Result<Self> {
        Ok(CoherentHandle {
            buffer: Coherent::<u8>::alloc(dev, size)?,
        })
    }

    /// [`CoherentHandle::alloc_with_attrs`] with no attributes.
    pub fn alloc(
        dev: &device::Device<Bound>,
        size: usize,
        gfp_flags: crate::alloc::Flags,
    ) -> Result<Self> {
        Self::alloc_with_attrs(dev, size, gfp_flags, Attrs(0))
    }

    /// The address that the device uses for the memory.
    pub fn dma_address(&self) -> DmaAddress {
        self.buffer.address()
    }

    /// The size in bytes.
    pub fn size(&self) -> usize {
        self.buffer.size()
    }
}

/// A device's DMA, kept for allocations made later, and by the drivers
/// of other devices: a Kestrel addition. Linux's C drivers pass a
/// `struct device *` around for this (a Qualcomm serial engine maps its
/// buffers on its wrapper's device, which has the `iommus`); a
/// `DmaDevice` is made from the bound device and shared instead. It holds
/// the device's streams and IO address space while it lives; a clone
/// holds them too.
#[derive(Clone)]
pub struct DmaDevice {
    dev: crate::sync::aref::ARef<device::Device>,
    context: Arc<Context>,
}

impl DmaDevice {
    /// The DMA of `dev`; `ENODEV` if no IOMMU confines it.
    pub fn new(dev: &device::Device<Bound>) -> Result<DmaDevice> {
        Ok(DmaDevice {
            dev: dev.into(),
            context: context(dev)?,
        })
    }

    /// The device.
    pub fn dev(&self) -> &device::Device {
        &self.dev
    }

    /// `len` zeroed `T`s for the device, as [`Coherent::zeroed_slice`].
    pub fn zeroed_slice<T: AsBytes + FromBytes>(&self, len: usize) -> Result<Coherent<[T]>> {
        Ok(Coherent {
            buffer: Coherent::<T>::alloc_in(self.context.clone(), &self.dev, len)?,
            len,
            _type: PhantomData,
        })
    }
}

/// Where a device finds memory that is not an allocation of its own but
/// was mapped for one request, as
/// [`Request::map_data`](crate::block::mq::Request::map_data) says it. Only
/// a name: the mapping goes with the request.
#[derive(Clone, Copy, Debug)]
pub struct Mapped {
    address: DmaAddress,
    len: usize,
}

impl Mapped {
    /// The address that the device uses for the first byte.
    pub fn dma_address(&self) -> DmaAddress {
        self.address
    }

    /// The size in bytes.
    pub fn size(&self) -> usize {
        self.len
    }
}

/// The mapping of a program's memory for one request; the memory is the
/// device's to use until this is dropped.
pub(crate) struct SpanMapping(backend::Buffer);

impl SpanMapping {
    /// Map `span` for `dma`'s device, to write if `writable`.
    pub(crate) fn new(
        dma: &DmaDevice,
        span: &kestrel_blk::Span,
        writable: bool,
    ) -> Result<SpanMapping> {
        let buffer = backend::Buffer::map(dma.context.clone(), span, writable)?;
        let mask = dma.dev.dma_masks().0.load(Ordering::Acquire);
        if buffer.address() > mask || span.len() as u64 - 1 > mask - buffer.address() {
            return Err(ENOMEM);
        }
        Ok(SpanMapping(buffer))
    }

    pub(crate) fn mapped(&self) -> Mapped {
        Mapped {
            address: self.0.address(),
            len: self.0.size(),
        }
    }
}

/// Whether devices can reach a program's memory in place: if they snoop
/// the CPU's caches, through which the program sees it.
pub fn maps_in_place() -> bool {
    #[cfg(target_os = "none")]
    return kestrel_core::dma::coherent();
    #[cfg(not(target_os = "none"))]
    true
}

/// What a device's allocations share: its streams, claimed from the core,
/// and the IO address space they are attached to. The device keeps a
/// weak reference, so the claim lasts while an allocation does. A PCI
/// function's context is made by `set_master` and held while its driver
/// is bound; the function itself is the claim.
pub(crate) struct Context {
    #[cfg(target_os = "none")]
    space: kestrel_core::dma::DmaSpace,
    #[cfg(target_os = "none")]
    _master: Option<kestrel_core::dma::DmaMaster>,
}

/// Give PCI function `function`, which `dev` is, a DMA context: a space of
/// its own, attached. Returns the one it has if it has one.
#[cfg(target_os = "none")]
pub(crate) fn pci_context(
    dev: &device::Device<Bound>,
    function: &kestrel_core::pci::PciFunction,
) -> Result<Arc<Context>> {
    let mut held = dev.dma_context().lock();
    if let Some(context) = held.upgrade() {
        return Ok(context);
    }
    let context = Arc::new(backend::pci_context(function)?);
    *held = Arc::downgrade(&context);
    Ok(context)
}

/// The same for a simulated PCI function: it is always behind an IOMMU.
#[cfg(not(target_os = "none"))]
pub(crate) fn pci_context(dev: &device::Device<Bound>) -> Result<Arc<Context>> {
    let mut held = dev.dma_context().lock();
    if let Some(context) = held.upgrade() {
        return Ok(context);
    }
    let context = Arc::new(Context {});
    *held = Arc::downgrade(&context);
    Ok(context)
}

/// The device's context, made on first use.
fn context(dev: &device::Device<Bound>) -> Result<Arc<Context>> {
    let mut held = dev.dma_context().lock();
    if let Some(context) = held.upgrade() {
        return Ok(context);
    }
    let context = Arc::new(backend::context(dev)?);
    *held = Arc::downgrade(&context);
    Ok(context)
}

#[cfg(target_os = "none")]
mod backend {
    use kestrel_core::dma::{DmaBuffer, DmaMaster, DmaSpace};
    use kestrel_core::io::IoError;
    use rust_alloc::sync::Arc;

    use super::Context;
    use crate::device::{self, Bound};
    use crate::error::{EBUSY, ENODEV, ENOMEM, Error, Result};
    use crate::isolation::point;

    fn error(why: IoError) -> Error {
        match why {
            IoError::Busy | IoError::Reserved => EBUSY,
            IoError::OutOfMemory => ENOMEM,
            _ => ENODEV,
        }
    }

    pub(super) fn context(dev: &device::Device<Bound>) -> Result<Context> {
        let node = dev.fwnode().ok_or(ENODEV)?;
        let master = DmaMaster::claim(node.path()).map_err(error)?;
        let space = DmaSpace::new().map_err(error)?;
        space.attach_master(&master).map_err(error)?;
        Ok(Context {
            space,
            _master: Some(master),
        })
    }

    pub(super) fn pci_context(function: &kestrel_core::pci::PciFunction) -> Result<Context> {
        let space = DmaSpace::new().map_err(error)?;
        space.attach(function).map_err(error)?;
        Ok(Context {
            space,
            _master: None,
        })
    }

    /// One allocation. The buffer goes before the context that holds its
    /// space.
    pub(super) struct Buffer {
        buffer: DmaBuffer,
        _context: Arc<Context>,
    }

    impl Buffer {
        pub(super) fn new(context: Arc<Context>, size: usize) -> Result<Buffer> {
            point();
            let buffer = context
                .space
                .allocate(size, true)
                .map_err(|why| match why {
                    IoError::BadRange => ENOMEM,
                    other => error(other),
                })?;
            Ok(Buffer {
                buffer,
                _context: context,
            })
        }

        /// A program's memory instead of an allocation.
        pub(super) fn map(
            context: Arc<Context>,
            span: &kestrel_blk::Span,
            writable: bool,
        ) -> Result<Buffer> {
            point();
            let buffer = context
                .space
                .map(span.pages(), span.offset(), span.len(), writable)
                .map_err(error)?;
            Ok(Buffer {
                buffer,
                _context: context,
            })
        }

        pub(super) fn address(&self) -> u64 {
            self.buffer.io_address()
        }

        pub(super) fn size(&self) -> usize {
            self.buffer.len()
        }

        pub(super) fn read(&self, offset: usize, bytes: &mut [u8]) {
            point();
            self.buffer.read(offset, bytes);
        }

        pub(super) fn write(&self, offset: usize, bytes: &[u8]) {
            point();
            self.buffer.write(offset, bytes);
        }

        pub(super) fn try_read(&self, offset: usize, bytes: &mut [u8]) -> Result {
            point();
            self.buffer.try_read(offset, bytes).map_err(error)
        }

        pub(super) fn try_write(&self, offset: usize, bytes: &[u8]) -> Result {
            point();
            self.buffer.try_write(offset, bytes).map_err(error)
        }

        pub(super) fn lease(&self) -> Option<kestrel_core::dma::DmaLease> {
            self.buffer.lease()
        }

        pub(super) fn is_leased(&self) -> bool {
            self.buffer.is_leased()
        }
    }
}

/// Simulated DMA for host tests: a device has an IOMMU if its node has
/// `iommus`, addresses are handed out upwards from 1 MiB, and [`fake`]
/// lets a test play the device.
#[cfg(not(target_os = "none"))]
mod backend {
    use rust_alloc::sync::Arc;
    use rust_alloc::vec;

    use super::Context;
    use super::fake::{self, Bytes, Memory};
    use crate::device::{self, Bound};
    use crate::error::{ENODEV, ENOMEM, Result};
    use kestrel_core::sync::SpinLock;

    pub(super) fn context(dev: &device::Device<Bound>) -> Result<Context> {
        let node = dev.fwnode().ok_or(ENODEV)?;
        if !node.property_present(c"iommus") {
            return Err(ENODEV);
        }
        Ok(Context {})
    }

    pub(super) struct Buffer {
        memory: Arc<Memory>,
        _context: Arc<Context>,
    }

    impl Buffer {
        pub(super) fn new(context: Arc<Context>, size: usize) -> Result<Buffer> {
            // The core's limit, so that host tests meet it too.
            if size > super::MAX_MAPPING_SIZE {
                return Err(ENOMEM);
            }
            let memory = fake::add(Bytes::Own(SpinLock::new(vec![0; size])));
            Ok(Buffer {
                memory,
                _context: context,
            })
        }

        pub(super) fn map(
            context: Arc<Context>,
            span: &kestrel_blk::Span,
            writable: bool,
        ) -> Result<Buffer> {
            // What the core refuses.
            if span.is_empty() || span.len() > super::MAX_MAPPING_SIZE {
                return Err(ENODEV);
            }
            if writable && !span.is_written() {
                return Err(ENODEV);
            }
            Ok(Buffer {
                memory: fake::add(Bytes::Program(span.clone(), writable)),
                _context: context,
            })
        }

        pub(super) fn address(&self) -> u64 {
            self.memory.address
        }

        pub(super) fn size(&self) -> usize {
            self.memory.bytes.len()
        }

        pub(super) fn read(&self, offset: usize, bytes: &mut [u8]) {
            self.memory.bytes.read(offset, bytes);
        }

        pub(super) fn write(&self, offset: usize, bytes: &[u8]) {
            self.memory.bytes.write(offset, bytes);
        }

        pub(super) fn try_read(&self, offset: usize, bytes: &mut [u8]) -> Result {
            self.read(offset, bytes);
            Ok(())
        }

        pub(super) fn try_write(&self, offset: usize, bytes: &[u8]) -> Result {
            self.write(offset, bytes);
            Ok(())
        }
    }

    impl Drop for Buffer {
        fn drop(&mut self) {
            fake::remove(self.memory.address);
        }
    }
}

/// The device's side of simulated DMA, for host tests.
#[cfg(not(target_os = "none"))]
pub mod fake {
    use core::sync::atomic::{AtomicU64, Ordering};

    use kestrel_core::sync::SpinLock;
    use rust_alloc::sync::Arc;
    use rust_alloc::vec::Vec;

    /// One allocation or mapping as the device sees it.
    pub(super) struct Memory {
        pub(super) address: u64,
        pub(super) bytes: Bytes,
    }

    pub(super) enum Bytes {
        Own(SpinLock<Vec<u8>>),
        /// A program's memory, and whether the device may write it.
        Program(kestrel_blk::Span, bool),
    }

    impl Bytes {
        pub(super) fn len(&self) -> usize {
            match self {
                Bytes::Own(bytes) => bytes.lock().len(),
                Bytes::Program(span, _) => span.len(),
            }
        }

        pub(super) fn read(&self, offset: usize, out: &mut [u8]) {
            match self {
                Bytes::Own(bytes) => {
                    out.copy_from_slice(&bytes.lock()[offset..offset + out.len()]);
                }
                Bytes::Program(span, _) => span.read(offset, out),
            }
        }

        pub(super) fn write(&self, offset: usize, data: &[u8]) {
            match self {
                Bytes::Own(bytes) => {
                    bytes.lock()[offset..offset + data.len()].copy_from_slice(data);
                }
                Bytes::Program(span, _) => span.write(offset, data),
            }
        }

        fn is_writable(&self) -> bool {
            !matches!(self, Bytes::Program(_, false))
        }
    }

    static MEMORY: SpinLock<Vec<Arc<Memory>>> = SpinLock::new(Vec::new());
    static NEXT: AtomicU64 = AtomicU64::new(0x10_0000);
    static MADE: AtomicU64 = AtomicU64::new(0);

    /// A device that can do DMA and nothing else, for tests of a part of a
    /// driver.
    pub fn device() -> super::DmaDevice {
        let mut tree = crate::testing::FdtBuilder::new();
        tree.begin("");
        tree.cells("iommus", &[1, 0x3]);
        tree.end();
        let name = crate::str::CString::try_from_str("dma").expect("a name");
        let node = crate::device::property::FwNode::root(tree.finish());
        let inner = crate::device::DeviceInner::new(name, node);
        let dev = super::device::Device::<super::device::Bound>::from_inner(inner);
        super::DmaDevice::new(&dev).expect("the node has an IOMMU")
    }

    /// How many allocations have been made so far, for tests of drivers
    /// that keep their buffers.
    pub fn allocations() -> u64 {
        MADE.load(Ordering::Relaxed)
    }

    /// How many of the mappings are of a program's memory, for tests of
    /// drivers that map it.
    pub fn mapped_in_place() -> usize {
        let in_place = |memory: &&Arc<Memory>| matches!(memory.bytes, Bytes::Program(..));
        MEMORY.lock().iter().filter(in_place).count()
    }

    pub(super) fn add(bytes: Bytes) -> Arc<Memory> {
        MADE.fetch_add(1, Ordering::Relaxed);
        // A program's memory keeps its place within a page.
        let within = match &bytes {
            Bytes::Own(_) => 0,
            Bytes::Program(span, _) => span.offset() % 4096,
        };
        let pages = (within + bytes.len()).div_ceil(4096) as u64 + 1;
        let memory = Arc::new(Memory {
            address: NEXT.fetch_add(pages * 4096, Ordering::Relaxed) + within as u64,
            bytes,
        });
        MEMORY.lock().push(memory.clone());
        memory
    }

    pub(super) fn remove(address: u64) {
        MEMORY.lock().retain(|memory| memory.address != address);
    }

    fn find(address: u64, len: usize) -> Option<(Arc<Memory>, usize)> {
        let memory = MEMORY.lock();
        memory.iter().find_map(|memory| {
            let offset = usize::try_from(address.checked_sub(memory.address)?).ok()?;
            (offset.checked_add(len)? <= memory.bytes.len()).then(|| (memory.clone(), offset))
        })
    }

    /// What the device reads at `address`, or `None` if no allocation
    /// holds all of it (the IOMMU would block the request).
    pub fn device_read(address: u64, len: usize) -> Option<Vec<u8>> {
        let (memory, offset) = find(address, len)?;
        let mut bytes = rust_alloc::vec![0; len];
        memory.bytes.read(offset, &mut bytes);
        Some(bytes)
    }

    /// The device writes `bytes` at `address`; `false` if no allocation
    /// holds all of it.
    pub fn device_write(address: u64, bytes: &[u8]) -> bool {
        let Some((memory, offset)) = find(address, bytes.len()) else {
            return false;
        };
        if !memory.bytes.is_writable() {
            return false;
        }
        memory.bytes.write(offset, bytes);
        true
    }
}

#[cfg(test)]
mod tests;
