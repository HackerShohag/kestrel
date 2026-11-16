// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Slabs: pages cut into equal objects.
//!
//! A slab is one page that serves one size class. It starts with a header
//! (list links, the class, a count and a bitmap of the objects handed out);
//! the objects follow. A [`Depot`] owns all slabs of one class and keeps
//! those with free objects on a list.
//!
//! This module only does the bookkeeping. Where pages come from and go to
//! is passed in, which also lets the host tests run it on ordinary memory.

use core::alloc::Layout;
use core::ptr;

use super::PAGE_SIZE;

/// Number of size classes: 16 bytes to 2048 bytes, powers of two.
pub(crate) const CLASSES: usize = 8;
const MIN_SHIFT: u32 = 4;
/// Space reserved for the header at the start of a slab.
const HEADER_SIZE: usize = 64;

/// The size class that serves `layout`, or `None` if it needs whole pages.
pub(crate) fn class_for(layout: Layout) -> Option<usize> {
    // An object of a power-of-two size at an offset that is a multiple of
    // that size in a page-aligned page is aligned to its size.
    let size = layout.size().max(layout.align()).max(1 << MIN_SHIFT);
    let class = (size.next_power_of_two().trailing_zeros() - MIN_SHIFT) as usize;
    (class < CLASSES).then_some(class)
}

/// Size of the objects of `class`.
pub(crate) const fn object_size(class: usize) -> usize {
    1 << (class as u32 + MIN_SHIFT)
}

/// Offset of the first object in a slab of `class`.
const fn first_offset(class: usize) -> usize {
    let size = object_size(class);
    if size > HEADER_SIZE {
        size
    } else {
        HEADER_SIZE
    }
}

/// Number of objects in a slab of `class`.
pub(crate) const fn objects_per_slab(class: usize) -> usize {
    (PAGE_SIZE - first_offset(class)) / object_size(class)
}

/// What a slab knows about itself. Lives at the start of the slab's page.
#[repr(C)]
pub(crate) struct SlabHeader {
    next: *mut SlabHeader,
    prev: *mut SlabHeader,
    class: u8,
    /// Whether the slab is on its depot's list.
    linked: bool,
    /// Objects handed out.
    used: u16,
    /// One bit per object, set while it is handed out.
    bitmap: [u64; 4],
}

const _: () = assert!(size_of::<SlabHeader>() <= HEADER_SIZE);
const _: () = assert!(objects_per_slab(0) <= 256);

/// Why an object was refused by [`Depot::give`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum GiveError {
    /// The address is not the start of an object of this class.
    NotAnObject,
    /// The object is not handed out: it was given back before.
    NotAllocated,
}

/// All slabs of one size class.
pub(crate) struct Depot {
    class: usize,
    /// Slabs that have at least one free object.
    available: *mut SlabHeader,
    /// How many slabs on the list have no object handed out.
    empty: usize,
    /// All slabs of this class, full ones included.
    slabs: usize,
}

// SAFETY: the pointers refer to slab pages that the depot owns exclusively;
// moving the depot to another thread moves that ownership.
unsafe impl Send for Depot {}

impl Depot {
    pub(crate) const fn new(class: usize) -> Self {
        Self {
            class,
            available: ptr::null_mut(),
            empty: 0,
            slabs: 0,
        }
    }

    /// Number of slabs this depot holds.
    #[cfg(test)]
    pub(crate) fn slabs(&self) -> usize {
        self.slabs
    }

    /// # Safety
    /// `slab` must be a slab of this depot that is not on the list.
    unsafe fn link(&mut self, slab: *mut SlabHeader) {
        // SAFETY: `slab` and the current head are live slabs of this depot.
        unsafe {
            (*slab).prev = ptr::null_mut();
            (*slab).next = self.available;
            (*slab).linked = true;
            if !self.available.is_null() {
                (*self.available).prev = slab;
            }
        }
        self.available = slab;
    }

    /// # Safety
    /// `slab` must be a slab of this depot that is on the list.
    unsafe fn unlink(&mut self, slab: *mut SlabHeader) {
        // SAFETY: `slab` and its neighbours are live slabs of this depot.
        unsafe {
            let (prev, next) = ((*slab).prev, (*slab).next);
            if prev.is_null() {
                self.available = next;
            } else {
                (*prev).next = next;
            }
            if !next.is_null() {
                (*next).prev = prev;
            }
            (*slab).linked = false;
        }
    }

    /// Hand out one object, taking a new page from `new_page` if every
    /// slab is full. Returns `None` if a page was needed and none came.
    ///
    /// # Safety
    /// `new_page` must return page-aligned pages of `PAGE_SIZE` writable
    /// bytes that nothing else uses.
    pub(crate) unsafe fn take(
        &mut self,
        new_page: &mut dyn FnMut() -> Option<*mut u8>,
    ) -> Option<*mut u8> {
        if self.available.is_null() {
            let slab = new_page()?.cast::<SlabHeader>();
            // SAFETY: the page is exclusively ours and page-aligned, which
            // is more than the header's alignment.
            unsafe {
                slab.write(SlabHeader {
                    next: ptr::null_mut(),
                    prev: ptr::null_mut(),
                    class: self.class as u8,
                    linked: false,
                    used: 0,
                    bitmap: [0; 4],
                });
                self.link(slab);
            }
            self.slabs += 1;
            self.empty += 1;
        }
        let slab = self.available;
        // SAFETY: `slab` is a live slab of this depot with a free object,
        // because only such slabs are on the list.
        unsafe {
            let header = &mut *slab;
            if header.used == 0 {
                self.empty -= 1;
            }
            let capacity = objects_per_slab(self.class);
            let index =
                (0..capacity).find(|index| header.bitmap[index / 64] & (1 << (index % 64)) == 0)?;
            header.bitmap[index / 64] |= 1 << (index % 64);
            header.used += 1;
            if header.used as usize == capacity {
                self.unlink(slab);
            }
            Some(
                slab.cast::<u8>()
                    .add(first_offset(self.class) + index * object_size(self.class)),
            )
        }
    }

    /// Take an object back. A slab that becomes empty is kept if fewer than
    /// `spare` empty slabs exist and passed to `release_page` otherwise.
    ///
    /// The object's address and state are checked against the slab's own
    /// records, so that giving back something that is not a handed-out
    /// object is refused instead of corrupting the slab.
    ///
    /// # Safety
    /// `object` must lie in a page that is a slab of this depot, and
    /// nothing may use the object afterwards.
    pub(crate) unsafe fn give(
        &mut self,
        object: *mut u8,
        spare: usize,
        release_page: &mut dyn FnMut(*mut u8),
    ) -> Result<(), GiveError> {
        let address = object as usize;
        let page = address & !(PAGE_SIZE - 1);
        let offset = address - page;
        let size = object_size(self.class);
        let first = first_offset(self.class);
        if offset < first || !(offset - first).is_multiple_of(size) {
            return Err(GiveError::NotAnObject);
        }
        let index = (offset - first) / size;
        let slab = page as *mut SlabHeader;
        // SAFETY: the caller guarantees the page is a slab of this depot.
        unsafe {
            let header = &mut *slab;
            if header.class as usize != self.class || index >= objects_per_slab(self.class) {
                return Err(GiveError::NotAnObject);
            }
            let bit = 1u64 << (index % 64);
            if header.bitmap[index / 64] & bit == 0 {
                return Err(GiveError::NotAllocated);
            }
            header.bitmap[index / 64] &= !bit;
            header.used -= 1;
            if !header.linked {
                self.link(slab);
            }
            if header.used == 0 {
                if self.empty >= spare {
                    self.unlink(slab);
                    self.slabs -= 1;
                    release_page(slab.cast());
                } else {
                    self.empty += 1;
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[repr(C, align(4096))]
    struct Page([u8; PAGE_SIZE]);

    /// A page source that counts what is out.
    #[derive(Default)]
    struct Pages {
        out: usize,
        limit: Option<usize>,
    }

    impl Pages {
        fn take(&mut self) -> Option<*mut u8> {
            if self.limit.is_some_and(|limit| self.out >= limit) {
                return None;
            }
            self.out += 1;
            Some(Box::into_raw(Box::new(Page([0xAA; PAGE_SIZE]))).cast())
        }

        fn release(&mut self, page: *mut u8) {
            self.out -= 1;
            // SAFETY: the page came from `take` above.
            drop(unsafe { Box::from_raw(page.cast::<Page>()) });
        }
    }

    fn take(depot: &mut Depot, pages: &mut Pages) -> Option<*mut u8> {
        // SAFETY: `Pages::take` returns fresh, page-aligned pages.
        unsafe { depot.take(&mut || pages.take()) }
    }

    fn give(
        depot: &mut Depot,
        pages: &mut Pages,
        object: *mut u8,
        spare: usize,
    ) -> Result<(), GiveError> {
        // SAFETY: every object passed in the tests lies in a slab page of
        // `depot`, and the tests do not use it afterwards.
        unsafe { depot.give(object, spare, &mut |page| pages.release(page)) }
    }

    #[test]
    fn classes_cover_small_layouts() {
        assert_eq!(class_for(Layout::from_size_align(1, 1).unwrap()), Some(0));
        assert_eq!(class_for(Layout::from_size_align(16, 8).unwrap()), Some(0));
        assert_eq!(class_for(Layout::from_size_align(17, 8).unwrap()), Some(1));
        assert_eq!(class_for(Layout::from_size_align(8, 64).unwrap()), Some(2));
        assert_eq!(
            class_for(Layout::from_size_align(2048, 8).unwrap()),
            Some(7)
        );
        assert_eq!(class_for(Layout::from_size_align(2049, 8).unwrap()), None);
        assert_eq!(class_for(Layout::from_size_align(64, 4096).unwrap()), None);
        for class in 0..CLASSES {
            assert!(objects_per_slab(class) >= 1);
            assert!(
                first_offset(class) + objects_per_slab(class) * object_size(class) <= PAGE_SIZE
            );
        }
    }

    #[test]
    fn objects_are_distinct_aligned_and_clear_of_the_header() {
        for class in 0..CLASSES {
            let mut depot = Depot::new(class);
            let mut pages = Pages::default();
            let size = object_size(class);
            let count = 2 * objects_per_slab(class) + 1;
            let mut seen = HashSet::new();
            let mut objects = Vec::new();
            for _ in 0..count {
                let object = take(&mut depot, &mut pages).unwrap();
                let address = object as usize;
                assert_eq!(address % size, 0, "class {class} object is misaligned");
                assert!(
                    address % PAGE_SIZE >= HEADER_SIZE,
                    "object overlaps the header"
                );
                assert!(
                    address % PAGE_SIZE + size <= PAGE_SIZE,
                    "object crosses the page"
                );
                assert!(seen.insert(address), "object handed out twice");
                // Writing the whole object must not disturb the bookkeeping.
                // SAFETY: the object is `size` bytes handed out to us.
                unsafe { object.write_bytes(0x55, size) };
                objects.push(object);
            }
            assert_eq!(pages.out, 3);
            assert_eq!(depot.slabs(), 3);
            for object in objects {
                assert_eq!(give(&mut depot, &mut pages, object, 0), Ok(()));
            }
            assert_eq!(
                pages.out, 0,
                "class {class} kept pages with no spare allowed"
            );
            assert_eq!(depot.slabs(), 0);
        }
    }

    #[test]
    fn spare_slabs_are_kept_and_reused() {
        let mut depot = Depot::new(3);
        let mut pages = Pages::default();
        let per_slab = objects_per_slab(3);
        let objects: Vec<_> = (0..3 * per_slab)
            .map(|_| take(&mut depot, &mut pages).unwrap())
            .collect();
        assert_eq!(pages.out, 3);
        for object in &objects {
            give(&mut depot, &mut pages, *object, 2).unwrap();
        }
        // Two empty slabs stay, the third went back.
        assert_eq!(pages.out, 2);
        // They serve new requests without asking for pages.
        pages.limit = Some(2);
        let again: Vec<_> = (0..2 * per_slab)
            .map(|_| take(&mut depot, &mut pages).unwrap())
            .collect();
        assert!(
            take(&mut depot, &mut pages).is_none(),
            "a full depot found an object without a page"
        );
        // With no spare allowed, everything goes back.
        for object in again {
            give(&mut depot, &mut pages, object, 0).unwrap();
        }
        assert_eq!(pages.out, 0);
    }

    #[test]
    fn refuses_what_is_not_a_handed_out_object() {
        let mut depot = Depot::new(2);
        let mut pages = Pages::default();
        let first = take(&mut depot, &mut pages).unwrap();
        let second = take(&mut depot, &mut pages).unwrap();
        // Inside an object, and inside the header.
        // SAFETY: the offsets stay inside the slab page.
        let (inside, header) =
            unsafe { (first.add(8), first.sub(first as usize % PAGE_SIZE).add(16)) };
        assert_eq!(
            give(&mut depot, &mut pages, inside, 1),
            Err(GiveError::NotAnObject)
        );
        assert_eq!(
            give(&mut depot, &mut pages, header, 1),
            Err(GiveError::NotAnObject)
        );
        // A double free.
        assert_eq!(give(&mut depot, &mut pages, first, 1), Ok(()));
        assert_eq!(
            give(&mut depot, &mut pages, first, 1),
            Err(GiveError::NotAllocated)
        );
        // The slab is still intact: the freed object comes back, the other
        // one is still handed out.
        assert_eq!(take(&mut depot, &mut pages), Some(first));
        assert_eq!(give(&mut depot, &mut pages, second, 0), Ok(()));
        assert_eq!(give(&mut depot, &mut pages, first, 0), Ok(()));
        assert_eq!(pages.out, 0);
    }

    #[test]
    fn a_full_slab_rejoins_the_list_when_an_object_returns() {
        let mut depot = Depot::new(7);
        let mut pages = Pages::default();
        assert_eq!(objects_per_slab(7), 1);
        let a = take(&mut depot, &mut pages).unwrap();
        let b = take(&mut depot, &mut pages).unwrap();
        assert_eq!(pages.out, 2);
        give(&mut depot, &mut pages, a, 1).unwrap();
        assert_eq!(take(&mut depot, &mut pages), Some(a));
        assert_eq!(pages.out, 2);
        give(&mut depot, &mut pages, a, 0).unwrap();
        give(&mut depot, &mut pages, b, 0).unwrap();
        assert_eq!(pages.out, 0);
    }
}
