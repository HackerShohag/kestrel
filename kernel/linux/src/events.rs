// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Event files: `eventfd` (a counter), `timerfd` (a timer that counts its
//! expirations), `signalfd` (signals read as data) and `epoll` (waiting
//! on many files at once).
//!
//! All three are built on what `poll` already uses: each file's
//! `readiness`, `poll::notify` when it changes, and, for a timer, the
//! `deadline` at which it becomes ready by itself.

use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::time::Duration;

use kestrel_core::sync::SpinLock;
use kestrel_core::time;
use kestrel_vfs::{Errno, FileType, Metadata, Result, Times};

use crate::family;
use crate::file::{File, Readiness};
use crate::poll;
use crate::signal;

fn anonymous(file: *const u8) -> Metadata {
    Metadata {
        device: 0,
        inode: file as usize as u64,
        kind: FileType::Regular,
        permissions: 0o600,
        links: 1,
        uid: 0,
        gid: 0,
        size: 0,
        rdev: (0, 0),
        times: Times::default(),
    }
}

/// Wait, while `try_once` says `EAGAIN`, for a change of the file with wait
/// key `key` (or `deadline`).
fn wait_for<T>(
    key: usize,
    deadline: impl Fn() -> Option<Duration>,
    ready: impl Fn() -> bool,
    mut try_once: impl FnMut() -> Result<T>,
) -> Result<T> {
    loop {
        match try_once() {
            Err(Errno::EAGAIN) => {}
            result => return result,
        }
        if family::interrupted() {
            return Err(Errno::EINTR);
        }
        let timeout = deadline().map(|deadline| deadline.saturating_sub(time::now()));
        poll::wait_on(&[key], timeout, || ready() || family::interrupted());
    }
}

/// `eventfd`: a 64-bit counter. Reading takes it (or, as a semaphore, one
/// of it); writing adds.
pub struct EventFd {
    key: usize,
    counter: SpinLock<u64>,
    semaphore: bool,
}

const COUNTER_MAX: u64 = u64::MAX - 1;

impl EventFd {
    pub fn new(initial: u64, semaphore: bool) -> EventFd {
        EventFd {
            key: poll::new_key(),
            counter: SpinLock::new(initial),
            semaphore,
        }
    }

    fn take(&self, buffer: &mut [u8]) -> Result<usize> {
        if buffer.len() < 8 {
            return Err(Errno::EINVAL);
        }
        let mut counter = self.counter.lock();
        if *counter == 0 {
            return Err(Errno::EAGAIN);
        }
        let value = if self.semaphore { 1 } else { *counter };
        *counter -= value;
        drop(counter);
        buffer[..8].copy_from_slice(&value.to_le_bytes());
        poll::notify_on(self.key);
        Ok(8)
    }

    /// Add one, as a completion of asynchronous I/O does; at the top the
    /// count stays.
    pub fn signal(&self) {
        let mut counter = self.counter.lock();
        if *counter < COUNTER_MAX {
            *counter += 1;
        }
        drop(counter);
        poll::notify_on(self.key);
    }

    fn add(&self, data: &[u8]) -> Result<usize> {
        let value = u64::from_le_bytes(
            data.get(..8)
                .ok_or(Errno::EINVAL)?
                .try_into()
                .expect("8 bytes"),
        );
        if value == u64::MAX {
            return Err(Errno::EINVAL);
        }
        let mut counter = self.counter.lock();
        if *counter > COUNTER_MAX - value {
            return Err(Errno::EAGAIN);
        }
        *counter += value;
        drop(counter);
        poll::notify_on(self.key);
        Ok(8)
    }
}

impl File for EventFd {
    fn eventfd(&self) -> Option<&EventFd> {
        Some(self)
    }

    fn read(&self, buffer: &mut [u8]) -> Result<usize> {
        wait_for(
            self.key,
            || None,
            || *self.counter.lock() > 0,
            || self.take(buffer),
        )
    }

    fn try_read(&self, buffer: &mut [u8]) -> Result<usize> {
        self.take(buffer)
    }

    fn write(&self, data: &[u8]) -> Result<usize> {
        wait_for(
            self.key,
            || None,
            || *self.counter.lock() < COUNTER_MAX,
            || self.add(data),
        )
    }

    fn try_write(&self, data: &[u8]) -> Result<usize> {
        self.add(data)
    }

    fn wait_key(&self) -> usize {
        self.key
    }

    fn readiness(&self) -> Readiness {
        let counter = *self.counter.lock();
        Readiness {
            readable: counter > 0,
            writable: counter < COUNTER_MAX,
            hangup: false,
        }
    }

    fn metadata(&self) -> Metadata {
        anonymous(self as *const EventFd as *const u8)
    }

    fn describe(&self, _vfs: &kestrel_vfs::Vfs) -> alloc::string::String {
        alloc::string::String::from("anon_inode:[eventfd]")
    }
}

/// `signalfd`: reading takes the reader's pending signals in a mask (its
/// thread's and its process's), as `signalfd_siginfo` records. As on
/// Linux, it is the reader's signals, whoever made the file.
pub struct SignalFd {
    key: usize,
    mask: SpinLock<u64>,
}

/// One `struct signalfd_siginfo`.
const SIGNALFD_INFO: usize = 128;

impl SignalFd {
    pub fn new(mask: u64) -> SignalFd {
        SignalFd {
            key: poll::new_key(),
            mask: SpinLock::new(mask & !signal::UNBLOCKABLE),
        }
    }

    /// `signalfd` on this file again: a new mask.
    pub fn set_mask(&self, mask: u64) {
        *self.mask.lock() = mask & !signal::UNBLOCKABLE;
        poll::notify();
    }

    fn wanted(&self) -> u64 {
        *self.mask.lock()
    }

    /// Whether the calling thread has a signal for it.
    fn ready(&self) -> bool {
        family::current_thread().is_some_and(|thread| thread.pending() & self.wanted() != 0)
    }

    fn take(&self, buffer: &mut [u8]) -> Result<usize> {
        if buffer.len() < SIGNALFD_INFO {
            return Err(Errno::EINVAL);
        }
        let thread = family::current_thread().ok_or(Errno::EAGAIN)?;
        let mut done = 0;
        for record in buffer.as_chunks_mut::<SIGNALFD_INFO>().0 {
            let Some(info) = thread.take_signal_in(self.wanted()) else {
                break;
            };
            let info = match thread.process() {
                Some(process) => crate::namespace::info_seen_in(info, &process.namespaces()),
                None => info,
            };
            record.fill(0);
            record[..4].copy_from_slice(&u32::from(info.number).to_le_bytes());
            record[8..12].copy_from_slice(&info.code.to_le_bytes());
            record[12..16].copy_from_slice(&info.pid.to_le_bytes());
            record[16..20].copy_from_slice(&info.uid.to_le_bytes());
            // ssi_status for SIGCHLD, ssi_int and ssi_ptr for sigqueue.
            record[40..44].copy_from_slice(&(info.value as u32).to_le_bytes());
            record[44..48].copy_from_slice(&(info.value as u32).to_le_bytes());
            record[48..56].copy_from_slice(&info.value.to_le_bytes());
            if let Some(address) = info.address {
                record[72..80].copy_from_slice(&address.to_le_bytes());
            }
            done += SIGNALFD_INFO;
        }
        if done == 0 {
            return Err(Errno::EAGAIN);
        }
        Ok(done)
    }
}

impl File for SignalFd {
    fn read(&self, buffer: &mut [u8]) -> Result<usize> {
        wait_for(self.key, || None, || self.ready(), || self.take(buffer))
    }

    fn try_read(&self, buffer: &mut [u8]) -> Result<usize> {
        self.take(buffer)
    }

    fn wait_key(&self) -> usize {
        self.key
    }

    fn readiness(&self) -> Readiness {
        Readiness {
            readable: self.ready(),
            writable: false,
            hangup: false,
        }
    }

    fn metadata(&self) -> Metadata {
        anonymous(self as *const SignalFd as *const u8)
    }

    fn describe(&self, _vfs: &kestrel_vfs::Vfs) -> alloc::string::String {
        alloc::string::String::from("anon_inode:[signalfd]")
    }

    fn signalfd(&self) -> Option<&SignalFd> {
        Some(self)
    }
}

#[derive(Clone, Copy, Default)]
struct Timer {
    /// When it next expires (`time::now`), if armed.
    deadline: Option<Duration>,
    interval: Duration,
    /// Expirations not yet read.
    expired: u64,
}

impl Timer {
    /// Count the expirations up to `now`.
    fn catch_up(&mut self, now: Duration) {
        let Some(deadline) = self.deadline else {
            return;
        };
        if now < deadline {
            return;
        }
        if self.interval.is_zero() {
            self.expired += 1;
            self.deadline = None;
        } else {
            let periods = ((now - deadline).as_nanos() / self.interval.as_nanos()) as u64 + 1;
            self.expired += periods;
            // Saturating: an interval a program chose may be absurd.
            let step = self.interval.as_nanos().saturating_mul(u128::from(periods));
            let step = Duration::from_nanos(u64::try_from(step).unwrap_or(u64::MAX));
            self.deadline = Some(deadline.saturating_add(step));
        }
    }
}

/// `timerfd`: reading returns how often the timer expired since the last
/// read, waiting for the first.
pub struct TimerFd {
    key: usize,
    timer: SpinLock<Timer>,
    /// Absolute settings are points in the timer's clock's time; the
    /// kernel keeps them on its monotonic clock, `shift` nanoseconds
    /// behind (the realtime clock's epoch, or a time namespace's offset).
    shift: i64,
}

impl TimerFd {
    pub fn new(shift: i64) -> TimerFd {
        TimerFd {
            key: poll::new_key(),
            timer: SpinLock::new(Timer::default()),
            shift,
        }
    }

    /// `timerfd_settime`: first expiry `value` from now (or at `value`
    /// with `absolute`), then every `interval`; a zero `value` disarms.
    /// Returns the old setting, as `timerfd_gettime` would have.
    pub fn set(&self, value: Duration, interval: Duration, absolute: bool) -> (Duration, Duration) {
        let old = self.get();
        let now = time::now();
        let deadline = if value.is_zero() {
            None
        } else if absolute {
            let at = value.as_nanos() as i128 - i128::from(self.shift);
            Some(Duration::from_nanos(
                at.clamp(0, i128::from(u64::MAX)) as u64
            ))
        } else {
            Some(now.saturating_add(value))
        };
        *self.timer.lock() = Timer {
            deadline,
            interval,
            expired: 0,
        };
        poll::notify_on(self.key);
        old
    }

    /// `timerfd_gettime`: time left, and the interval.
    pub fn get(&self) -> (Duration, Duration) {
        let mut timer = self.timer.lock();
        let now = time::now();
        timer.catch_up(now);
        (
            timer
                .deadline
                .map_or(Duration::ZERO, |deadline| deadline.saturating_sub(now)),
            timer.interval,
        )
    }

    fn take(&self, buffer: &mut [u8]) -> Result<usize> {
        if buffer.len() < 8 {
            return Err(Errno::EINVAL);
        }
        let mut timer = self.timer.lock();
        timer.catch_up(time::now());
        if timer.expired == 0 {
            return Err(Errno::EAGAIN);
        }
        buffer[..8].copy_from_slice(&timer.expired.to_le_bytes());
        timer.expired = 0;
        Ok(8)
    }
}

impl File for TimerFd {
    fn read(&self, buffer: &mut [u8]) -> Result<usize> {
        wait_for(
            self.key,
            || self.deadline(),
            || self.readiness().readable,
            || self.take(buffer),
        )
    }

    fn try_read(&self, buffer: &mut [u8]) -> Result<usize> {
        self.take(buffer)
    }

    fn wait_key(&self) -> usize {
        self.key
    }

    fn readiness(&self) -> Readiness {
        let mut timer = self.timer.lock();
        timer.catch_up(time::now());
        Readiness {
            readable: timer.expired > 0,
            writable: false,
            hangup: false,
        }
    }

    fn deadline(&self) -> Option<Duration> {
        self.timer.lock().deadline
    }

    fn as_timer(&self) -> Option<&TimerFd> {
        Some(self)
    }

    fn metadata(&self) -> Metadata {
        anonymous(self as *const TimerFd as *const u8)
    }

    fn describe(&self, _vfs: &kestrel_vfs::Vfs) -> alloc::string::String {
        alloc::string::String::from("anon_inode:[timerfd]")
    }
}

pub const EPOLLIN: u32 = 0x001;
pub const EPOLLOUT: u32 = 0x004;
pub const EPOLLERR: u32 = 0x008;
pub const EPOLLHUP: u32 = 0x010;
pub const EPOLLONESHOT: u32 = 1 << 30;
pub const EPOLLET: u32 = 1 << 31;

struct Interest {
    file: Arc<dyn File>,
    events: u32,
    data: u64,
    /// `EPOLLONESHOT` reported it: quiet until `EPOLL_CTL_MOD`.
    spent: bool,
    /// What it was ready for when last looked at: with `EPOLLET` only
    /// what became ready since is reported.
    seen: u32,
}

/// `epoll`: a set of files, and what is wanted of each. Level-triggered,
/// a ready file is reported on every wait; edge-triggered (`EPOLLET`),
/// when it becomes ready for something it was not ready for when last
/// looked at. (Linux also reports new data on a file already readable;
/// with readiness only, that edge is not seen.)
pub struct Epoll {
    interests: SpinLock<BTreeMap<usize, Interest>>,
}

/// How many epoll sets may be inside one another.
const MAX_NESTING: usize = 5;

impl Epoll {
    /// The sets this one watches.
    fn inner(&self) -> Vec<Arc<dyn File>> {
        self.interests
            .lock()
            .values()
            .filter(|interest| interest.file.epoll().is_some())
            .map(|interest| interest.file.clone())
            .collect()
    }

    /// How many sets deep it goes: 1, and the deepest one inside.
    fn depth(&self) -> usize {
        1 + self
            .inner()
            .iter()
            .filter_map(|file| file.epoll().map(Epoll::depth))
            .max()
            .unwrap_or(0)
    }

    /// Whether `target` is this set or inside it.
    fn reaches(&self, target: &Epoll) -> bool {
        core::ptr::eq(self, target)
            || self
                .inner()
                .iter()
                .any(|file| file.epoll().is_some_and(|inner| inner.reaches(target)))
    }

    pub fn new() -> Epoll {
        Epoll {
            interests: SpinLock::new(BTreeMap::new()),
        }
    }

    /// `EPOLL_CTL_ADD` (1), `DEL` (2), `MOD` (3).
    pub fn control(
        &self,
        operation: u64,
        fd: usize,
        file: Arc<dyn File>,
        events: u32,
        data: u64,
    ) -> Result<()> {
        if file.epoll().is_some_and(|other| core::ptr::eq(other, self)) {
            return Err(Errno::EINVAL);
        }
        // An epoll set in another: no loop (ELOOP), and no deeper than
        // Linux nests them (EINVAL).
        if operation != 2
            && let Some(other) = file.epoll()
        {
            if other.reaches(self) {
                return Err(Errno::ELOOP);
            }
            if other.depth() + 1 > MAX_NESTING {
                return Err(Errno::EINVAL);
            }
        }
        let mut interests = self.interests.lock();
        match operation {
            1 if interests.contains_key(&fd) => Err(Errno::EEXIST),
            1 | 3 => {
                if operation == 3 && !interests.contains_key(&fd) {
                    return Err(Errno::ENOENT);
                }
                interests.insert(
                    fd,
                    Interest {
                        file,
                        events,
                        data,
                        spent: false,
                        seen: 0,
                    },
                );
                drop(interests);
                poll::notify();
                Ok(())
            }
            2 => interests.remove(&fd).map(|_| ()).ok_or(Errno::ENOENT),
            _ => Err(Errno::EINVAL),
        }
    }

    /// The files that are ready now: (events, data), at most `max`.
    fn ready(&self, max: usize) -> Vec<(u32, u64)> {
        let mut interests = self.interests.lock();
        let mut found = Vec::new();
        for interest in interests.values_mut() {
            if found.len() == max {
                break;
            }
            if interest.spent {
                continue;
            }
            let ready = interest.file.readiness();
            let mut events = 0;
            if ready.readable {
                events |= interest.events & EPOLLIN;
            }
            if ready.writable {
                events |= interest.events & EPOLLOUT;
            }
            if ready.hangup {
                events |= EPOLLHUP;
            }
            if interest.events & EPOLLET != 0 {
                let now = events;
                events &= !interest.seen;
                interest.seen = now;
            }
            if events != 0 {
                if interest.events & EPOLLONESHOT != 0 {
                    interest.spent = true;
                }
                found.push((events, interest.data));
            }
        }
        found
    }

    fn deadline(&self) -> Option<Duration> {
        let files: Vec<Arc<dyn File>> = self
            .interests
            .lock()
            .values()
            .map(|interest| interest.file.clone())
            .collect();
        files.iter().filter_map(|file| file.deadline()).min()
    }

    /// `epoll_wait`: up to `max` ready files, waiting up to `timeout` (for
    /// ever with `None`) for the first.
    pub fn wait(&self, max: usize, timeout: Option<Duration>) -> Result<Vec<(u32, u64)>> {
        let end = timeout.map(|timeout| time::now().saturating_add(timeout));
        loop {
            let found = self.ready(max);
            if !found.is_empty() {
                return Ok(found);
            }
            if family::interrupted() {
                return Err(Errno::EINTR);
            }
            let now = time::now();
            if end.is_some_and(|end| now >= end) {
                return Ok(Vec::new());
            }
            let wake = [end, self.deadline()].into_iter().flatten().min();
            let ready = || {
                family::interrupted() || {
                    let interests = self.interests.lock();
                    interests.values().any(|interest| {
                        let ready = interest.file.readiness();
                        !interest.spent
                            && ((ready.readable && interest.events & EPOLLIN != 0)
                                || (ready.writable && interest.events & EPOLLOUT != 0)
                                || ready.hangup)
                    })
                }
            };
            // Woken by the interests' changes; adding or removing one
            // (`epoll_ctl`) announces to everyone.
            let keys: Vec<usize> = self
                .interests
                .lock()
                .values()
                .map(|interest| interest.file.wait_key())
                .collect();
            poll::wait_on(&keys, wake.map(|wake| wake.saturating_sub(now)), ready);
        }
    }
}

impl Default for Epoll {
    fn default() -> Epoll {
        Epoll::new()
    }
}

impl File for Epoll {
    fn readiness(&self) -> Readiness {
        let interests = self.interests.lock();
        let readable = interests.values().any(|interest| {
            let ready = interest.file.readiness();
            !interest.spent
                && ((ready.readable && interest.events & EPOLLIN != 0)
                    || (ready.writable && interest.events & EPOLLOUT != 0))
        });
        Readiness {
            readable,
            writable: false,
            hangup: false,
        }
    }

    fn deadline(&self) -> Option<Duration> {
        Epoll::deadline(self)
    }

    fn metadata(&self) -> Metadata {
        anonymous(self as *const Epoll as *const u8)
    }

    fn epoll(&self) -> Option<&Epoll> {
        Some(self)
    }

    fn describe(&self, _vfs: &kestrel_vfs::Vfs) -> alloc::string::String {
        alloc::string::String::from("anon_inode:[eventpoll]")
    }
}
