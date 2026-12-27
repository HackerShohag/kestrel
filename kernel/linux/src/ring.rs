// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `kq` queues: submission and completion rings shared with a program
//! (the format is in [`crate::kq`]).
//!
//! `kq_setup` makes a queue and maps its region into the program.
//! `kq_enter` takes what the program has queued, carries each operation
//! out with [`io::execute`], and posts completions; with
//! [`ENTER_GETEVENTS`] it then waits for `min_complete` of them. One call
//! carries any number of operations.
//!
//! Operations run in the calling process, on its memory and descriptors.
//! One whose file would make it wait is kept and tried again while the
//! call waits, or on the next call: completions come in the order
//! operations finish, and a slow file holds up nothing else. A kernel
//! task polling the ring, so that a busy program needs no call at all,
//! is for later: it needs atomic access to the shared region, which the
//! core does not offer to safe code yet.
//!
//! The region is reached only through the kernel's own frame handles, and
//! every index and slot read from it is checked (see [`crate::kq`]).

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::time::Duration;

use kestrel_core::mm::PAGE_SIZE;
use kestrel_core::mm::vm::UFrame;
use kestrel_core::sync::{Mutex, SpinLock};
use kestrel_core::time;
use kestrel_vfs::{Errno, FileType, Metadata, Result};

use crate::family;
use crate::file::{File, FileTable};
use crate::io::{self, Mode};
use crate::kq::{self, Cqe, ENTER_GETEVENTS, Layout, Op, Sqe};
use crate::memory::Memory;
use crate::poll;

/// An operation that could not be done at once.
struct Waiting {
    user_data: u64,
    op: Op,
    /// For a timeout: when it completes.
    deadline: Option<Duration>,
}

struct State {
    /// The kernel's own copies of the indices it owns; the copies in the
    /// region are for the program to read.
    sq_head: u32,
    cq_tail: u32,
    waiting: Vec<Waiting>,
    /// Completions with no free slot yet (the program moved `cq_head`
    /// back, or has not taken completions).
    overflow: VecDeque<Cqe>,
}

/// A queue: its region and what is in flight.
pub struct Kq {
    /// The process that made it. Only it may enter it: the operations work
    /// on the caller's memory, and the region is mapped in the owner's.
    owner: u32,
    layout: Layout,
    frames: Vec<UFrame>,
    /// `None` while a `kq_enter` runs: a second one at the same time is
    /// refused (`EBUSY`).
    state: SpinLock<Option<State>>,
}

impl Kq {
    /// A queue with `entries` submission slots for process `owner`.
    pub fn new(owner: u32, entries: u32) -> Result<Kq> {
        let layout = Layout::new(entries).ok_or(Errno::EINVAL)?;
        let frames = (0..layout.size() / PAGE_SIZE)
            .map(|_| UFrame::alloc_zeroed().ok_or(Errno::ENOMEM))
            .collect::<Result<Vec<UFrame>>>()?;
        let queue = Kq {
            owner,
            layout,
            frames,
            state: SpinLock::new(Some(State {
                sq_head: 0,
                cq_tail: 0,
                waiting: Vec::new(),
                overflow: VecDeque::new(),
            })),
        };
        queue.store(kq::SQ_ENTRIES, layout.entries);
        queue.store(kq::CQ_ENTRIES, layout.cq_entries);
        Ok(queue)
    }

    pub fn layout(&self) -> Layout {
        self.layout
    }

    /// The frames of the region, to map into the program.
    pub fn frames(&self) -> &[UFrame] {
        &self.frames
    }

    /// Slots never straddle a page (`kq` tests that), so every access is
    /// within one frame.
    fn read(&self, offset: usize, buffer: &mut [u8]) {
        let frame = &self.frames[offset / PAGE_SIZE];
        frame
            .read_bytes(offset % PAGE_SIZE, buffer)
            .expect("slots lie within a frame");
    }

    fn write(&self, offset: usize, data: &[u8]) {
        let frame = &self.frames[offset / PAGE_SIZE];
        frame
            .write_bytes(offset % PAGE_SIZE, data)
            .expect("slots lie within a frame");
    }

    fn load(&self, offset: usize) -> u32 {
        let mut word = [0u8; 4];
        self.read(offset, &mut word);
        u32::from_le_bytes(word)
    }

    fn store(&self, offset: usize, value: u32) {
        self.write(offset, &value.to_le_bytes());
    }

    /// Completions posted and not yet taken; a nonsensical `cq_head`
    /// counts as a full ring.
    fn outstanding(&self, state: &State) -> u32 {
        let head = self.load(kq::CQ_HEAD);
        kq::used(head, state.cq_tail, self.layout.cq_entries).unwrap_or(self.layout.cq_entries)
    }

    fn post(&self, state: &mut State, cqe: Cqe) {
        if self.outstanding(state) < self.layout.cq_entries && state.overflow.is_empty() {
            self.write(self.layout.cqe(state.cq_tail), &cqe.to_bytes());
            state.cq_tail = state.cq_tail.wrapping_add(1);
            self.store(kq::CQ_TAIL, state.cq_tail);
        } else {
            state.overflow.push_back(cqe);
        }
    }

    /// `kq_enter` for process `caller`. Returns how many submissions were
    /// taken.
    pub fn enter(
        &self,
        caller: u32,
        memory: &Mutex<Memory>,
        files: &FileTable,
        to_submit: u32,
        min_complete: u32,
        flags: u64,
    ) -> Result<u64> {
        if caller != self.owner {
            return Err(Errno::EBADF);
        }
        if flags & !ENTER_GETEVENTS != 0 {
            return Err(Errno::EINVAL);
        }
        let mut state = self.state.lock().take().ok_or(Errno::EBUSY)?;
        let result = self.run(&mut state, memory, files, to_submit, min_complete, flags);
        *self.state.lock() = Some(state);
        result
    }

    fn run(
        &self,
        state: &mut State,
        memory: &Mutex<Memory>,
        files: &FileTable,
        to_submit: u32,
        min_complete: u32,
        flags: u64,
    ) -> Result<u64> {
        let submitted = self.submit(state, memory, files, to_submit)?;
        loop {
            self.progress(state, memory, files);
            if flags & ENTER_GETEVENTS == 0 {
                break;
            }
            // Nothing in flight: nothing more can come.
            let idle = state.waiting.is_empty() && state.overflow.is_empty();
            if self.outstanding(state) >= min_complete.min(self.layout.cq_entries) || idle {
                break;
            }
            if family::interrupted() {
                return if submitted > 0 {
                    Ok(submitted)
                } else {
                    Err(Errno::EINTR)
                };
            }
            self.wait(state, files);
        }
        Ok(submitted)
    }

    /// Take up to `count` submissions.
    fn submit(
        &self,
        state: &mut State,
        memory: &Mutex<Memory>,
        files: &FileTable,
        count: u32,
    ) -> Result<u64> {
        let tail = self.load(kq::SQ_TAIL);
        let queued = kq::used(state.sq_head, tail, self.layout.entries).ok_or(Errno::EINVAL)?;
        let wanted = count.min(queued);
        let mut taken = 0;
        while taken < wanted {
            // Every operation taken must have a completion slot: those
            // posted and not taken, plus those still to come, fit.
            let in_flight = (state.waiting.len() + state.overflow.len()) as u32;
            if self.outstanding(state) + in_flight >= self.layout.cq_entries {
                break;
            }
            let mut bytes = [0u8; kq::SQE_SIZE];
            self.read(self.layout.sqe(state.sq_head), &mut bytes);
            state.sq_head = state.sq_head.wrapping_add(1);
            self.store(kq::SQ_HEAD, state.sq_head);
            taken += 1;
            let sqe = Sqe::from_bytes(&bytes);
            let op = match sqe.op() {
                Ok(op) => op,
                Err(error) => {
                    self.post(state, Cqe::new(sqe.user_data, Err(error)));
                    continue;
                }
            };
            if let Op::Timeout { timespec } = op {
                let mut bytes = [0u8; 16];
                match memory
                    .lock()
                    .read(timespec, &mut bytes)
                    .and_then(|()| kq::timespec(&bytes))
                {
                    Ok(after) => state.waiting.push(Waiting {
                        user_data: sqe.user_data,
                        op,
                        deadline: Some(time::now().saturating_add(after)),
                    }),
                    Err(error) => self.post(state, Cqe::new(sqe.user_data, Err(error))),
                }
                continue;
            }
            match io::execute(memory, files, &op, Mode::Try) {
                Some(result) => self.post(state, Cqe::new(sqe.user_data, result)),
                None => state.waiting.push(Waiting {
                    user_data: sqe.user_data,
                    op,
                    deadline: None,
                }),
            }
        }
        if taken == 0 && wanted > 0 {
            // The completion ring is full.
            return Err(Errno::EBUSY);
        }
        Ok(u64::from(taken))
    }

    /// Post what overflowed, end expired timeouts, retry what waits.
    fn progress(&self, state: &mut State, memory: &Mutex<Memory>, files: &FileTable) {
        while self.outstanding(state) < self.layout.cq_entries {
            let Some(cqe) = state.overflow.pop_front() else {
                break;
            };
            self.write(self.layout.cqe(state.cq_tail), &cqe.to_bytes());
            state.cq_tail = state.cq_tail.wrapping_add(1);
            self.store(kq::CQ_TAIL, state.cq_tail);
        }
        let now = time::now();
        let waiting = core::mem::take(&mut state.waiting);
        for entry in waiting {
            let result = match entry.deadline {
                Some(deadline) if now >= deadline => Some(Err(Errno::ETIME)),
                Some(_) => None,
                None => io::execute(memory, files, &entry.op, Mode::Try),
            };
            match result {
                Some(result) => self.post(state, Cqe::new(entry.user_data, result)),
                None => state.waiting.push(entry),
            }
        }
    }

    /// Wait until a waiting operation may go on: its file became ready, a
    /// timeout passed, or a signal came.
    fn wait(&self, state: &State, files: &FileTable) {
        let now = time::now();
        let next = state
            .waiting
            .iter()
            .filter_map(|entry| entry.deadline)
            .min();
        let watched: Vec<(Arc<dyn File>, bool)> = state
            .waiting
            .iter()
            .filter_map(|entry| match entry.op {
                Op::Read { fd, .. } => Some((files.lock().get(fd).ok()?, true)),
                Op::Write { fd, .. } => Some((files.lock().get(fd).ok()?, false)),
                _ => None,
            })
            .collect();
        let timeout = next.map(|deadline| deadline.saturating_sub(now));
        let keys: Vec<usize> = watched.iter().map(|(file, _)| file.wait_key()).collect();
        poll::wait_on(&keys, timeout, || {
            family::interrupted()
                || watched.iter().any(|(file, reading)| {
                    let ready = file.readiness();
                    if *reading {
                        ready.readable
                    } else {
                        ready.writable
                    }
                })
        });
    }
}

impl File for Kq {
    fn metadata(&self) -> Metadata {
        Metadata {
            device: 0,
            // Unique while the queue lives: where it is.
            inode: self as *const Kq as usize as u64,
            kind: FileType::Regular,
            permissions: 0o600,
            links: 1,
            uid: 0,
            gid: 0,
            size: self.layout.size() as u64,
            rdev: (0, 0),
            times: kestrel_vfs::Times::default(),
        }
    }

    fn kq(&self) -> Option<&Kq> {
        Some(self)
    }
}
