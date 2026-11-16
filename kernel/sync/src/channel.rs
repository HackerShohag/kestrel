// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Channels between tasks.
//!
//! [`spsc`] connects exactly one sending task with one receiving task
//! through the core's lock-free ring. It is the building block for moving
//! work between CPUs: as long as neither side has to wait, a transfer
//! touches no lock.

use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};

use kestrel_core::sync::spsc::{self as ring, Consumer, Producer};

use crate::WaitQueue;

/// What the two ends share besides the ring.
///
/// Each end announces its own departure in a flag *before* it wakes the
/// other end. Looking at whether the ring's other handle still exists
/// would not do: a handle is released only after the departing end's
/// `Drop` has run, so the woken task could look too early, see the handle,
/// and go back to sleep with nobody left to wake it.
struct Wakers {
    /// The receiver waits here when the ring is empty.
    not_empty: WaitQueue,
    /// The sender waits here when the ring is full.
    not_full: WaitQueue,
    sender_gone: AtomicBool,
    receiver_gone: AtomicBool,
}

/// The sending end of a single-producer, single-consumer channel.
pub struct Sender<T> {
    producer: Producer<T>,
    wakers: Arc<Wakers>,
}

/// The receiving end of a single-producer, single-consumer channel.
pub struct Receiver<T> {
    consumer: Consumer<T>,
    wakers: Arc<Wakers>,
}

/// Create a channel that buffers at least `capacity` values.
pub fn spsc<T>(capacity: usize) -> (Sender<T>, Receiver<T>) {
    let (producer, consumer) = ring::ring(capacity);
    let wakers = Arc::new(Wakers {
        not_empty: WaitQueue::new(),
        not_full: WaitQueue::new(),
        sender_gone: AtomicBool::new(false),
        receiver_gone: AtomicBool::new(false),
    });
    (
        Sender {
            producer,
            wakers: wakers.clone(),
        },
        Receiver { consumer, wakers },
    )
}

impl<T> Sender<T> {
    /// Send `value` if there is room; otherwise hand it back.
    pub fn try_send(&mut self, value: T) -> Result<(), T> {
        self.producer.push(value)?;
        self.wakers.not_empty.wake_one();
        Ok(())
    }

    /// Send `value`, blocking while the channel is full. If the receiver is
    /// gone the value is handed back.
    pub fn send(&mut self, value: T) -> Result<(), T> {
        let mut value = Some(value);
        let Sender { producer, wakers } = self;
        let sent = wakers.not_full.wait_until(|| {
            if wakers.receiver_gone.load(Ordering::Acquire) {
                return Some(false);
            }
            match producer.push(value.take()?) {
                Ok(()) => Some(true),
                Err(back) => {
                    value = Some(back);
                    None
                }
            }
        });
        if !sent {
            return Err(value.expect("an unsent value is kept"));
        }
        wakers.not_empty.wake_one();
        Ok(())
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        // A receiver blocked on an empty channel has to notice.
        self.wakers.sender_gone.store(true, Ordering::Release);
        self.wakers.not_empty.wake_all();
    }
}

impl<T> Receiver<T> {
    /// Take the oldest value if there is one.
    pub fn try_recv(&mut self) -> Option<T> {
        let value = self.consumer.pop()?;
        self.wakers.not_full.wake_one();
        Some(value)
    }

    /// Take the oldest value, blocking while the channel is empty. Returns
    /// `None` once the sender is gone and everything it sent was received.
    pub fn recv(&mut self) -> Option<T> {
        let Receiver { consumer, wakers } = self;
        let value = wakers.not_empty.wait_until(|| {
            // Checked before the pop: what the sender pushed before it
            // went away must still be delivered.
            let disconnected = wakers.sender_gone.load(Ordering::Acquire);
            match consumer.pop() {
                Some(value) => Some(Some(value)),
                None if disconnected => Some(None),
                None => None,
            }
        })?;
        wakers.not_full.wake_one();
        Some(value)
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        // A sender blocked on a full channel has to notice.
        self.wakers.receiver_gone.store(true, Ordering::Release);
        self.wakers.not_full.wake_all();
    }
}
