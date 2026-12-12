// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Types that are plain bytes: Linux's `transmute` traits.
//!
//! In Linux, `FromBytes` and `AsBytes` are `unsafe` marker traits: an
//! implementation promises that every bit pattern is a valid value and
//! that the type has no padding, and the methods then reinterpret memory
//! in place. Kestrel's safe crates cannot reinterpret memory, so here the
//! traits copy: a type says how to read itself from bytes and write itself
//! to bytes, field by field, and nothing can go wrong in memory when an
//! implementation is mistaken. The integers and arrays of them implement
//! both; a driver implements them for its own structures. `from_bytes_copy`
//! is Linux's name; `write_to` stands in for Linux's `as_bytes`, which
//! returns a view of `self`.
//!
//! The byte size of a value is `size_of::<Self>()`, so an implementation
//! fills and reads exactly that many bytes (Linux requires the same: no
//! padding).

/// A type that can be made from any bytes of its size.
pub trait FromBytes: Sized {
    /// The value in `bytes`, if `bytes` is exactly as long as `Self`.
    fn from_bytes_copy(bytes: &[u8]) -> Option<Self>;

    /// The value at the start of `bytes`, and the rest.
    fn from_bytes_copy_prefix(bytes: &[u8]) -> Option<(Self, &[u8])> {
        if bytes.len() < core::mem::size_of::<Self>() {
            return None;
        }
        let (head, tail) = bytes.split_at(core::mem::size_of::<Self>());
        Some((Self::from_bytes_copy(head)?, tail))
    }
}

/// A type whose value is its bytes.
pub trait AsBytes {
    /// Write the value into `bytes`, which is exactly as long as `Self`.
    fn write_to(&self, bytes: &mut [u8]);
}

macro_rules! integers {
    ($($int:ty),*) => {$(
        impl FromBytes for $int {
            fn from_bytes_copy(bytes: &[u8]) -> Option<Self> {
                Some(<$int>::from_ne_bytes(bytes.try_into().ok()?))
            }
        }

        impl AsBytes for $int {
            fn write_to(&self, bytes: &mut [u8]) {
                bytes.copy_from_slice(&self.to_ne_bytes());
            }
        }
    )*};
}

integers!(
    u8, u16, u32, u64, u128, usize, i8, i16, i32, i64, i128, isize
);

impl<T: FromBytes, const N: usize> FromBytes for [T; N] {
    fn from_bytes_copy(bytes: &[u8]) -> Option<Self> {
        let size = core::mem::size_of::<T>();
        if bytes.len() != size * N {
            return None;
        }
        let mut items = bytes.chunks_exact(size).map(T::from_bytes_copy);
        let array = core::array::from_fn(|_| items.next().flatten());
        if array.iter().any(Option::is_none) {
            return None;
        }
        Some(array.map(|item| item.expect("checked above")))
    }
}

impl<T: AsBytes, const N: usize> AsBytes for [T; N] {
    fn write_to(&self, bytes: &mut [u8]) {
        let size = core::mem::size_of::<T>();
        for (item, out) in self.iter().zip(bytes.chunks_exact_mut(size)) {
            item.write_to(out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{AsBytes, FromBytes};

    #[test]
    fn integers_and_arrays_round_trip() {
        let mut bytes = [0u8; 8];
        0x1122_3344_5566_7788u64.write_to(&mut bytes);
        assert_eq!(u64::from_bytes_copy(&bytes), Some(0x1122_3344_5566_7788));
        assert_eq!(u32::from_bytes_copy(&bytes), None, "the size must match");
        let array = [1u16, 2, 3, 4];
        array.write_to(&mut bytes);
        assert_eq!(<[u16; 4]>::from_bytes_copy(&bytes), Some(array));
        let (first, rest) = u16::from_bytes_copy_prefix(&bytes).unwrap();
        assert_eq!((first, rest.len()), (1, 6));
    }
}
