// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Formatting, as Linux's Rust code does it.
//!
//! `fmt!` (and every printing macro) wraps each argument in [`Adapter`].
//! The adapter displays whatever implements this module's [`Display`],
//! which, unlike `core::fmt::Display`, may be implemented here for types
//! from elsewhere, such as `core::ffi::CStr`.

pub use core::fmt::{Arguments, Debug, Error, Formatter, Result, Write};

use core::fmt::{Binary, LowerExp, LowerHex, Octal, UpperExp, UpperHex};

/// Inserted around arguments by `fmt!`; not for use by hand.
#[doc(hidden)]
pub struct Adapter<T>(pub T);

macro_rules! forward_to_inner {
    ($($trait:ident),*) => {
        $(impl<T: $trait> $trait for Adapter<T> {
            fn fmt(&self, f: &mut Formatter<'_>) -> Result {
                $trait::fmt(&self.0, f)
            }
        })*
    };
}

forward_to_inner!(Debug, LowerHex, UpperHex, Octal, Binary, LowerExp, UpperExp);

impl<T: ?Sized> core::fmt::Pointer for Adapter<&T>
where
    for<'a> &'a T: core::fmt::Pointer,
{
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        core::fmt::Pointer::fmt(&self.0, f)
    }
}

/// What `{}` shows.
pub trait Display {
    /// Write the value for a reader.
    fn fmt(&self, f: &mut Formatter<'_>) -> Result;
}

impl<T: ?Sized + Display> Display for &T {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        Display::fmt(*self, f)
    }
}

impl<T: ?Sized + Display> core::fmt::Display for Adapter<&T> {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        Display::fmt(self.0, f)
    }
}

macro_rules! display_as_core {
    ($($type:ty),* $(,)?) => {
        $(impl Display for $type {
            fn fmt(&self, f: &mut Formatter<'_>) -> Result {
                core::fmt::Display::fmt(self, f)
            }
        })*
    };
}

display_as_core!(
    bool,
    char,
    str,
    i8,
    i16,
    i32,
    i64,
    i128,
    isize,
    u8,
    u16,
    u32,
    u64,
    u128,
    usize,
    f32,
    f64,
    Arguments<'_>,
    core::panic::PanicInfo<'_>,
    rust_alloc::string::String,
);

impl Display for core::time::Duration {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result {
        Debug::fmt(self, f)
    }
}
