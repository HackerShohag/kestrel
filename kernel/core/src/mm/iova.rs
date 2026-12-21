// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The free IO addresses of a DMA space (a much smaller Linux `iova`
//! allocator). A buffer's range comes back when the buffer is freed, so a
//! space serves any number of buffers over its life, not just as many as
//! fit in its addresses once.

use alloc::collections::BTreeMap;

/// Free ranges, by start, each up to its end (exclusive). Neighbours are
/// always merged, so no two ranges touch.
pub struct Ranges {
    free: BTreeMap<u64, u64>,
}

impl Ranges {
    /// All of `start..end` free.
    pub fn new(start: u64, end: u64) -> Ranges {
        let mut free = BTreeMap::new();
        if start < end {
            free.insert(start, end);
        }
        Ranges { free }
    }

    /// The lowest free range of `size` bytes, taken; `None` if no free
    /// range is that long.
    pub fn take(&mut self, size: u64) -> Option<u64> {
        if size == 0 {
            return None;
        }
        let (&start, &end) = self
            .free
            .iter()
            .find(|&(&start, &end)| end - start >= size)?;
        self.free.remove(&start);
        if end - start > size {
            self.free.insert(start + size, end);
        }
        Some(start)
    }

    /// Give back `size` bytes at `start`, which [`take`](Ranges::take)
    /// handed out. Panics if any of it is free already: that would be a
    /// range handed out twice, which the core must never do.
    pub fn give(&mut self, start: u64, size: u64) {
        let end = start.checked_add(size).expect("IO range past the end");
        let before = self.free.range(..=start).next_back().map(|(&s, &e)| (s, e));
        let after = self.free.range(start..).next().map(|(&s, &e)| (s, e));
        assert!(
            before.is_none_or(|(_, e)| e <= start) && after.is_none_or(|(s, _)| s >= end),
            "IO range {start:#x}+{size:#x} given back while free"
        );
        let (mut start, mut end) = (start, end);
        if let Some((s, e)) = before
            && e == start
        {
            self.free.remove(&s);
            start = s;
        }
        if let Some((s, e)) = after
            && s == end
        {
            self.free.remove(&s);
            end = e;
        }
        self.free.insert(start, end);
    }

    /// How many bytes are free.
    pub fn free_bytes(&self) -> u64 {
        self.free.iter().map(|(&start, &end)| end - start).sum()
    }

    /// How many separate free ranges there are.
    pub fn pieces(&self) -> usize {
        self.free.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_come_back_and_merge() {
        let mut ranges = Ranges::new(0x1000, 0x10000);
        let a = ranges.take(0x2000).unwrap();
        let b = ranges.take(0x3000).unwrap();
        let c = ranges.take(0x1000).unwrap();
        assert_eq!((a, b, c), (0x1000, 0x3000, 0x6000));
        assert_eq!(ranges.free_bytes(), 0x10000 - 0x7000);
        // A hole in the middle is used before the space beyond.
        ranges.give(b, 0x3000);
        assert_eq!(ranges.take(0x2000), Some(0x3000));
        assert_eq!(ranges.take(0x2000), Some(0x7000));
        ranges.give(0x3000, 0x2000);
        ranges.give(a, 0x2000);
        ranges.give(c, 0x1000);
        ranges.give(0x7000, 0x2000);
        // Everything merged back into one range.
        assert_eq!(ranges.pieces(), 1);
        assert_eq!(ranges.free_bytes(), 0xf000);
    }

    #[test]
    fn a_space_serves_more_than_its_size_over_time() {
        let mut ranges = Ranges::new(0, 0x10_0000);
        for _ in 0..10_000 {
            let start = ranges.take(0x10_1000 - 0x1000).unwrap();
            ranges.give(start, 0x10_0000);
        }
        assert_eq!(ranges.take(0x10_0001), None);
        assert_eq!(ranges.take(0), None);
    }

    #[test]
    #[should_panic(expected = "given back while free")]
    fn giving_back_a_free_range_panics() {
        let mut ranges = Ranges::new(0, 0x4000);
        let start = ranges.take(0x2000).unwrap();
        ranges.give(start, 0x2000);
        ranges.give(start + 0x1000, 0x1000);
    }
}
