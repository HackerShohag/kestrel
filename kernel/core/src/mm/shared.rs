// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Copies in and out of memory that a device or a program uses at the same
//! time: DMA buffers and user frames, which hold no Rust object.
//!
//! An aligned number of 2, 4 or 8 bytes moves with one access, as Linux's
//! `READ_ONCE`, `WRITE_ONCE`, `get_user` and `put_user` do it: whoever else
//! looks sees all of it or nothing. A device that finds one byte of a new
//! ring index and one of the old takes entries that nobody has filled in.
//! Anything else is copied in some order.

use core::sync::atomic::{AtomicU16, AtomicU32, AtomicU64, Ordering};

use crate::arch;

/// Copy `len` bytes from `source`, which others may be writing, to `target`.
///
/// # Safety
/// `source` must be readable and `target` writable for `len` bytes, the
/// ranges must not overlap, and `source` must hold no Rust object.
pub(crate) unsafe fn read(target: *mut u8, source: *const u8, len: usize) {
    let whole = (source as usize).is_multiple_of(len.max(1));
    // SAFETY: the caller vouches for both ranges. The atomic loads are of
    // aligned words in memory without Rust objects, so whatever writes them
    // at the same time only makes the value unpredictable.
    unsafe {
        match len {
            2 if whole => {
                let value = AtomicU16::from_ptr(source as *mut u16).load(Ordering::Relaxed);
                (target as *mut u16).write_unaligned(value);
            }
            4 if whole => {
                let value = AtomicU32::from_ptr(source as *mut u32).load(Ordering::Relaxed);
                (target as *mut u32).write_unaligned(value);
            }
            8 if whole => {
                let value = AtomicU64::from_ptr(source as *mut u64).load(Ordering::Relaxed);
                (target as *mut u64).write_unaligned(value);
            }
            _ => arch::copy_bytes(target, source, len),
        }
    }
}

/// Copy `len` bytes from `source` to `target`, which others may be reading.
///
/// # Safety
/// As for [`read`], with `target` as the memory that holds no Rust object.
pub(crate) unsafe fn write(target: *mut u8, source: *const u8, len: usize) {
    let whole = (target as usize).is_multiple_of(len.max(1));
    // SAFETY: as in `read`, the other way round.
    unsafe {
        match len {
            2 if whole => {
                let value = (source as *const u16).read_unaligned();
                AtomicU16::from_ptr(target as *mut u16).store(value, Ordering::Relaxed);
            }
            4 if whole => {
                let value = (source as *const u32).read_unaligned();
                AtomicU32::from_ptr(target as *mut u32).store(value, Ordering::Relaxed);
            }
            8 if whole => {
                let value = (source as *const u64).read_unaligned();
                AtomicU64::from_ptr(target as *mut u64).store(value, Ordering::Relaxed);
            }
            _ => arch::copy_bytes(target, source, len),
        }
    }
}
