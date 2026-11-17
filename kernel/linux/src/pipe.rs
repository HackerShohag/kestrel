// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Pipes: a buffer between a writing end and a reading end. Reading waits
//! for data and returns 0 once every writer has gone; writing waits for
//! room and fails with `EPIPE` (and `SIGPIPE`) once every reader has gone.

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicUsize, Ordering};

use kestrel_core::sync::SpinLock;
use kestrel_sync::WaitQueue;
use kestrel_vfs::{Errno, FileType, Metadata, Result};

use crate::family;
use crate::file::{File, Readiness};
use crate::poll;
use crate::signal::SIGPIPE;

/// How much a pipe holds, as on Linux.
pub const CAPACITY: usize = 64 * 1024;

struct Pipe {
    data: SpinLock<VecDeque<u8>>,
    readers: AtomicUsize,
    writers: AtomicUsize,
    changed: WaitQueue,
}

pub struct ReadEnd(Arc<Pipe>);
pub struct WriteEnd(Arc<Pipe>);

/// A new pipe: its reading and writing ends.
pub fn pipe() -> (Arc<dyn File>, Arc<dyn File>) {
    let pipe = Arc::new(Pipe {
        data: SpinLock::new(VecDeque::new()),
        readers: AtomicUsize::new(1),
        writers: AtomicUsize::new(1),
        changed: WaitQueue::new(),
    });
    (Arc::new(ReadEnd(pipe.clone())), Arc::new(WriteEnd(pipe)))
}

impl Pipe {
    /// Something changed: wake the other end, and whoever polls.
    fn notify(&self) {
        self.changed.wake_all();
        poll::notify();
    }
}

fn metadata(pipe: &Pipe) -> Metadata {
    Metadata {
        device: 0,
        // Unique while the pipe lives: where it is.
        inode: pipe as *const Pipe as usize as u64,
        kind: FileType::Fifo,
        permissions: 0o600,
        links: 1,
        uid: 0,
        gid: 0,
        size: 0,
        rdev: (0, 0),
    }
}

impl File for ReadEnd {
    fn read(&self, buffer: &mut [u8]) -> Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let pipe = &self.0;
        let read = pipe.changed.wait_until(|| {
            let mut data = pipe.data.lock();
            if !data.is_empty() {
                let len = buffer.len().min(data.len());
                for (slot, byte) in buffer.iter_mut().zip(data.drain(..len)) {
                    *slot = byte;
                }
                return Some(Ok(len));
            }
            if pipe.writers.load(Ordering::Acquire) == 0 {
                return Some(Ok(0));
            }
            drop(data);
            family::interrupted().then_some(Err(Errno::EINTR))
        });
        pipe.notify();
        read
    }

    fn metadata(&self) -> Metadata {
        metadata(&self.0)
    }

    fn access_mode(&self) -> u64 {
        0
    }

    fn readiness(&self) -> Readiness {
        let writers = self.0.writers.load(Ordering::Acquire);
        Readiness {
            readable: !self.0.data.lock().is_empty() || writers == 0,
            writable: false,
            hangup: writers == 0,
        }
    }
}

impl File for WriteEnd {
    fn write(&self, bytes: &[u8]) -> Result<usize> {
        let pipe = &self.0;
        let mut done = 0;
        while done < bytes.len() {
            let wrote = pipe.changed.wait_until(|| {
                if pipe.readers.load(Ordering::Acquire) == 0 {
                    return Some(Err(Errno::EPIPE));
                }
                let mut data = pipe.data.lock();
                let room = CAPACITY - data.len();
                if room > 0 {
                    let len = room.min(bytes.len() - done);
                    data.extend(&bytes[done..done + len]);
                    return Some(Ok(len));
                }
                drop(data);
                family::interrupted().then_some(Err(Errno::EINTR))
            });
            pipe.notify();
            match wrote {
                Ok(len) => done += len,
                Err(Errno::EPIPE) => {
                    if let Some(me) = family::current() {
                        me.send(SIGPIPE);
                    }
                    return if done > 0 {
                        Ok(done)
                    } else {
                        Err(Errno::EPIPE)
                    };
                }
                Err(error) => return if done > 0 { Ok(done) } else { Err(error) },
            }
        }
        Ok(done)
    }

    fn metadata(&self) -> Metadata {
        metadata(&self.0)
    }

    fn access_mode(&self) -> u64 {
        1
    }

    fn readiness(&self) -> Readiness {
        let readers = self.0.readers.load(Ordering::Acquire);
        Readiness {
            readable: false,
            writable: self.0.data.lock().len() < CAPACITY || readers == 0,
            hangup: false,
        }
    }
}

impl Drop for ReadEnd {
    fn drop(&mut self) {
        self.0.readers.fetch_sub(1, Ordering::AcqRel);
        self.0.notify();
    }
}

impl Drop for WriteEnd {
    fn drop(&mut self) {
        self.0.writers.fetch_sub(1, Ordering::AcqRel);
        self.0.notify();
    }
}
