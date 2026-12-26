// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Device registers.
//!
//! A driver maps a device's registers through its bus
//! (`pdev.io_request_by_index(0)?.iomap_sized::<SIZE>()`), which claims
//! them from Kestrel's core, and reads and writes them through [`Io`].
//! An access outside the mapped range panics; Linux rejects it while
//! compiling when the offset is a constant, which Rust's stable compiler
//! cannot do here.
//!
//! In host tests, devices are simulated by [`fake`] regions.

use crate::error::{EINVAL, Result};
use crate::isolation::point;

pub mod mem;
pub mod poll;
pub mod port;
pub mod resource;

pub use resource::Resource;

/// Register access, as Linux's `Io` trait offers it, for a mapping
/// borrowed for `'a`. Writes take the value first, then the offset.
pub trait Io<'a>: Copy {
    /// The size of the mapped range in bytes.
    fn size(self) -> usize;

    #[doc(hidden)]
    fn raw(self) -> &'a RawIo;

    /// Read a byte at `offset`.
    fn read8(self, offset: usize) -> u8 {
        self.raw().read8(offset)
    }
    /// Read 16 bits at `offset`.
    fn read16(self, offset: usize) -> u16 {
        self.raw().read16(offset)
    }
    /// Read 32 bits at `offset`.
    fn read32(self, offset: usize) -> u32 {
        self.raw().read32(offset)
    }
    /// Read 64 bits at `offset`.
    fn read64(self, offset: usize) -> u64 {
        self.raw().read64(offset)
    }
    /// Write a byte at `offset`.
    fn write8(self, value: u8, offset: usize) {
        self.raw().write8(offset, value)
    }
    /// Write 16 bits at `offset`.
    fn write16(self, value: u16, offset: usize) {
        self.raw().write16(offset, value)
    }
    /// Write 32 bits at `offset`.
    fn write32(self, value: u32, offset: usize) {
        self.raw().write32(offset, value)
    }
    /// Write 64 bits at `offset`.
    fn write64(self, value: u64, offset: usize) {
        self.raw().write64(offset, value)
    }

    /// Read 32 bits at `offset`, `EINVAL` if it is outside the range.
    fn try_read32(self, offset: usize) -> Result<u32> {
        fits(self.size(), offset, 4)?;
        Ok(self.read32(offset))
    }
    /// Write 32 bits at `offset`, `EINVAL` if it is outside the range.
    fn try_write32(self, value: u32, offset: usize) -> Result {
        fits(self.size(), offset, 4)?;
        self.write32(value, offset);
        Ok(())
    }
    /// Read a byte at `offset`, `EINVAL` if it is outside the range.
    fn try_read8(self, offset: usize) -> Result<u8> {
        fits(self.size(), offset, 1)?;
        Ok(self.read8(offset))
    }
    /// Write a byte at `offset`, `EINVAL` if it is outside the range.
    fn try_write8(self, value: u8, offset: usize) -> Result {
        fits(self.size(), offset, 1)?;
        self.write8(value, offset);
        Ok(())
    }
    /// Read 16 bits at `offset`, `EINVAL` if it is outside the range.
    fn try_read16(self, offset: usize) -> Result<u16> {
        fits(self.size(), offset, 2)?;
        Ok(self.read16(offset))
    }
    /// Write 16 bits at `offset`, `EINVAL` if it is outside the range.
    fn try_write16(self, value: u16, offset: usize) -> Result {
        fits(self.size(), offset, 2)?;
        self.write16(value, offset);
        Ok(())
    }
    /// Read 64 bits at `offset`, `EINVAL` if it is outside the range.
    fn try_read64(self, offset: usize) -> Result<u64> {
        fits(self.size(), offset, 8)?;
        Ok(self.read64(offset))
    }
    /// Write 64 bits at `offset`, `EINVAL` if it is outside the range.
    fn try_write64(self, value: u64, offset: usize) -> Result {
        fits(self.size(), offset, 8)?;
        self.write64(value, offset);
        Ok(())
    }
}

fn fits(size: usize, offset: usize, width: usize) -> Result {
    match offset.checked_add(width) {
        Some(end) if end <= size && offset.is_multiple_of(width) => Ok(()),
        _ => Err(EINVAL),
    }
}

/// A claimed range of registers: the core's handle in the kernel, a
/// [`fake`] region in host tests.
pub struct RawIo {
    #[cfg(target_os = "none")]
    mem: kestrel_core::io::IoMem,
    #[cfg(not(target_os = "none"))]
    mem: fake::Claim,
}

impl RawIo {
    /// Claim `len` bytes of registers at physical address `start`.
    pub(crate) fn claim(start: u64, len: usize) -> Result<RawIo> {
        let start = usize::try_from(start)?;
        #[cfg(target_os = "none")]
        {
            use kestrel_core::io::IoError;
            let mem = kestrel_core::io::IoMem::claim(start, len).map_err(|error| match error {
                IoError::Busy => crate::error::EBUSY,
                _ => crate::error::EINVAL,
            })?;
            Ok(RawIo { mem })
        }
        #[cfg(not(target_os = "none"))]
        {
            Ok(RawIo {
                mem: fake::claim(start, len)?,
            })
        }
    }

    /// Claim `len` bytes of RAM at `start` that the memory map reserves,
    /// mapped so that writes are gathered.
    pub(crate) fn claim_wc(start: u64, len: usize) -> Result<RawIo> {
        #[cfg(target_os = "none")]
        {
            use kestrel_core::io::IoError;
            let start = usize::try_from(start)?;
            let mem =
                kestrel_core::io::IoMem::claim_write_combining(start, len).map_err(|error| {
                    match error {
                        IoError::Busy => crate::error::EBUSY,
                        _ => crate::error::EINVAL,
                    }
                })?;
            Ok(RawIo { mem })
        }
        #[cfg(not(target_os = "none"))]
        Self::claim(start, len)
    }

    /// Registers the core already claimed (a PCI function's BAR).
    #[cfg(target_os = "none")]
    pub(crate) fn from_core(mem: kestrel_core::io::IoMem) -> RawIo {
        RawIo { mem }
    }

    /// The size of the range.
    pub fn len(&self) -> usize {
        self.mem.len()
    }

    /// Whether the range is empty.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn read8(&self, offset: usize) -> u8 {
        point();
        self.mem.read8(offset)
    }
    fn read16(&self, offset: usize) -> u16 {
        point();
        self.mem.read16(offset)
    }
    fn read32(&self, offset: usize) -> u32 {
        point();
        self.mem.read32(offset)
    }
    fn read64(&self, offset: usize) -> u64 {
        point();
        self.mem.read64(offset)
    }
    fn write8(&self, offset: usize, value: u8) {
        point();
        self.mem.write8(offset, value)
    }
    fn write16(&self, offset: usize, value: u16) {
        point();
        self.mem.write16(offset, value)
    }
    fn write32(&self, offset: usize, value: u32) {
        point();
        self.mem.write32(offset, value)
    }
    fn write64(&self, offset: usize, value: u64) {
        point();
        self.mem.write64(offset, value)
    }
}

/// Simulated devices for host tests: ranges of registers that behave like
/// memory unless a test gives them a model.
#[cfg(not(target_os = "none"))]
pub mod fake {
    use kestrel_core::sync::SpinLock;
    use rust_alloc::boxed::Box;
    use rust_alloc::sync::Arc;
    use rust_alloc::vec;
    use rust_alloc::vec::Vec;

    use crate::error::{EBUSY, ENXIO, Result};

    /// A device's behaviour on an access: given the offset, the width in
    /// bytes and, for a write, the value, it returns what a read gives
    /// (`None` to read the backing bytes) and may change the bytes.
    pub type Model = Box<dyn Fn(&Region, usize, usize, Option<u64>) -> Option<u64> + Send + Sync>;

    /// A simulated range of registers.
    pub struct Region {
        start: usize,
        bytes: SpinLock<Vec<u8>>,
        claimed: SpinLock<bool>,
        model: SpinLock<Option<Arc<Model>>>,
    }

    static REGIONS: SpinLock<Vec<Arc<Region>>> = SpinLock::new(Vec::new());
    static PORTS: SpinLock<Vec<Arc<Region>>> = SpinLock::new(Vec::new());

    /// Add `len` simulated I/O ports at `start`, as [`add`] adds memory.
    pub fn add_ports(start: usize, len: usize) -> Arc<Region> {
        let region = Arc::new(Region {
            start,
            bytes: SpinLock::new(vec![0; len]),
            claimed: SpinLock::new(false),
            model: SpinLock::new(None),
        });
        let mut ports = PORTS.lock();
        ports.retain(|old| old.start != start);
        ports.push(region.clone());
        region
    }

    pub(super) fn claim_ports(start: usize, len: usize) -> Result<Claim> {
        claim_in(&PORTS, start, len)
    }

    /// Add a region of `len` zeroed bytes at `start`. A region already
    /// there at `start` is replaced.
    pub fn add(start: usize, len: usize) -> Arc<Region> {
        let region = Arc::new(Region {
            start,
            bytes: SpinLock::new(vec![0; len]),
            claimed: SpinLock::new(false),
            model: SpinLock::new(None),
        });
        let mut regions = REGIONS.lock();
        regions.retain(|old| old.start != start);
        regions.push(region.clone());
        region
    }

    impl Region {
        /// Read the backing bytes as a little-endian number.
        pub fn get(&self, offset: usize, width: usize) -> u64 {
            let bytes = self.bytes.lock();
            (0..width).fold(0, |value, at| {
                value | u64::from(bytes[offset + at]) << (8 * at)
            })
        }

        /// Write the backing bytes as a little-endian number.
        pub fn set(&self, offset: usize, width: usize, value: u64) {
            let mut bytes = self.bytes.lock();
            for at in 0..width {
                bytes[offset + at] = (value >> (8 * at)) as u8;
            }
        }

        /// Give the region a behaviour.
        pub fn set_model(&self, model: Model) {
            *self.model.lock() = Some(Arc::new(model));
        }

        /// Whether a driver holds it.
        pub fn is_claimed(&self) -> bool {
            *self.claimed.lock()
        }

        fn access(&self, offset: usize, width: usize, write: Option<u64>) -> u64 {
            assert!(
                offset + width <= self.bytes.lock().len(),
                "register access outside the mapped range"
            );
            let model = self.model.lock().clone();
            if let Some(value) = model.and_then(|model| model(self, offset, width, write)) {
                return value;
            }
            match write {
                Some(value) => {
                    self.set(offset, width, value);
                    0
                }
                None => self.get(offset, width),
            }
        }
    }

    /// A driver's hold on part of a region.
    pub struct Claim {
        region: Arc<Region>,
        offset: usize,
        len: usize,
    }

    pub(super) fn claim(start: usize, len: usize) -> Result<Claim> {
        claim_in(&REGIONS, start, len)
    }

    fn claim_in(list: &SpinLock<Vec<Arc<Region>>>, start: usize, len: usize) -> Result<Claim> {
        let regions = list.lock();
        let region = regions
            .iter()
            .find(|region| {
                region.start <= start && start + len <= region.start + region.bytes.lock().len()
            })
            .ok_or(ENXIO)?
            .clone();
        let mut claimed = region.claimed.lock();
        if *claimed {
            return Err(EBUSY);
        }
        *claimed = true;
        drop(claimed);
        Ok(Claim {
            offset: start - region.start,
            region,
            len,
        })
    }

    impl Drop for Claim {
        fn drop(&mut self) {
            *self.region.claimed.lock() = false;
        }
    }

    macro_rules! accessors {
        ($($read:ident $write:ident $type:ty),*) => {
            impl Claim {
                pub(crate) fn len(&self) -> usize {
                    self.len
                }
                $(
                    pub(crate) fn $read(&self, offset: usize) -> $type {
                        let width = core::mem::size_of::<$type>();
                        assert!(offset + width <= self.len, "register access outside the mapped range");
                        self.region.access(self.offset + offset, width, None) as $type
                    }
                    pub(crate) fn $write(&self, offset: usize, value: $type) {
                        let width = core::mem::size_of::<$type>();
                        assert!(offset + width <= self.len, "register access outside the mapped range");
                        self.region.access(self.offset + offset, width, Some(value as u64));
                    }
                )*
            }
        };
    }

    accessors!(read8 write8 u8, read16 write16 u16, read32 write32 u32, read64 write64 u64);
}
