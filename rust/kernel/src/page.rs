// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Pages: their size, as Linux's `kernel::page` gives it. Kestrel's pages
//! are 4 KiB on both architectures.

/// The size of a page, in bytes.
pub const PAGE_SIZE: usize = 4096;

/// Masks an address down to the start of its page.
pub const PAGE_MASK: usize = !(PAGE_SIZE - 1);

/// `value` rounded up to a whole number of pages, `None` on overflow.
pub const fn page_align(value: usize) -> Option<usize> {
    match value.checked_add(PAGE_SIZE - 1) {
        Some(sum) => Some(sum & PAGE_MASK),
        None => None,
    }
}
