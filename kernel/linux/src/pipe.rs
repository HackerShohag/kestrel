// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Pipes: a buffer between a writing end and a reading end. Reading waits
//! for data and returns 0 once every writer has gone; writing waits for
//! room and fails with `EPIPE` (and `SIGPIPE`) once every reader has gone.
//!
//! A FIFO (a named pipe, made with `mknod` or `mkfifo`) is a pipe that
//! processes reach through a node in the file system: [`open_fifo`] gives
//! every opener an end of the same pipe, which lives while any end does.
//! Opening one end waits for the other, unless the opener asked not to
//! wait.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::{Arc, Weak};
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use kestrel_core::sync::SpinLock;
use kestrel_sync::WaitQueue;
use kestrel_vfs::{Errno, FileType, Inode, Metadata, Result};

use crate::family;
use crate::file::{File, Readiness};
use crate::poll;
use crate::signal::SIGPIPE;

/// How much a pipe holds, as on Linux.
pub const CAPACITY: usize = 64 * 1024;
const PAGE: usize = 4096;

/// What a new pipe holds: 64 KiB, or less for those who are not root if
/// `/proc/sys/fs/pipe-max-size` says less, as on Linux.
fn initial_capacity() -> usize {
    let root = family::current().is_none_or(|process| process.ids().euid == 0);
    let max = crate::procfs::sys_number("fs", "pipe-max-size").unwrap_or(1 << 20) as usize;
    if root || max >= CAPACITY {
        CAPACITY
    } else {
        (max / PAGE).max(1) * PAGE
    }
}

pub struct Pipe {
    data: SpinLock<VecDeque<u8>>,
    readers: AtomicUsize,
    writers: AtomicUsize,
    /// How many times each end was opened: an opener waiting for the
    /// other end goes on when one opened, even if it is gone again.
    reader_opens: AtomicU64,
    writer_opens: AtomicU64,
    changed: WaitQueue,
    /// How many bytes it holds (`F_SETPIPE_SZ`).
    capacity: AtomicUsize,
    /// The file system node of a FIFO, which its ends report.
    node: Option<Arc<dyn Inode>>,
}

pub struct ReadEnd(Arc<Pipe>);
pub struct WriteEnd(Arc<Pipe>);

/// A new pipe: its reading and writing ends.
pub fn pipe() -> (Arc<dyn File>, Arc<dyn File>) {
    let pipe = Arc::new(Pipe {
        data: SpinLock::new(VecDeque::new()),
        readers: AtomicUsize::new(1),
        writers: AtomicUsize::new(1),
        reader_opens: AtomicU64::new(1),
        writer_opens: AtomicU64::new(1),
        changed: WaitQueue::new(),
        capacity: AtomicUsize::new(initial_capacity()),
        node: None,
    });
    (Arc::new(ReadEnd(pipe.clone())), Arc::new(WriteEnd(pipe)))
}

/// The pipe of each FIFO that has an open end, by file system and inode.
static FIFOS: SpinLock<BTreeMap<(u64, u64), Weak<Pipe>>> = SpinLock::new(BTreeMap::new());

/// Open the FIFO at `node` for reading, writing or both. Without
/// `nonblocking`, a reader waits until a writer has opened it and a writer
/// until a reader has (`EINTR` if a signal comes first). With it, a reader
/// does not wait, and a writer fails with `ENXIO` while there is no
/// reader. Opened for both, nothing waits.
pub fn open_fifo(
    node: Arc<dyn Inode>,
    read: bool,
    write: bool,
    nonblocking: bool,
) -> Result<Arc<dyn File>> {
    let metadata = node.metadata();
    let key = (metadata.device, metadata.inode);
    let pipe = {
        let mut fifos = FIFOS.lock();
        fifos.retain(|_, pipe| pipe.strong_count() > 0);
        match fifos.get(&key).and_then(Weak::upgrade) {
            Some(pipe) => pipe,
            None => {
                let pipe = Arc::new(Pipe {
                    data: SpinLock::new(VecDeque::new()),
                    readers: AtomicUsize::new(0),
                    writers: AtomicUsize::new(0),
                    reader_opens: AtomicU64::new(0),
                    writer_opens: AtomicU64::new(0),
                    changed: WaitQueue::new(),
                    capacity: AtomicUsize::new(initial_capacity()),
                    node: Some(node),
                });
                fifos.insert(key, Arc::downgrade(&pipe));
                pipe
            }
        }
    };
    if read && write {
        {
            let _one = pipe.data.lock();
            pipe.readers.fetch_add(1, Ordering::AcqRel);
            pipe.writers.fetch_add(1, Ordering::AcqRel);
            pipe.reader_opens.fetch_add(1, Ordering::AcqRel);
            pipe.writer_opens.fetch_add(1, Ordering::AcqRel);
        }
        pipe.notify();
        return Ok(Arc::new(BothEnds(ReadEnd(pipe.clone()), WriteEnd(pipe))));
    }
    if write && nonblocking && pipe.readers.load(Ordering::Acquire) == 0 {
        return Err(Errno::ENXIO);
    }
    let (others, other_opens) = if read {
        (&pipe.writers, &pipe.writer_opens)
    } else {
        (&pipe.readers, &pipe.reader_opens)
    };
    // In one step, as Linux does under the pipe's lock: once this end
    // counts, the other may open, do its work and be gone before the wait
    // below begins, and must still be noticed.
    let (there, seen) = {
        let _one = pipe.data.lock();
        if read {
            pipe.readers.fetch_add(1, Ordering::AcqRel);
            pipe.reader_opens.fetch_add(1, Ordering::AcqRel);
        } else {
            pipe.writers.fetch_add(1, Ordering::AcqRel);
            pipe.writer_opens.fetch_add(1, Ordering::AcqRel);
        }
        (
            others.load(Ordering::Acquire) > 0,
            other_opens.load(Ordering::Acquire),
        )
    };
    // The end exists from here on, so that dropping it undoes the count.
    let end: Arc<dyn File> = if read {
        Arc::new(ReadEnd(pipe.clone()))
    } else {
        Arc::new(WriteEnd(pipe.clone()))
    };
    pipe.notify();
    if nonblocking || there {
        return Ok(end);
    }
    pipe.changed.wait_until(|| {
        if other_opens.load(Ordering::Acquire) != seen {
            Some(Ok(()))
        } else if family::interrupted() {
            Some(Err(Errno::EINTR))
        } else {
            None
        }
    })?;
    Ok(end)
}

impl Pipe {
    /// What `tee` copies: the first bytes, left where they are.
    pub fn peek(&self, buffer: &mut [u8]) -> usize {
        let data = self.data.lock();
        let len = buffer.len().min(data.len());
        for (slot, byte) in buffer.iter_mut().zip(data.iter()) {
            *slot = *byte;
        }
        len
    }

    /// How many bytes it holds.
    pub fn capacity(&self) -> usize {
        self.capacity.load(Ordering::Relaxed)
    }

    /// `F_SETPIPE_SZ`: hold `size` bytes, rounded up to a power of two
    /// pages (at least one); `EBUSY` if what is in it would not fit.
    /// Returns the new size.
    pub fn resize(&self, size: usize) -> Result<usize> {
        let pages = size.div_ceil(PAGE).max(1).next_power_of_two();
        let size = pages * PAGE;
        let data = self.data.lock();
        if data.len() > size {
            return Err(Errno::EBUSY);
        }
        self.capacity.store(size, Ordering::Relaxed);
        drop(data);
        self.notify();
        Ok(size)
    }

    /// Whether a whole page of it is free: when Linux reports a pipe
    /// writable (it keeps data in page buffers).
    fn has_free_page(&self) -> bool {
        self.len().div_ceil(PAGE) < self.capacity() / PAGE
    }

    /// How many bytes are in it.
    pub fn len(&self) -> usize {
        self.data.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// How many more bytes fit.
    pub fn room(&self) -> usize {
        self.capacity().saturating_sub(self.len())
    }

    /// Whether every writer is gone: what is in it is the last.
    pub fn ended(&self) -> bool {
        self.writers.load(Ordering::Acquire) == 0
    }

    /// Something changed: wake the other end, and whoever polls it.
    fn notify(&self) {
        self.changed.wake_all();
        poll::notify_on(self.key());
    }

    /// The wait key of both ends: where the pipe is.
    pub fn key(&self) -> usize {
        self as *const Pipe as usize
    }

    /// Read what is there: `None` if a reader would have to wait.
    fn take(&self, buffer: &mut [u8]) -> Option<Result<usize>> {
        let mut data = self.data.lock();
        if !data.is_empty() {
            let len = buffer.len().min(data.len());
            for (slot, byte) in buffer.iter_mut().zip(data.drain(..len)) {
                *slot = byte;
            }
            return Some(Ok(len));
        }
        if self.writers.load(Ordering::Acquire) == 0 {
            return Some(Ok(0));
        }
        None
    }

    /// Write what fits: `None` if a writer would have to wait.
    fn put(&self, bytes: &[u8]) -> Option<Result<usize>> {
        if self.readers.load(Ordering::Acquire) == 0 {
            return Some(Err(Errno::EPIPE));
        }
        let mut data = self.data.lock();
        let room = self.capacity().saturating_sub(data.len());
        if room == 0 {
            return None;
        }
        let len = room.min(bytes.len());
        data.extend(&bytes[..len]);
        Some(Ok(len))
    }
}

/// A write found no readers: the writer gets `SIGPIPE` too.
fn broken() -> Errno {
    if let Some(me) = family::current() {
        me.send(SIGPIPE);
    }
    Errno::EPIPE
}

fn metadata(pipe: &Pipe) -> Metadata {
    if let Some(node) = &pipe.node {
        return node.metadata();
    }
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
        times: kestrel_vfs::Times::default(),
    }
}

impl File for ReadEnd {
    fn wait_key(&self) -> usize {
        self.0.key()
    }

    fn pipe(&self) -> Option<&Arc<Pipe>> {
        Some(&self.0)
    }

    fn read(&self, buffer: &mut [u8]) -> Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let pipe = &self.0;
        let read = pipe.changed.wait_until(|| {
            pipe.take(buffer)
                .or_else(|| family::interrupted().then_some(Err(Errno::EINTR)))
        });
        pipe.notify();
        read
    }

    fn try_read(&self, buffer: &mut [u8]) -> Result<usize> {
        if buffer.is_empty() {
            return Ok(0);
        }
        let read = self.0.take(buffer).unwrap_or(Err(Errno::EAGAIN));
        self.0.notify();
        read
    }

    fn metadata(&self) -> Metadata {
        metadata(&self.0)
    }

    fn readable_bytes(&self) -> Option<usize> {
        Some(self.0.data.lock().len())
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
    fn wait_key(&self) -> usize {
        self.0.key()
    }

    fn pipe(&self) -> Option<&Arc<Pipe>> {
        Some(&self.0)
    }

    /// `FIONREAD` answers on either end, as on Linux.
    fn readable_bytes(&self) -> Option<usize> {
        Some(self.0.len())
    }

    fn write(&self, bytes: &[u8]) -> Result<usize> {
        let pipe = &self.0;
        let mut done = 0;
        while done < bytes.len() {
            let wrote = pipe.changed.wait_until(|| {
                pipe.put(&bytes[done..])
                    .or_else(|| family::interrupted().then_some(Err(Errno::EINTR)))
            });
            pipe.notify();
            match wrote {
                Ok(len) => done += len,
                Err(Errno::EPIPE) => {
                    let error = broken();
                    return if done > 0 { Ok(done) } else { Err(error) };
                }
                Err(error) => return if done > 0 { Ok(done) } else { Err(error) },
            }
        }
        Ok(done)
    }

    fn try_write(&self, bytes: &[u8]) -> Result<usize> {
        let wrote = match self.0.put(bytes) {
            None => Err(Errno::EAGAIN),
            Some(Err(Errno::EPIPE)) => Err(broken()),
            Some(result) => result,
        };
        self.0.notify();
        wrote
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
            writable: self.0.has_free_page() || readers == 0,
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

/// A FIFO opened for reading and writing at once.
struct BothEnds(ReadEnd, WriteEnd);

impl File for BothEnds {
    fn wait_key(&self) -> usize {
        self.0.0.key()
    }

    fn pipe(&self) -> Option<&Arc<Pipe>> {
        Some(&self.0.0)
    }

    fn read(&self, buffer: &mut [u8]) -> Result<usize> {
        self.0.read(buffer)
    }

    fn try_read(&self, buffer: &mut [u8]) -> Result<usize> {
        self.0.try_read(buffer)
    }

    fn write(&self, bytes: &[u8]) -> Result<usize> {
        self.1.write(bytes)
    }

    fn try_write(&self, bytes: &[u8]) -> Result<usize> {
        self.1.try_write(bytes)
    }

    fn metadata(&self) -> Metadata {
        self.0.metadata()
    }

    fn readable_bytes(&self) -> Option<usize> {
        self.0.readable_bytes()
    }

    fn access_mode(&self) -> u64 {
        2
    }

    fn readiness(&self) -> Readiness {
        let read = self.0.readiness();
        let write = self.1.readiness();
        Readiness {
            readable: read.readable,
            writable: write.writable,
            hangup: false,
        }
    }
}
