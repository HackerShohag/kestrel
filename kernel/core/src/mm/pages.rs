// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Which pages of a heap's own address ranges are in use.
//!
//! A domain heap gets its addresses in segments. A page of a segment is
//! first *mapped* (it has memory behind it) and then *used* (handed out).
//! A page that is given back stays mapped, ready to be handed out again;
//! memory goes back to the system only when the whole heap is taken apart.
//!
//! This module only does the bookkeeping. Where segments come from and how
//! a page gets its memory is passed in, which also lets the host tests run
//! it without a kernel.

use alloc::vec::Vec;

use super::PAGE_SIZE;

/// A segment is a whole number of these many pages (2 MiB of addresses,
/// the reach of one lowest-level page table).
pub(crate) const SEGMENT_PAGES: usize = 512;

/// One contiguous range of addresses.
struct Segment {
    base: usize,
    pages: usize,
    /// One bit per page, set while the page has memory behind it.
    mapped: Vec<u64>,
    /// One bit per page, set while the page is handed out.
    used: Vec<u64>,
}

fn test(bits: &[u64], index: usize) -> bool {
    bits[index / 64] & (1 << (index % 64)) != 0
}

fn set(bits: &mut [u64], index: usize, value: bool) {
    if value {
        bits[index / 64] |= 1 << (index % 64);
    } else {
        bits[index / 64] &= !(1 << (index % 64));
    }
}

impl Segment {
    fn new(base: usize, pages: usize) -> Option<Segment> {
        let words = pages.div_ceil(64);
        let bitmap = || {
            let mut bits = Vec::new();
            bits.try_reserve_exact(words).ok()?;
            bits.resize(words, 0u64);
            Some(bits)
        };
        Some(Segment {
            base,
            pages,
            mapped: bitmap()?,
            used: bitmap()?,
        })
    }

    /// First page of a run of `count` unused pages that starts at a
    /// multiple of `align` pages.
    fn find(&self, count: usize, align: usize) -> Option<usize> {
        let mut start = 0;
        while start + count <= self.pages {
            match (start..start + count).find(|&page| test(&self.used, page)) {
                None => return Some(start),
                // Nothing that includes this page can work.
                Some(page) => start = (page + 1).next_multiple_of(align),
            }
        }
        None
    }
}

/// The segments of one heap.
pub(crate) struct PageSet {
    segments: Vec<Segment>,
    mapped: usize,
    used: usize,
}

impl PageSet {
    pub(crate) const fn new() -> PageSet {
        PageSet {
            segments: Vec::new(),
            mapped: 0,
            used: 0,
        }
    }

    /// Number of pages that have memory behind them.
    pub(crate) fn mapped_pages(&self) -> usize {
        self.mapped
    }

    /// Number of pages handed out.
    pub(crate) fn used_pages(&self) -> usize {
        self.used
    }

    /// Hand out `count` pages in a row, starting at a multiple of `align`
    /// pages (a power of two, at most [`SEGMENT_PAGES`]). Returns the
    /// address of the first.
    ///
    /// A run is looked for in the segments at hand. If there is none,
    /// `new_segment` is asked for the address of a new segment of the
    /// number of pages it is given, a multiple of [`SEGMENT_PAGES`]
    /// aligned to as many. Pages of the run that have no memory yet get
    /// it from `map`, which is given the page's address, but only while
    /// fewer than `limit` pages are mapped in total.
    pub(crate) fn take(
        &mut self,
        count: usize,
        align: usize,
        limit: usize,
        new_segment: &mut dyn FnMut(usize) -> Option<usize>,
        map: &mut dyn FnMut(usize) -> bool,
    ) -> Option<usize> {
        if count == 0 || !align.is_power_of_two() || align > SEGMENT_PAGES {
            return None;
        }
        let found = self
            .segments
            .iter()
            .enumerate()
            .find_map(|(index, segment)| Some((index, segment.find(count, align)?)));
        let (index, first) = match found {
            Some(found) => found,
            None => {
                // Refuse before taking addresses that could never be used.
                if self.mapped + count > limit {
                    return None;
                }
                self.segments.try_reserve(1).ok()?;
                let pages = count.next_multiple_of(SEGMENT_PAGES);
                let segment = Segment::new(new_segment(pages)?, pages)?;
                self.segments.push(segment);
                (self.segments.len() - 1, 0)
            }
        };
        let segment = &mut self.segments[index];
        for page in first..first + count {
            if test(&segment.mapped, page) {
                continue;
            }
            // A failure here leaves earlier pages of the run mapped and
            // unused, which is a state like any other.
            if self.mapped >= limit || !map(segment.base + page * PAGE_SIZE) {
                return None;
            }
            set(&mut segment.mapped, page, true);
            self.mapped += 1;
        }
        for page in first..first + count {
            set(&mut segment.used, page, true);
        }
        self.used += count;
        Some(segment.base + first * PAGE_SIZE)
    }

    /// Take back the `count` pages at `address`. Returns `false`, and
    /// changes nothing, unless exactly these pages are handed out.
    pub(crate) fn give(&mut self, address: usize, count: usize) -> bool {
        let Some(segment) = self.segments.iter_mut().find(|segment| {
            segment.base <= address && address < segment.base + segment.pages * PAGE_SIZE
        }) else {
            return false;
        };
        let offset = address - segment.base;
        let first = offset / PAGE_SIZE;
        if !offset.is_multiple_of(PAGE_SIZE) || count == 0 || first + count > segment.pages {
            return false;
        }
        if !(first..first + count).all(|page| test(&segment.used, page)) {
            return false;
        }
        for page in first..first + count {
            set(&mut segment.used, page, false);
        }
        self.used -= count;
        true
    }

    /// The segments: (address, length in bytes).
    pub(crate) fn segments(&self) -> impl Iterator<Item = (usize, usize)> + '_ {
        self.segments
            .iter()
            .map(|segment| (segment.base, segment.pages * PAGE_SIZE))
    }

    /// The addresses of all pages that have memory behind them.
    pub(crate) fn mapped(&self) -> impl Iterator<Item = usize> + '_ {
        self.segments.iter().flat_map(|segment| {
            (0..segment.pages)
                .filter(|&page| test(&segment.mapped, page))
                .map(|page| segment.base + page * PAGE_SIZE)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEGMENT: usize = SEGMENT_PAGES * PAGE_SIZE;
    const NO_LIMIT: usize = usize::MAX;

    /// Hands out segment addresses and counts what is asked for.
    struct World {
        next: usize,
        segments: Vec<(usize, usize)>,
        maps: Vec<usize>,
        refuse_maps: bool,
    }

    impl World {
        fn new() -> World {
            World {
                next: 16 * SEGMENT,
                segments: Vec::new(),
                maps: Vec::new(),
                refuse_maps: false,
            }
        }

        fn take(
            &mut self,
            set: &mut PageSet,
            count: usize,
            align: usize,
            limit: usize,
        ) -> Option<usize> {
            let World {
                next,
                segments,
                maps,
                refuse_maps,
            } = self;
            set.take(
                count,
                align,
                limit,
                &mut |pages| {
                    let base = *next;
                    *next += pages * PAGE_SIZE;
                    segments.push((base, pages));
                    Some(base)
                },
                &mut |address| {
                    if *refuse_maps {
                        return false;
                    }
                    maps.push(address);
                    true
                },
            )
        }
    }

    #[test]
    fn pages_are_mapped_once_and_reused() {
        let mut world = World::new();
        let mut set = PageSet::new();
        let first = world.take(&mut set, 1, 1, NO_LIMIT).unwrap();
        let second = world.take(&mut set, 3, 1, NO_LIMIT).unwrap();
        assert_eq!(first, 16 * SEGMENT);
        assert_eq!(second, first + PAGE_SIZE);
        assert_eq!(world.segments, [(16 * SEGMENT, SEGMENT_PAGES)]);
        assert_eq!((set.mapped_pages(), set.used_pages()), (4, 4));

        // Given back: still mapped, and handed out again without mapping.
        assert!(set.give(second, 3));
        assert_eq!((set.mapped_pages(), set.used_pages()), (4, 1));
        let again = world.take(&mut set, 2, 1, NO_LIMIT).unwrap();
        assert_eq!(again, second);
        assert_eq!(world.maps.len(), 4);
        assert_eq!(set.mapped().count(), 4);
        assert_eq!(
            set.segments().collect::<Vec<_>>(),
            [(16 * SEGMENT, SEGMENT)]
        );
    }

    #[test]
    fn runs_are_contiguous_aligned_and_disjoint() {
        let mut world = World::new();
        let mut set = PageSet::new();
        let mut runs: Vec<(usize, usize)> = Vec::new();
        for (count, align) in [(1, 1), (5, 4), (1, 1), (16, 16), (3, 1), (2, 2), (64, 64)] {
            let address = world.take(&mut set, count, align, NO_LIMIT).unwrap();
            assert_eq!(address % (align * PAGE_SIZE), 0, "run of {count}");
            runs.push((address, address + count * PAGE_SIZE));
        }
        runs.sort_unstable();
        for pair in runs.windows(2) {
            assert!(pair[0].1 <= pair[1].0, "runs overlap");
        }
        // The gaps that alignment left are filled by smaller requests.
        let filler = world.take(&mut set, 1, 1, NO_LIMIT).unwrap();
        assert!(filler < runs.last().unwrap().0);
    }

    #[test]
    fn a_full_segment_is_followed_by_another() {
        let mut world = World::new();
        let mut set = PageSet::new();
        let whole = world.take(&mut set, SEGMENT_PAGES, 1, NO_LIMIT).unwrap();
        let next = world.take(&mut set, 1, 1, NO_LIMIT).unwrap();
        assert_eq!(next, whole + SEGMENT);
        // A run longer than a segment gets a segment of its own size.
        let large = world
            .take(&mut set, SEGMENT_PAGES + 1, 1, NO_LIMIT)
            .unwrap();
        assert_eq!(world.segments.last(), Some(&(large, 2 * SEGMENT_PAGES)));
        assert_eq!(set.used_pages(), 2 * SEGMENT_PAGES + 2);
        assert!(set.give(large, SEGMENT_PAGES + 1));
        assert!(set.give(whole, SEGMENT_PAGES));
        assert_eq!(set.used_pages(), 1);
    }

    #[test]
    fn the_limit_counts_mapped_pages() {
        let mut world = World::new();
        let mut set = PageSet::new();
        let first = world.take(&mut set, 6, 1, 8).unwrap();
        assert!(world.take(&mut set, 3, 1, 8).is_none());
        assert!(world.take(&mut set, 2, 1, 8).is_some());
        assert_eq!(set.mapped_pages(), 8);
        // Pages that are already mapped do not count again.
        assert!(set.give(first, 6));
        assert!(world.take(&mut set, 6, 1, 8).is_some());
        assert!(world.take(&mut set, 1, 1, 8).is_none());
        // A request that could never fit does not even take addresses.
        let mut empty = PageSet::new();
        assert!(world.take(&mut empty, 9, 1, 8).is_none());
        assert_eq!(empty.segments().count(), 0);
    }

    #[test]
    fn a_failed_mapping_fails_the_request_only() {
        let mut world = World::new();
        let mut set = PageSet::new();
        world.refuse_maps = true;
        assert!(world.take(&mut set, 2, 1, NO_LIMIT).is_none());
        assert_eq!((set.mapped_pages(), set.used_pages()), (0, 0));
        world.refuse_maps = false;
        assert!(world.take(&mut set, 2, 1, NO_LIMIT).is_some());
        assert_eq!((set.mapped_pages(), set.used_pages()), (2, 2));
    }

    #[test]
    fn bad_requests_are_refused() {
        let mut world = World::new();
        let mut set = PageSet::new();
        assert!(world.take(&mut set, 0, 1, NO_LIMIT).is_none());
        assert!(world.take(&mut set, 1, 3, NO_LIMIT).is_none());
        assert!(
            world
                .take(&mut set, 1, 2 * SEGMENT_PAGES, NO_LIMIT)
                .is_none()
        );
        let run = world.take(&mut set, 4, 1, NO_LIMIT).unwrap();
        // Not handed out, not page-aligned, not ours, too long, twice.
        assert!(!set.give(run + 4 * PAGE_SIZE, 1));
        assert!(!set.give(run + 1, 1));
        assert!(!set.give(SEGMENT, 1));
        assert!(!set.give(run, 5));
        assert!(!set.give(run, 0));
        assert!(set.give(run, 4));
        assert!(!set.give(run, 4));
        assert_eq!(set.used_pages(), 0);
    }
}
