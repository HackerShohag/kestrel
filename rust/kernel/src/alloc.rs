// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Allocation: `KBox` and `KVec`, with the allocation flags Linux passes.
//!
//! Linux has three allocators (kmalloc, vmalloc and kvmalloc) and a
//! `Box` and a `Vec` per allocator. Kestrel's heap serves all three, so
//! `VBox` and `KVBox` are the same type as `KBox`, and likewise for the
//! vectors. The flags are accepted and only `__GFP_ZERO` has a meaning of
//! its own here; Kestrel's heap never sleeps.

use core::fmt;
use core::ops::{BitAnd, BitOr, Deref, DerefMut, Not};
use core::pin::Pin;

use rust_alloc::boxed::Box as HeapBox;
use rust_alloc::vec::Vec;

use crate::init::{Init, PinInit};

/// An allocation failed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AllocError;

/// Allocation flags, Linux's `gfp_t`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Flags(u32);

impl Flags {
    /// The flags as a number.
    pub fn as_raw(self) -> u32 {
        self.0
    }

    /// Whether every flag of `flags` is set.
    pub fn contains(self, flags: Flags) -> bool {
        self.0 & flags.0 == flags.0
    }
}

impl BitOr for Flags {
    type Output = Flags;
    fn bitor(self, other: Flags) -> Flags {
        Flags(self.0 | other.0)
    }
}

impl BitAnd for Flags {
    type Output = Flags;
    fn bitand(self, other: Flags) -> Flags {
        Flags(self.0 & other.0)
    }
}

impl Not for Flags {
    type Output = Flags;
    fn not(self) -> Flags {
        Flags(!self.0)
    }
}

/// The flags, under Linux's names.
pub mod flags {
    use super::Flags;

    /// For allocations that may sleep.
    pub const GFP_KERNEL: Flags = Flags(1);
    /// For allocations in atomic context.
    pub const GFP_ATOMIC: Flags = Flags(2);
    /// Like `GFP_ATOMIC`, without reserves.
    pub const GFP_NOWAIT: Flags = Flags(4);
    /// For allocations that must not start I/O.
    pub const GFP_NOIO: Flags = Flags(8);
    /// Zero the memory.
    pub const __GFP_ZERO: Flags = Flags(16);
    /// Do not warn on failure.
    pub const __GFP_NOWARN: Flags = Flags(32);
    /// The memory may be in high memory.
    pub const __GFP_HIGHMEM: Flags = Flags(64);
}

pub use flags::*;

/// Linux's allocator types, which only name the allocator of a `Box` or a
/// `Vec` there.
pub mod allocator {
    /// `kmalloc`.
    pub struct Kmalloc;
    /// `vmalloc`.
    pub struct Vmalloc;
    /// `kvmalloc`.
    pub struct KVmalloc;
}

/// A box on Kestrel's heap.
pub struct KBox<T: ?Sized>(HeapBox<T>);

/// The same as [`KBox`] here.
pub type VBox<T> = KBox<T>;
/// The same as [`KBox`] here.
pub type KVBox<T> = KBox<T>;
/// Linux's `Box<T, A>`, a box from allocator `A`. Kestrel has one heap,
/// so the box is a [`KBox`] and takes no allocator: `Box::new(value,
/// GFP_KERNEL)` is `KBox::new`.
pub type Box<T> = KBox<T>;

impl<T> KBox<T> {
    /// Box `value`.
    pub fn new(value: T, _flags: Flags) -> Result<KBox<T>, AllocError> {
        Ok(KBox(HeapBox::new(value)))
    }

    /// Box and pin `value`.
    pub fn pin(value: T, flags: Flags) -> Result<Pin<KBox<T>>, AllocError>
    where
        T: Unpin,
    {
        Ok(Pin::new(KBox::new(value, flags)?))
    }

    /// The value, out of its box.
    pub fn into_inner(this: KBox<T>) -> T {
        *this.0
    }

    /// Box what `init` makes.
    pub fn init<E>(init: impl Init<T, E>, flags: Flags) -> crate::error::Result<KBox<T>>
    where
        crate::error::Error: From<E>,
    {
        let value = init.__init()?;
        Ok(KBox::new(value, flags)?)
    }

    /// Box what `init` makes, failing with its own error type.
    pub fn try_init<E>(init: impl Init<T, E>, flags: Flags) -> Result<KBox<T>, E>
    where
        E: From<AllocError>,
    {
        let value = init.__init()?;
        Ok(KBox::new(value, flags)?)
    }

    /// Box and pin what `init` makes. Values are made first and pinned
    /// afterwards here (see [`crate::init`]), so only types that do not
    /// care about being moved before they are pinned (`Unpin`) can be.
    pub fn pin_init<E>(init: impl PinInit<T, E>, flags: Flags) -> crate::error::Result<Pin<KBox<T>>>
    where
        crate::error::Error: From<E>,
        T: Unpin,
    {
        let value = init.__pinned_init()?;
        Ok(KBox::pin(value, flags)?)
    }

    /// Box and pin what `init` makes, failing with its own error type.
    pub fn try_pin_init<E>(init: impl PinInit<T, E>, flags: Flags) -> Result<Pin<KBox<T>>, E>
    where
        E: From<AllocError>,
        T: Unpin,
    {
        let value = init.__pinned_init()?;
        Ok(KBox::pin(value, flags)?)
    }
}

impl<T: ?Sized> KBox<T> {
    /// The standard box inside, for code that needs one.
    pub fn into_box(this: KBox<T>) -> HeapBox<T> {
        this.0
    }

    /// Wrap a standard box.
    pub fn from_box(boxed: HeapBox<T>) -> KBox<T> {
        KBox(boxed)
    }
}

impl<T: ?Sized> Deref for KBox<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: ?Sized> DerefMut for KBox<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl<T: ?Sized> From<KBox<T>> for Pin<KBox<T>>
where
    T: Unpin,
{
    fn from(boxed: KBox<T>) -> Pin<KBox<T>> {
        Pin::new(boxed)
    }
}

impl<T: ?Sized + fmt::Debug> fmt::Debug for KBox<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl<T: ?Sized + crate::fmt::Display> crate::fmt::Display for KBox<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        crate::fmt::Display::fmt(&**self, f)
    }
}

/// A vector on Kestrel's heap. Growing it can fail, as in Linux.
pub struct KVec<T>(Vec<T>);

/// The same as [`KVec`] here.
pub type VVec<T> = KVec<T>;
/// The same as [`KVec`] here.
pub type KVVec<T> = KVec<T>;

impl<T> KVec<T> {
    /// An empty vector.
    pub const fn new() -> KVec<T> {
        KVec(Vec::new())
    }

    /// An empty vector with room for `capacity` elements.
    pub fn with_capacity(capacity: usize, flags: Flags) -> Result<KVec<T>, AllocError> {
        let mut vec = KVec::new();
        vec.reserve(capacity, flags)?;
        Ok(vec)
    }

    /// `count` copies of `value`.
    pub fn from_elem(value: T, count: usize, flags: Flags) -> Result<KVec<T>, AllocError>
    where
        T: Clone,
    {
        let mut vec = KVec::with_capacity(count, flags)?;
        vec.0.resize(count, value);
        Ok(vec)
    }

    /// Make room for `additional` more elements.
    pub fn reserve(&mut self, additional: usize, _flags: Flags) -> Result<(), AllocError> {
        self.0.try_reserve(additional).map_err(|_| AllocError)
    }

    /// Append `value`.
    pub fn push(&mut self, value: T, flags: Flags) -> Result<(), AllocError> {
        self.reserve(1, flags)?;
        self.0.push(value);
        Ok(())
    }

    /// Append copies of `values`.
    pub fn extend_from_slice(&mut self, values: &[T], flags: Flags) -> Result<(), AllocError>
    where
        T: Clone,
    {
        self.reserve(values.len(), flags)?;
        self.0.extend_from_slice(values);
        Ok(())
    }

    /// Remove and return the last element.
    pub fn pop(&mut self) -> Option<T> {
        self.0.pop()
    }

    /// Remove and return the element at `index`, moving the ones after it.
    pub fn remove(&mut self, index: usize) -> Option<T> {
        (index < self.0.len()).then(|| self.0.remove(index))
    }

    /// Keep the first `len` elements.
    pub fn truncate(&mut self, len: usize) {
        self.0.truncate(len)
    }

    /// Remove every element.
    pub fn clear(&mut self) {
        self.0.clear()
    }

    /// How many elements it can hold without growing.
    pub fn capacity(&self) -> usize {
        self.0.capacity()
    }

    /// Keep only the elements for which `keep` is true.
    pub fn retain(&mut self, keep: impl FnMut(&T) -> bool) {
        self.0.retain(keep)
    }

    /// The standard vector inside.
    pub fn into_vec(self) -> Vec<T> {
        self.0
    }

    /// Wrap a standard vector.
    pub fn from_vec(vec: Vec<T>) -> KVec<T> {
        KVec(vec)
    }
}

impl<T> Default for KVec<T> {
    fn default() -> KVec<T> {
        KVec::new()
    }
}

impl<T> Deref for KVec<T> {
    type Target = [T];
    fn deref(&self) -> &[T] {
        &self.0
    }
}

impl<T> DerefMut for KVec<T> {
    fn deref_mut(&mut self) -> &mut [T] {
        &mut self.0
    }
}

impl<T: Clone> Clone for KVec<T> {
    fn clone(&self) -> KVec<T> {
        KVec(self.0.clone())
    }
}

impl<T: PartialEq> PartialEq for KVec<T> {
    fn eq(&self, other: &KVec<T>) -> bool {
        self.0 == other.0
    }
}

impl<T: fmt::Debug> fmt::Debug for KVec<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl<T> IntoIterator for KVec<T> {
    type Item = T;
    type IntoIter = rust_alloc::vec::IntoIter<T>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'a, T> IntoIterator for &'a KVec<T> {
    type Item = &'a T;
    type IntoIter = core::slice::Iter<'a, T>;
    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

/// Linux's `kvec![...]`: a [`KVec`] of the listed elements.
#[macro_export]
macro_rules! kvec {
    () => {
        $crate::alloc::KVec::new()
    };
    ($($element:expr),+ $(,)?) => {{
        let elements = [$($element),+];
        let mut vec = $crate::alloc::KVec::new();
        match vec.reserve(elements.len(), $crate::alloc::flags::GFP_KERNEL) {
            Ok(()) => {
                for element in elements {
                    // Room was made above, so this cannot fail.
                    let _ = vec.push(element, $crate::alloc::flags::GFP_KERNEL);
                }
                Ok(vec)
            }
            Err(error) => Err(error),
        }
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vectors_grow_and_report() {
        let mut vec = KVec::with_capacity(2, GFP_KERNEL).unwrap();
        vec.push(1u32, GFP_KERNEL).unwrap();
        vec.extend_from_slice(&[2, 3], GFP_KERNEL).unwrap();
        assert_eq!(&vec[..], &[1, 2, 3]);
        assert_eq!(vec.pop(), Some(3));
        assert_eq!(vec.remove(5), None);
        let listed: KVec<u8> = crate::kvec![4, 5].unwrap();
        assert_eq!(listed.len(), 2);
        let boxed = KBox::new(7u8, GFP_KERNEL).unwrap();
        assert_eq!(KBox::into_inner(boxed), 7);
        assert!((GFP_KERNEL | __GFP_ZERO).contains(__GFP_ZERO));
    }
}
