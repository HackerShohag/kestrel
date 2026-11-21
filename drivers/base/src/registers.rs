// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Typed register blocks.
//!
//! ```ignore
//! registers! {
//!     /// QEMU's edu device.
//!     pub struct Edu {
//!         0x00 => ro identification: u32,
//!         0x04 => rw liveness: u32,
//!         0x60 => wo raise: u32,
//!     }
//! }
//!
//! let edu = Edu::new(function.bar(0)?)?;
//! let id = edu.identification().read();
//! edu.liveness().write(!id);
//! edu.raise().write(1);
//! ```
//!
//! A read-only register has no `write`, a write-only one no `read`: the
//! compiler refuses what the device does not allow. `new` refuses a range
//! smaller than the block, so no access can fall outside it.

use core::marker::PhantomData;

/// Something registers can be read from and written to at offsets: the
/// core's `IoMem` in the kernel, a fake in host tests. Implementations
/// panic on an access outside the range, which [`registers!`] blocks rule
/// out when they are made.
pub trait Io {
    /// The size of the range in bytes.
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    fn read8(&self, offset: usize) -> u8;
    fn read16(&self, offset: usize) -> u16;
    fn read32(&self, offset: usize) -> u32;
    fn read64(&self, offset: usize) -> u64;
    fn write8(&self, offset: usize, value: u8);
    fn write16(&self, offset: usize, value: u16);
    fn write32(&self, offset: usize, value: u32);
    fn write64(&self, offset: usize, value: u64);
}

#[cfg(target_os = "none")]
impl Io for kestrel_core::io::IoMem {
    fn len(&self) -> usize {
        kestrel_core::io::IoMem::len(self)
    }
    fn read8(&self, offset: usize) -> u8 {
        kestrel_core::io::IoMem::read8(self, offset)
    }
    fn read16(&self, offset: usize) -> u16 {
        kestrel_core::io::IoMem::read16(self, offset)
    }
    fn read32(&self, offset: usize) -> u32 {
        kestrel_core::io::IoMem::read32(self, offset)
    }
    fn read64(&self, offset: usize) -> u64 {
        kestrel_core::io::IoMem::read64(self, offset)
    }
    fn write8(&self, offset: usize, value: u8) {
        kestrel_core::io::IoMem::write8(self, offset, value)
    }
    fn write16(&self, offset: usize, value: u16) {
        kestrel_core::io::IoMem::write16(self, offset, value)
    }
    fn write32(&self, offset: usize, value: u32) {
        kestrel_core::io::IoMem::write32(self, offset, value)
    }
    fn write64(&self, offset: usize, value: u64) {
        kestrel_core::io::IoMem::write64(self, offset, value)
    }
}

/// A register width: `u8`, `u16`, `u32` or `u64`.
pub trait Width: Copy {
    const SIZE: usize;
    fn read<R: Io + ?Sized>(io: &R, offset: usize) -> Self;
    fn write<R: Io + ?Sized>(io: &R, offset: usize, value: Self);
}

macro_rules! width {
    ($type:ty, $read:ident, $write:ident) => {
        impl Width for $type {
            const SIZE: usize = size_of::<$type>();
            fn read<R: Io + ?Sized>(io: &R, offset: usize) -> Self {
                io.$read(offset)
            }
            fn write<R: Io + ?Sized>(io: &R, offset: usize, value: Self) {
                io.$write(offset, value)
            }
        }
    };
}

width!(u8, read8, write8);
width!(u16, read16, write16);
width!(u32, read32, write32);
width!(u64, read64, write64);

/// Access kinds.
pub struct ReadOnly;
pub struct WriteOnly;
pub struct ReadWrite;

/// Access kinds that allow reading.
pub trait Readable {}
/// Access kinds that allow writing.
pub trait Writable {}
impl Readable for ReadOnly {}
impl Readable for ReadWrite {}
impl Writable for WriteOnly {}
impl Writable for ReadWrite {}

/// One register of a block: where it is and how it may be used.
pub struct Register<'a, R: Io + ?Sized, T: Width, A> {
    io: &'a R,
    offset: usize,
    _type: PhantomData<(T, A)>,
}

impl<'a, R: Io + ?Sized, T: Width, A> Register<'a, R, T, A> {
    /// For [`registers!`], which has checked `offset` against the range.
    #[doc(hidden)]
    pub fn at(io: &'a R, offset: usize) -> Self {
        Register {
            io,
            offset,
            _type: PhantomData,
        }
    }

    /// The register's offset in the block.
    pub fn offset(&self) -> usize {
        self.offset
    }
}

impl<R: Io + ?Sized, T: Width, A: Readable> Register<'_, R, T, A> {
    pub fn read(&self) -> T {
        T::read(self.io, self.offset)
    }
}

impl<R: Io + ?Sized, T: Width, A: Writable> Register<'_, R, T, A> {
    pub fn write(&self, value: T) {
        T::write(self.io, self.offset, value)
    }
}

impl<R: Io + ?Sized, T: Width> Register<'_, R, T, ReadWrite> {
    /// Read, change, write back.
    pub fn modify(&self, change: impl FnOnce(T) -> T) {
        self.write(change(self.read()));
    }
}

/// Why a register block could not be made.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct TooSmall {
    /// The bytes the block needs.
    pub needed: usize,
    /// The bytes the range has.
    pub found: usize,
}

/// Declare a register block; see the [module](self) documentation.
#[macro_export]
macro_rules! registers {
    (@access ro) => { $crate::registers::ReadOnly };
    (@access wo) => { $crate::registers::WriteOnly };
    (@access rw) => { $crate::registers::ReadWrite };
    (
        $(#[$meta:meta])*
        $vis:vis struct $name:ident {
            $(
                $(#[$field_meta:meta])*
                $offset:literal => $access:ident $field:ident: $type:ty
            ),* $(,)?
        }
    ) => {
        $(#[$meta])*
        $vis struct $name<R: $crate::registers::Io> {
            io: R,
        }

        impl<R: $crate::registers::Io> $name<R> {
            /// The bytes the block covers, from its start to the end of
            /// its last register.
            pub const LEN: usize = {
                let mut end = 0;
                $(
                    let reaches = $offset + <$type as $crate::registers::Width>::SIZE;
                    if reaches > end {
                        end = reaches;
                    }
                    assert!(
                        ($offset as usize).is_multiple_of(<$type as $crate::registers::Width>::SIZE),
                        "a register is not aligned to its width"
                    );
                )*
                end
            };

            /// The block over `io`, if `io` covers all of it.
            pub fn new(io: R) -> Result<Self, $crate::registers::TooSmall> {
                if io.len() < Self::LEN {
                    return Err($crate::registers::TooSmall {
                        needed: Self::LEN,
                        found: io.len(),
                    });
                }
                Ok($name { io })
            }

            /// The range underneath, for what the block does not name.
            pub fn io(&self) -> &R {
                &self.io
            }

            $(
                $(#[$field_meta])*
                pub fn $field(&self) -> $crate::registers::Register<'_, R, $type, $crate::registers!(@access $access)> {
                    $crate::registers::Register::at(&self.io, $offset)
                }
            )*
        }
    };
}

#[cfg(test)]
mod tests {
    use core::cell::RefCell;

    use super::*;

    /// Registers in memory, little-endian like the devices.
    struct Fake(RefCell<Vec<u8>>);

    impl Fake {
        fn new(len: usize) -> Fake {
            Fake(RefCell::new(vec![0; len]))
        }

        fn get<const N: usize>(&self, offset: usize) -> [u8; N] {
            self.0.borrow()[offset..offset + N].try_into().unwrap()
        }

        fn put(&self, offset: usize, bytes: &[u8]) {
            self.0.borrow_mut()[offset..offset + bytes.len()].copy_from_slice(bytes);
        }
    }

    impl Io for Fake {
        fn len(&self) -> usize {
            self.0.borrow().len()
        }
        fn read8(&self, offset: usize) -> u8 {
            u8::from_le_bytes(self.get(offset))
        }
        fn read16(&self, offset: usize) -> u16 {
            u16::from_le_bytes(self.get(offset))
        }
        fn read32(&self, offset: usize) -> u32 {
            u32::from_le_bytes(self.get(offset))
        }
        fn read64(&self, offset: usize) -> u64 {
            u64::from_le_bytes(self.get(offset))
        }
        fn write8(&self, offset: usize, value: u8) {
            self.put(offset, &value.to_le_bytes())
        }
        fn write16(&self, offset: usize, value: u16) {
            self.put(offset, &value.to_le_bytes())
        }
        fn write32(&self, offset: usize, value: u32) {
            self.put(offset, &value.to_le_bytes())
        }
        fn write64(&self, offset: usize, value: u64) {
            self.put(offset, &value.to_le_bytes())
        }
    }

    crate::registers! {
        /// Something like QEMU's edu device.
        struct Edu {
            0x00 => ro identification: u32,
            /// Inverted when read back.
            0x04 => rw liveness: u32,
            0x10 => rw flags: u8,
            0x60 => wo raise: u32,
            0x80 => rw source: u64,
        }
    }

    #[test]
    fn a_block_covers_its_last_register() {
        assert_eq!(Edu::<Fake>::LEN, 0x88);
        assert_eq!(
            Edu::new(Fake::new(0x80)).err(),
            Some(TooSmall {
                needed: 0x88,
                found: 0x80
            })
        );
        assert!(Edu::new(Fake::new(0x88)).is_ok());
    }

    #[test]
    fn registers_read_and_write_their_bytes() {
        let edu = Edu::new(Fake::new(0x100)).unwrap();
        edu.io().put(0, &0x010000edu32.to_le_bytes());
        assert_eq!(edu.identification().read(), 0x010000ed);
        edu.liveness().write(0x1234_5678);
        assert_eq!(edu.io().get::<4>(4), 0x1234_5678u32.to_le_bytes());
        edu.liveness().modify(|value| !value);
        assert_eq!(edu.liveness().read(), !0x1234_5678);
        edu.flags().write(0xA5);
        assert_eq!(edu.io().get::<1>(0x10), [0xA5]);
        assert_eq!(edu.io().get::<1>(0x11), [0]);
        edu.raise().write(1);
        assert_eq!(edu.io().read32(0x60), 1);
        edu.source().write(0x1122_3344_5566_7788);
        assert_eq!(edu.source().read(), 0x1122_3344_5566_7788);
        assert_eq!(edu.source().offset(), 0x80);
    }
}
