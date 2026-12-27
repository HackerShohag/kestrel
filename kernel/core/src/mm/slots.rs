// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Which addresses the heap's mapped blocks have (see `large`): a fixed
//! table, because the allocator cannot allocate.
//!
//! There is a class of slots for each power of two of pages, and each class
//! has the same span of addresses. A slot whose block is gone is *stale*:
//! CPUs may still have its translations cached, so it is not handed out
//! before they have all been told to forget them.

/// Classes, for blocks of 2 pages, 4 pages and so on (32 GiB at most).
pub(super) const CLASSES: usize = 23;
/// Addresses each class spans, in pages (128 GiB).
pub(super) const SPAN: usize = 1 << 25;
const WORDS: usize = 8;

/// A set of slots.
type Bits = [[u64; WORDS]; CLASSES];

/// The smallest class whose slots hold `pages` pages.
pub(super) fn class_of(pages: usize) -> Option<usize> {
    let order = pages.max(2).checked_next_power_of_two()?.trailing_zeros() as usize;
    (order <= CLASSES).then(|| order - 1)
}

/// Pages in a slot of `class`. A slot is aligned to its own size.
pub(super) const fn pages_in(class: usize) -> usize {
    2 << class
}

/// Slots of `class`.
const fn slots_in(class: usize) -> usize {
    let fit = SPAN / pages_in(class);
    if fit < WORDS * 64 { fit } else { WORDS * 64 }
}

/// The first page of a slot, counted from the start of the area.
pub(super) const fn first_page(class: usize, slot: usize) -> usize {
    class * SPAN + slot * pages_in(class)
}

/// The class and number of the slot that begins at `page`.
pub(super) fn slot_at(page: usize) -> Option<(usize, usize)> {
    let (class, offset) = (page / SPAN, page % SPAN);
    if class >= CLASSES || !offset.is_multiple_of(pages_in(class)) {
        return None;
    }
    let slot = offset / pages_in(class);
    (slot < slots_in(class)).then_some((class, slot))
}

pub(super) struct Slots {
    /// Holding a block.
    used: Bits,
    /// Empty, but some CPU may remember what was there.
    stale: Bits,
    /// Those of `stale` that the flush under way is for.
    flushing: Option<Bits>,
}

impl Slots {
    pub(super) const fn new() -> Slots {
        Slots {
            used: [[0; WORDS]; CLASSES],
            stale: [[0; WORDS]; CLASSES],
            flushing: None,
        }
    }

    /// Take the lowest slot of `class` that is empty and not stale.
    pub(super) fn take(&mut self, class: usize) -> Option<usize> {
        let slot = (0..WORDS).find_map(|word| {
            let free = !(self.used[class][word] | self.stale[class][word]);
            (free != 0).then(|| word * 64 + free.trailing_zeros() as usize)
        })?;
        if slot >= slots_in(class) {
            return None;
        }
        self.used[class][slot / 64] |= 1 << (slot % 64);
        Some(slot)
    }

    /// The block in a slot is gone: it is stale now. False if there was
    /// none.
    pub(super) fn give(&mut self, class: usize, slot: usize) -> bool {
        let (word, bit) = (slot / 64, 1 << (slot % 64));
        if self.used[class][word] & bit == 0 {
            return false;
        }
        self.used[class][word] &= !bit;
        self.stale[class][word] |= bit;
        true
    }

    /// Whether so many slots of `class` are stale that it is time to flush.
    pub(super) fn wants_flush(&self, class: usize) -> bool {
        let stale: u32 = self.stale[class].iter().map(|word| word.count_ones()).sum();
        stale as usize * 4 >= slots_in(class)
    }

    /// Before a flush of every CPU: remember which slots it is for. False if
    /// another one is under way; two at a time could take a slot for flushed
    /// that was used and given back in between.
    pub(super) fn begin_flush(&mut self) -> bool {
        if self.flushing.is_some() {
            return false;
        }
        self.flushing = Some(self.stale);
        true
    }

    /// After it: those slots can be taken again.
    pub(super) fn end_flush(&mut self) {
        let Some(flushed) = self.flushing.take() else {
            return;
        };
        for (stale, flushed) in self.stale.iter_mut().zip(&flushed) {
            for (stale, flushed) in stale.iter_mut().zip(flushed) {
                *stale &= !flushed;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classes_hold_what_they_are_for() {
        assert_eq!(class_of(1), Some(0));
        assert_eq!(class_of(2), Some(0));
        assert_eq!(class_of(3), Some(1));
        assert_eq!(class_of(4096), Some(11));
        assert_eq!(class_of(4097), Some(12));
        assert_eq!(class_of(pages_in(CLASSES - 1)), Some(CLASSES - 1));
        assert_eq!(class_of(pages_in(CLASSES - 1) + 1), None);
        assert_eq!(class_of(usize::MAX), None);
    }

    #[test]
    fn slots_do_not_overlap_and_are_found_again() {
        let mut end = 0;
        for class in 0..CLASSES {
            assert!(slots_in(class) >= 4);
            for slot in 0..slots_in(class) {
                let first = first_page(class, slot);
                assert!(first >= end && first.is_multiple_of(pages_in(class)));
                end = first + pages_in(class);
                assert_eq!(slot_at(first), Some((class, slot)));
                assert_eq!(slot_at(first + 1), None);
            }
            assert!(end <= (class + 1) * SPAN);
        }
        assert_eq!(slot_at(CLASSES * SPAN), None);
        // Past the slots of a small class, still in its span.
        assert_eq!(slot_at(512 * pages_in(0)), None);
    }

    #[test]
    fn a_slot_comes_back_only_after_a_flush() {
        let mut slots = Slots::new();
        let class = CLASSES - 1;
        let all: Vec<_> = core::iter::from_fn(|| slots.take(class)).collect();
        assert_eq!(all, [0, 1, 2, 3]);
        assert!(!slots.wants_flush(class));
        assert!(slots.give(class, 2));
        assert!(!slots.give(class, 2), "given back twice");
        assert!(slots.wants_flush(class));
        assert_eq!(slots.take(class), None);

        assert!(slots.begin_flush());
        assert_eq!(slots.take(class), None);
        // Given back while the flush runs: that one is for the next.
        assert!(slots.give(class, 1));
        assert!(!slots.begin_flush());
        slots.end_flush();
        assert_eq!(slots.take(class), Some(2));
        assert_eq!(slots.take(class), None);
        assert!(slots.begin_flush());
        slots.end_flush();
        assert_eq!(slots.take(class), Some(1));
    }

    #[test]
    fn classes_are_apart() {
        let mut slots = Slots::new();
        for expected in 0..512 {
            assert_eq!(slots.take(0), Some(expected));
        }
        assert_eq!(slots.take(0), None);
        assert_eq!(slots.take(1), Some(0));
        assert!(!slots.give(2, 0));
    }
}
