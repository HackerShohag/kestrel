// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Structures in DMA memory.
//!
//! A device reads and writes memory as bytes in a layout its
//! specification fixes. [`dma_layout!`] declares a structure in that
//! layout (fields in order, little-endian, nothing between them) and
//! gives it [`Layout`]: how to turn it into bytes and back. [`DmaArray`]
//! keeps an array of such structures in a DMA buffer.
//!
//! ```ignore
//! dma_layout! {
//!     /// A virtqueue descriptor.
//!     pub struct Descriptor { address: u64, len: u32, flags: u16, next: u16 }
//! }
//!
//! let table = DmaArray::<_, Descriptor>::new(space.allocate(16 * 256, false)?)?;
//! table.set(0, Descriptor { address, len, flags: 0, next: 0 });
//! dma::write_barrier(); // before the index that publishes it
//! ```
//!
//! What a device wrote is whatever it wrote: decoding never fails, and the
//! driver checks the values it reads (an index against the queue size,
//! say) before it uses them.

use core::marker::PhantomData;

/// Memory a device reaches: the core's `DmaBuffer` in the kernel, a fake
/// in host tests. Accesses outside it panic.
pub trait DmaMemory {
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn read(&self, offset: usize, bytes: &mut [u8]);
    fn write(&self, offset: usize, bytes: &[u8]);
}

#[cfg(target_os = "none")]
impl DmaMemory for kestrel_core::dma::DmaBuffer {
    fn len(&self) -> usize {
        kestrel_core::dma::DmaBuffer::len(self)
    }
    fn read(&self, offset: usize, bytes: &mut [u8]) {
        kestrel_core::dma::DmaBuffer::read(self, offset, bytes)
    }
    fn write(&self, offset: usize, bytes: &[u8]) {
        kestrel_core::dma::DmaBuffer::write(self, offset, bytes)
    }
}

/// A structure with a fixed layout in device memory.
pub trait Layout: Sized {
    /// Its size in bytes.
    const SIZE: usize;
    /// Write it into `out`, which is `SIZE` bytes long.
    fn encode(&self, out: &mut [u8]);
    /// Read it from `bytes`, which are `SIZE` bytes long.
    fn decode(bytes: &[u8]) -> Self;
}

/// Integers as fields of a [`Layout`]: little-endian.
pub trait Field: Copy + Default {
    const SIZE: usize;
    fn put(self, out: &mut [u8]);
    fn get(bytes: &[u8]) -> Self;
}

macro_rules! field {
    ($($type:ty),*) => {
        $(
            impl Field for $type {
                const SIZE: usize = size_of::<$type>();
                fn put(self, out: &mut [u8]) {
                    out.copy_from_slice(&self.to_le_bytes());
                }
                fn get(bytes: &[u8]) -> Self {
                    let mut raw = [0; size_of::<$type>()];
                    raw.copy_from_slice(bytes);
                    <$type>::from_le_bytes(raw)
                }
            }
        )*
    };
}

field!(u8, u16, u32, u64);

/// Declare a structure in a device's memory layout; see the
/// [module](self) documentation.
#[macro_export]
macro_rules! dma_layout {
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident {
            $(
                $(#[$field_meta:meta])*
                $field:ident: $type:ty
            ),* $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        $vis struct $name {
            $(
                $(#[$field_meta])*
                pub $field: $type,
            )*
        }

        impl $crate::dma::Layout for $name {
            const SIZE: usize = 0 $(+ <$type as $crate::dma::Field>::SIZE)*;

            fn encode(&self, out: &mut [u8]) {
                let mut at = 0;
                $(
                    let size = <$type as $crate::dma::Field>::SIZE;
                    $crate::dma::Field::put(self.$field, &mut out[at..at + size]);
                    at += size;
                )*
                let _ = at;
            }

            fn decode(bytes: &[u8]) -> Self {
                let mut at = 0;
                $(
                    let size = <$type as $crate::dma::Field>::SIZE;
                    let $field = <$type as $crate::dma::Field>::get(&bytes[at..at + size]);
                    at += size;
                )*
                let _ = at;
                $name { $($field),* }
            }
        }
    };
}

/// Why a [`DmaArray`] could not be made.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Unaligned;

/// An array of `T` filling a DMA buffer, element `index` at
/// `index * T::SIZE`.
pub struct DmaArray<M: DmaMemory, T: Layout> {
    memory: M,
    _type: PhantomData<T>,
}

impl<M: DmaMemory, T: Layout> DmaArray<M, T> {
    /// The array over all of `memory`, which has to hold a whole number
    /// of elements.
    pub fn new(memory: M) -> Result<Self, Unaligned> {
        if T::SIZE == 0 || !memory.len().is_multiple_of(T::SIZE) {
            return Err(Unaligned);
        }
        Ok(DmaArray {
            memory,
            _type: PhantomData,
        })
    }

    /// How many elements there are.
    pub fn len(&self) -> usize {
        self.memory.len() / T::SIZE
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn at(&self, index: usize) -> usize {
        assert!(
            index < self.len(),
            "element {index} is outside an array of {}",
            self.len()
        );
        index * T::SIZE
    }

    /// Element `index`, as the memory holds it now.
    pub fn get(&self, index: usize) -> T {
        let mut bytes = alloc::vec![0; T::SIZE];
        self.memory.read(self.at(index), &mut bytes);
        T::decode(&bytes)
    }

    /// Store `value` as element `index`.
    pub fn set(&self, index: usize, value: T) {
        let mut bytes = alloc::vec![0; T::SIZE];
        value.encode(&mut bytes);
        self.memory.write(self.at(index), &bytes);
    }

    /// The memory underneath: its device address, for a start.
    pub fn memory(&self) -> &M {
        &self.memory
    }
}

#[cfg(test)]
mod tests {
    use core::cell::RefCell;

    use super::*;

    struct Fake(RefCell<Vec<u8>>);

    impl DmaMemory for Fake {
        fn len(&self) -> usize {
            self.0.borrow().len()
        }
        fn read(&self, offset: usize, bytes: &mut [u8]) {
            bytes.copy_from_slice(&self.0.borrow()[offset..offset + bytes.len()]);
        }
        fn write(&self, offset: usize, bytes: &[u8]) {
            self.0.borrow_mut()[offset..offset + bytes.len()].copy_from_slice(bytes);
        }
    }

    crate::dma_layout! {
        /// A virtqueue descriptor (virtio 1.2, 2.7.5).
        struct Descriptor {
            address: u64,
            len: u32,
            flags: u16,
            next: u16,
        }
    }

    crate::dma_layout! {
        struct Odd {
            a: u8,
            b: u32,
        }
    }

    #[test]
    fn layouts_are_packed_and_little_endian() {
        assert_eq!(Descriptor::SIZE, 16);
        assert_eq!(Odd::SIZE, 5);
        let descriptor = Descriptor {
            address: 0x1122_3344_5566_7788,
            len: 0x0A0B_0C0D,
            flags: 0x0102,
            next: 7,
        };
        let mut bytes = [0; 16];
        descriptor.encode(&mut bytes);
        assert_eq!(
            bytes,
            [
                0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0x0D, 0x0C, 0x0B, 0x0A, 0x02, 0x01,
                7, 0
            ]
        );
        assert_eq!(Descriptor::decode(&bytes), descriptor);
        let mut odd = [0; 5];
        Odd {
            a: 1,
            b: 0x0203_0405,
        }
        .encode(&mut odd);
        assert_eq!(odd, [1, 5, 4, 3, 2]);
    }

    #[test]
    fn arrays_index_whole_elements() {
        assert_eq!(
            DmaArray::<_, Descriptor>::new(Fake(RefCell::new(vec![0; 40]))).err(),
            Some(Unaligned)
        );
        let table = DmaArray::<_, Descriptor>::new(Fake(RefCell::new(vec![0; 64]))).unwrap();
        assert_eq!(table.len(), 4);
        let entry = Descriptor {
            address: 0x1000,
            len: 512,
            flags: 1,
            next: 3,
        };
        table.set(2, entry);
        assert_eq!(table.get(2), entry);
        assert_eq!(table.get(1), Descriptor::default());
        assert_eq!(table.memory().0.borrow()[32..40], 0x1000u64.to_le_bytes());
    }

    #[test]
    #[should_panic(expected = "outside an array")]
    fn an_index_past_the_end_panics() {
        let table = DmaArray::<_, Descriptor>::new(Fake(RefCell::new(vec![0; 32]))).unwrap();
        table.get(2);
    }
}
