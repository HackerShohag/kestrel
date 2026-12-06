// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Initialisers: `PinInit`, `Init`, `pin_init!` and `try_pin_init!`.
//!
//! In Linux an initialiser writes a value directly into memory that is
//! already pinned, which takes `unsafe` code and is what lets Linux's
//! locks be pinned from birth. Kestrel's locks do not need to be pinned,
//! so here an initialiser simply produces the value, and the value is
//! moved into its box (or wherever it goes) and pinned afterwards. The
//! same driver code works with either: it writes
//! `try_pin_init!(Self { field <- initialiser, other: value })` and gets
//! something that implements [`PinInit`].
//!
//! The difference shows only for a type that must never move once it
//! exists (`!Unpin`): it cannot be boxed and pinned through these helpers.

use core::convert::Infallible;
use core::marker::PhantomData;
use core::pin::Pin;

use crate::alloc::{AllocError, Flags};

/// Something that produces a `T` that will be pinned, or fails with `E`.
pub trait PinInit<T, E = Infallible>: Sized {
    /// Produce the value. Called by the boxes and buses, not by drivers.
    fn __pinned_init(self) -> Result<T, E>;

    /// Run `f` on the value after it is made; its error fails the whole.
    fn pin_chain<F>(self, f: F) -> ChainPinInit<Self, F, T, E>
    where
        F: FnOnce(&mut T) -> Result<(), E>,
    {
        ChainPinInit(self, f, PhantomData)
    }
}

/// Something that produces a `T`, or fails with `E`.
pub trait Init<T, E = Infallible>: PinInit<T, E> {
    /// Produce the value.
    fn __init(self) -> Result<T, E>;

    /// Run `f` on the value after it is made; its error fails the whole.
    fn chain<F>(self, f: F) -> ChainInit<Self, F, T, E>
    where
        F: FnOnce(&mut T) -> Result<(), E>,
    {
        ChainInit(self, f, PhantomData)
    }
}

// Any value initialises itself, whatever error the caller expects.
impl<T, E> PinInit<T, E> for T {
    fn __pinned_init(self) -> Result<T, E> {
        Ok(self)
    }
}

impl<T, E> Init<T, E> for T {
    fn __init(self) -> Result<T, E> {
        Ok(self)
    }
}

// So does the result of something that may have failed.
impl<T, E> PinInit<T, E> for Result<T, E> {
    fn __pinned_init(self) -> Result<T, E> {
        self
    }
}

impl<T, E> Init<T, E> for Result<T, E> {
    fn __init(self) -> Result<T, E> {
        self
    }
}

/// An initialiser from a function. What the macros make.
///
/// It names what it makes and its error in its type: that keeps its
/// `PinInit` apart from the one every value has for itself.
pub struct FnInit<F, T, E>(F, PhantomData<fn() -> (T, E)>);

impl<T, E, F: FnOnce() -> Result<T, E>> PinInit<T, E> for FnInit<F, T, E> {
    fn __pinned_init(self) -> Result<T, E> {
        (self.0)()
    }
}

impl<T, E, F: FnOnce() -> Result<T, E>> Init<T, E> for FnInit<F, T, E> {
    fn __init(self) -> Result<T, E> {
        (self.0)()
    }
}

fn fn_init<T, E, F: FnOnce() -> Result<T, E>>(f: F) -> FnInit<F, T, E> {
    FnInit(f, PhantomData)
}

/// An initialiser that calls `f`.
pub fn init_from_fn<T, E>(f: impl FnOnce() -> Result<T, E>) -> impl Init<T, E> {
    fn_init(f)
}

/// The same as [`init_from_fn`], under the name Linux uses for pinned
/// values.
pub fn pin_init_from_fn<T, E>(f: impl FnOnce() -> Result<T, E>) -> impl PinInit<T, E> {
    fn_init(f)
}

/// Linux's `pin_init_scope`: an initialiser made by a function that may
/// fail before it returns the actual initialiser.
pub fn pin_init_scope<T, E, I>(f: impl FnOnce() -> Result<I, E>) -> impl PinInit<T, E>
where
    I: PinInit<T, E>,
{
    fn_init(move || f()?.__pinned_init())
}

/// Linux's `init_scope`, see [`pin_init_scope`].
pub fn init_scope<T, E, I>(f: impl FnOnce() -> Result<I, E>) -> impl Init<T, E>
where
    I: Init<T, E>,
{
    fn_init(move || f()?.__init())
}

/// See [`PinInit::pin_chain`].
pub struct ChainPinInit<I, F, T, E>(I, F, PhantomData<fn() -> (T, E)>);

impl<T, E, I: PinInit<T, E>, F: FnOnce(&mut T) -> Result<(), E>> PinInit<T, E>
    for ChainPinInit<I, F, T, E>
{
    fn __pinned_init(self) -> Result<T, E> {
        let mut value = self.0.__pinned_init()?;
        (self.1)(&mut value)?;
        Ok(value)
    }
}

/// See [`Init::chain`].
pub struct ChainInit<I, F, T, E>(I, F, PhantomData<fn() -> (T, E)>);

impl<T, E, I: Init<T, E>, F: FnOnce(&mut T) -> Result<(), E>> PinInit<T, E>
    for ChainInit<I, F, T, E>
{
    fn __pinned_init(self) -> Result<T, E> {
        let mut value = self.0.__init()?;
        (self.1)(&mut value)?;
        Ok(value)
    }
}

impl<T, E, I: Init<T, E>, F: FnOnce(&mut T) -> Result<(), E>> Init<T, E> for ChainInit<I, F, T, E> {
    fn __init(self) -> Result<T, E> {
        self.__pinned_init()
    }
}

/// Boxes and shared pointers that can be made from an initialiser.
pub trait InPlaceInit<T>: Sized {
    /// What pinning `Self` gives: `Pin<Self>`, or `Self` for a pointer
    /// that is always pinned, such as `Arc`.
    type PinnedSelf;

    /// Make the value and pin it.
    fn try_pin_init<E>(init: impl PinInit<T, E>, flags: Flags) -> Result<Self::PinnedSelf, E>
    where
        E: From<AllocError>;

    /// Make the value and pin it, failing with a kernel [`Error`](crate::error::Error).
    fn pin_init<E>(init: impl PinInit<T, E>, flags: Flags) -> crate::error::Result<Self::PinnedSelf>
    where
        crate::error::Error: From<E>,
    {
        let value = init.__pinned_init()?;
        Self::try_pin_init(Ok::<T, crate::error::Error>(value), flags)
    }

    /// Make the value.
    fn try_init<E>(init: impl Init<T, E>, flags: Flags) -> Result<Self, E>
    where
        E: From<AllocError>;
}

impl<T: Unpin> InPlaceInit<T> for crate::alloc::KBox<T> {
    type PinnedSelf = Pin<crate::alloc::KBox<T>>;

    fn try_pin_init<E>(init: impl PinInit<T, E>, flags: Flags) -> Result<Self::PinnedSelf, E>
    where
        E: From<AllocError>,
    {
        crate::alloc::KBox::try_pin_init(init, flags)
    }

    fn try_init<E>(init: impl Init<T, E>, flags: Flags) -> Result<Self, E>
    where
        E: From<AllocError>,
    {
        crate::alloc::KBox::try_init(init, flags)
    }
}

/// Linux's `PinnedDrop`: a `Drop` that sees its value pinned. Implement it
/// with `#[pinned_drop]`, which also writes the `Drop` that calls it.
pub trait PinnedDrop {
    /// Called when the value is dropped.
    fn drop(self: Pin<&mut Self>);
}

/// Types whose all-zero bytes are a valid value.
pub trait Zeroable: Sized {
    /// The all-zero value.
    fn zeroed() -> Self;
}

macro_rules! zeroable {
    ($($type:ty),*) => {
        $(impl Zeroable for $type {
            fn zeroed() -> Self {
                Self::default()
            }
        })*
    };
}

zeroable!(
    bool, u8, u16, u32, u64, u128, usize, i8, i16, i32, i64, i128, isize
);

/// An initialiser for the all-zero value.
pub fn zeroed<T: Zeroable>() -> impl Init<T> {
    init_from_fn(|| Ok(T::zeroed()))
}

/// Build a structure from its fields: `pin_init!(Type { field: value,
/// other <- initialiser, shorthand })`. Fields are made in the order
/// written; an initialiser that fails ends the whole, and the fields made
/// so far are dropped. Without `? Error` the initialisers must not fail.
/// The type is a path of names (`Self`, `Foo`, `module::Foo`).
#[macro_export]
macro_rules! pin_init {
    ($($type:ident)::+ { $($fields:tt)* } ? $error:ty) => {
        $crate::__init_struct!(pin_init_from_fn, [$($type)::+], $error, { $($fields)* })
    };
    ($($type:ident)::+ { $($fields:tt)* }) => {
        $crate::__init_struct!(pin_init_from_fn, [$($type)::+], ::core::convert::Infallible, { $($fields)* })
    };
}

/// [`pin_init!`] whose error is a kernel [`Error`](crate::error::Error)
/// unless another is named with `? Error`.
#[macro_export]
macro_rules! try_pin_init {
    ($($type:ident)::+ { $($fields:tt)* } ? $error:ty) => {
        $crate::__init_struct!(pin_init_from_fn, [$($type)::+], $error, { $($fields)* })
    };
    ($($type:ident)::+ { $($fields:tt)* }) => {
        $crate::__init_struct!(pin_init_from_fn, [$($type)::+], $crate::error::Error, { $($fields)* })
    };
}

/// [`pin_init!`] for values that are not pinned.
#[macro_export]
macro_rules! init {
    ($($type:ident)::+ { $($fields:tt)* } ? $error:ty) => {
        $crate::__init_struct!(init_from_fn, [$($type)::+], $error, { $($fields)* })
    };
    ($($type:ident)::+ { $($fields:tt)* }) => {
        $crate::__init_struct!(init_from_fn, [$($type)::+], ::core::convert::Infallible, { $($fields)* })
    };
}

/// [`try_pin_init!`] for values that are not pinned.
#[macro_export]
macro_rules! try_init {
    ($($type:ident)::+ { $($fields:tt)* } ? $error:ty) => {
        $crate::__init_struct!(init_from_fn, [$($type)::+], $error, { $($fields)* })
    };
    ($($type:ident)::+ { $($fields:tt)* }) => {
        $crate::__init_struct!(init_from_fn, [$($type)::+], $crate::error::Error, { $($fields)* })
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __init_struct {
    ($maker:ident, [$($type:tt)*], $error:ty, { $($fields:tt)* }) => {
        $crate::init::$maker(move || -> ::core::result::Result<_, $error> {
            $crate::__init_fields!(@make $($fields)*);
            $crate::__init_fields!(@build [$($type)*], [] $($fields)*)
        })
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! __init_fields {
    // Make each field into a local of its own name, in order.
    (@make) => {};
    (@make $field:ident <- $init:expr $(, $($rest:tt)*)?) => {
        let $field = $crate::init::PinInit::__pinned_init($init)?;
        $crate::__init_fields!(@make $($($rest)*)?);
    };
    (@make $field:ident : $value:expr $(, $($rest:tt)*)?) => {
        let $field = $value;
        $crate::__init_fields!(@make $($($rest)*)?);
    };
    (@make $field:ident $(, $($rest:tt)*)?) => {
        $crate::__init_fields!(@make $($($rest)*)?);
    };
    // Then the structure from the locals.
    (@build [$($type:tt)*], [$($names:ident)*]) => {
        ::core::result::Result::Ok($($type)* { $($names),* })
    };
    (@build [$($type:tt)*], [$($names:ident)*] $field:ident <- $init:expr $(, $($rest:tt)*)?) => {
        $crate::__init_fields!(@build [$($type)*], [$($names)* $field] $($($rest)*)?)
    };
    (@build [$($type:tt)*], [$($names:ident)*] $field:ident : $value:expr $(, $($rest:tt)*)?) => {
        $crate::__init_fields!(@build [$($type)*], [$($names)* $field] $($($rest)*)?)
    };
    (@build [$($type:tt)*], [$($names:ident)*] $field:ident $(, $($rest:tt)*)?) => {
        $crate::__init_fields!(@build [$($type)*], [$($names)* $field] $($($rest)*)?)
    };
}

#[cfg(test)]
mod tests {
    use crate::alloc::{GFP_KERNEL, KBox};
    use crate::error::{EINVAL, Error, Result};
    use crate::init::{InPlaceInit, PinInit};

    #[derive(Debug, PartialEq)]
    struct Pair {
        first: u32,
        second: u64,
        third: u8,
    }

    fn failing() -> Result<u64> {
        Err(EINVAL)
    }

    #[test]
    fn structures_are_built_field_by_field() {
        let third = 3;
        let init = crate::try_pin_init!(Pair {
            first: 1,
            second <- Ok::<u64, Error>(2),
            third,
        });
        let pair = KBox::pin_init(init, GFP_KERNEL).unwrap();
        assert_eq!(
            *pair,
            Pair {
                first: 1,
                second: 2,
                third: 3
            }
        );

        let failed = crate::try_pin_init!(Pair { first: 1, second <- failing(), third: 0 });
        assert_eq!(failed.__pinned_init().err(), Some(EINVAL));

        let infallible = crate::pin_init!(Pair {
            first: 5,
            second: 6,
            third: 7
        });
        let boxed = <KBox<Pair> as InPlaceInit<Pair>>::pin_init(infallible, GFP_KERNEL);
        assert_eq!(boxed.map(|pair| pair.first).ok(), Some(5));
    }

    /// Fields that are only written, as Linux's samples keep a parent
    /// device alive: `#[pin_data]` reads them, as Linux's projection does,
    /// so this module compiles with `dead_code` denied.
    #[deny(dead_code)]
    mod kept_alive {
        use core::marker::PhantomData;

        #[crate::prelude::pin_data]
        pub(super) struct Kept<'a, T: Copy, const N: usize>
        where
            T: Default,
        {
            held: [T; N],
            #[pin]
            borrowed: PhantomData<fn(&'a ()) -> &'a ()>,
        }

        #[crate::prelude::pin_data]
        pub(super) struct Plain {
            held: u32,
        }

        pub(super) fn make() -> (Kept<'static, u8, 2>, Plain) {
            (
                Kept {
                    held: [1, 2],
                    borrowed: PhantomData,
                },
                Plain { held: 3 },
            )
        }
    }

    #[test]
    fn pin_data_reads_its_fields() {
        let _ = kept_alive::make();
    }
}
