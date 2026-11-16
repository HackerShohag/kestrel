// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! A bounded single-producer, single-consumer ring.
//!
//! This is the channel for work that crosses CPUs: one side only pushes,
//! the other only pops, and neither ever waits for a lock. Each side owns
//! one index; the only shared state is those two indices, each written by
//! exactly one side.
//!
//! The two ends are separate handles, [`Producer`] and [`Consumer`]. Their
//! methods take `&mut self`, so the type system guarantees there is at most
//! one pusher and one popper at a time.

use alloc::boxed::Box;
use alloc::sync::Arc;
use core::cell::UnsafeCell;
use core::mem::MaybeUninit;
use core::sync::atomic::{AtomicUsize, Ordering};

/// Keeps a value on its own cache line, so that the producer's and the
/// consumer's indices do not slow each other down.
#[repr(align(64))]
struct CacheLine<T>(T);

struct Ring<T> {
    slots: Box<[UnsafeCell<MaybeUninit<T>>]>,
    /// Capacity minus one; the capacity is a power of two.
    mask: usize,
    /// Number of values ever popped. Written by the consumer only.
    head: CacheLine<AtomicUsize>,
    /// Number of values ever pushed. Written by the producer only.
    tail: CacheLine<AtomicUsize>,
}

// SAFETY: a slot is accessed by the producer only while it lies in the free
// part of the ring and by the consumer only while it lies in the filled
// part; the indices that separate the two parts are atomics, each advanced
// by one side after it is done with the slot. Values move between the two
// sides, hence `T: Send`.
unsafe impl<T: Send> Sync for Ring<T> {}
// SAFETY: as above.
unsafe impl<T: Send> Send for Ring<T> {}

impl<T> Drop for Ring<T> {
    fn drop(&mut self) {
        let tail = *self.tail.0.get_mut();
        let mut head = *self.head.0.get_mut();
        while head != tail {
            // SAFETY: slots between head and tail hold values that were
            // pushed and not popped; `&mut self` means no handle is left.
            unsafe { self.slots[head & self.mask].get_mut().assume_init_drop() };
            head = head.wrapping_add(1);
        }
    }
}

/// The pushing end of a ring.
pub struct Producer<T> {
    ring: Arc<Ring<T>>,
    /// The consumer's index as last seen; re-read only when the ring looks
    /// full, which keeps the common case off the consumer's cache line.
    seen_head: usize,
}

/// The popping end of a ring.
pub struct Consumer<T> {
    ring: Arc<Ring<T>>,
    /// The producer's index as last seen; re-read only when the ring looks
    /// empty.
    seen_tail: usize,
}

/// Create a ring that holds at least `capacity` values (rounded up to a
/// power of two, and at least one).
pub fn ring<T>(capacity: usize) -> (Producer<T>, Consumer<T>) {
    let capacity = capacity.max(1).next_power_of_two();
    let slots = (0..capacity)
        .map(|_| UnsafeCell::new(MaybeUninit::uninit()))
        .collect();
    let ring = Arc::new(Ring {
        slots,
        mask: capacity - 1,
        head: CacheLine(AtomicUsize::new(0)),
        tail: CacheLine(AtomicUsize::new(0)),
    });
    (
        Producer {
            ring: ring.clone(),
            seen_head: 0,
        },
        Consumer { ring, seen_tail: 0 },
    )
}

impl<T> Producer<T> {
    /// Number of values the ring can hold.
    pub fn capacity(&self) -> usize {
        self.ring.mask + 1
    }

    /// Append `value`. If the ring is full the value comes back.
    pub fn push(&mut self, value: T) -> Result<(), T> {
        let ring = &*self.ring;
        let tail = ring.tail.0.load(Ordering::Relaxed);
        if tail.wrapping_sub(self.seen_head) > ring.mask {
            self.seen_head = ring.head.0.load(Ordering::Acquire);
            if tail.wrapping_sub(self.seen_head) > ring.mask {
                return Err(value);
            }
        }
        // SAFETY: fewer than `capacity` values lie between the consumer's
        // index and `tail`, so slot `tail` is free: the consumer does not
        // touch it until `tail` is published below, and there is no other
        // producer (`&mut self`).
        unsafe { (*ring.slots[tail & ring.mask].get()).write(value) };
        ring.tail.0.store(tail.wrapping_add(1), Ordering::Release);
        Ok(())
    }

    /// Whether the consumer's handle is gone, so that pushed values would
    /// never be read.
    pub fn is_disconnected(&self) -> bool {
        Arc::strong_count(&self.ring) == 1
    }
}

impl<T> Consumer<T> {
    /// Number of values the ring can hold.
    pub fn capacity(&self) -> usize {
        self.ring.mask + 1
    }

    /// Remove the oldest value, if there is one.
    pub fn pop(&mut self) -> Option<T> {
        let ring = &*self.ring;
        let head = ring.head.0.load(Ordering::Relaxed);
        if head == self.seen_tail {
            self.seen_tail = ring.tail.0.load(Ordering::Acquire);
            if head == self.seen_tail {
                return None;
            }
        }
        // SAFETY: `head` is behind the producer's published index, so slot
        // `head` holds a value the producer finished writing, and the
        // producer does not reuse the slot until `head` is published below.
        // There is no other consumer (`&mut self`).
        let value = unsafe { (*ring.slots[head & ring.mask].get()).assume_init_read() };
        ring.head.0.store(head.wrapping_add(1), Ordering::Release);
        Some(value)
    }

    /// Whether the producer's handle is gone. Values already pushed can
    /// still be popped.
    pub fn is_disconnected(&self) -> bool {
        Arc::strong_count(&self.ring) == 1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize as Counter;

    #[test]
    fn fills_and_drains_in_order() {
        let (mut producer, mut consumer) = ring::<u32>(3);
        assert_eq!(producer.capacity(), 4);
        assert_eq!(consumer.pop(), None);
        for value in 0..4 {
            assert_eq!(producer.push(value), Ok(()));
        }
        assert_eq!(producer.push(99), Err(99));
        assert_eq!(consumer.pop(), Some(0));
        assert_eq!(producer.push(4), Ok(()));
        for value in 1..5 {
            assert_eq!(consumer.pop(), Some(value));
        }
        assert_eq!(consumer.pop(), None);
    }

    #[test]
    fn indices_wrap_around() {
        let (mut producer, mut consumer) = ring::<usize>(2);
        for value in 0..10_000 {
            producer.push(value).unwrap();
            producer.push(value + 1).unwrap();
            assert_eq!(consumer.pop(), Some(value));
            assert_eq!(consumer.pop(), Some(value + 1));
        }
    }

    #[test]
    fn crosses_threads_without_loss() {
        const COUNT: u64 = 200_000;
        let (mut producer, mut consumer) = ring::<u64>(64);
        let pusher = std::thread::spawn(move || {
            for value in 0..COUNT {
                let mut value = value;
                while let Err(back) = producer.push(value) {
                    value = back;
                    std::thread::yield_now();
                }
            }
        });
        let mut expected = 0;
        while expected < COUNT {
            match consumer.pop() {
                Some(value) => {
                    assert_eq!(value, expected);
                    expected += 1;
                }
                None => std::thread::yield_now(),
            }
        }
        pusher.join().unwrap();
        assert_eq!(consumer.pop(), None);
        assert!(consumer.is_disconnected());
    }

    #[test]
    fn drops_what_was_left_inside() {
        static DROPS: Counter = Counter::new(0);
        struct Tracked;
        impl Drop for Tracked {
            fn drop(&mut self) {
                DROPS.fetch_add(1, Ordering::Relaxed);
            }
        }
        let (mut producer, mut consumer) = ring::<Tracked>(8);
        for _ in 0..5 {
            assert!(producer.push(Tracked).is_ok());
        }
        drop(consumer.pop());
        assert_eq!(DROPS.load(Ordering::Relaxed), 1);
        drop(producer);
        drop(consumer);
        assert_eq!(DROPS.load(Ordering::Relaxed), 5);
    }
}
