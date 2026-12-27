// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! POSIX message queues: `mq_open`, `mq_unlink`, `mq_timedsend`,
//! `mq_timedreceive`, `mq_notify` and `mq_getsetattr`.
//!
//! A queue has a name, an owner and mode, a size (how many messages, how
//! long each may be) and its messages, highest priority first and in the
//! order sent within one priority. It lives while it has a name or an
//! open descriptor. A descriptor is a file: readable while a message
//! waits, writable while there is room, for `poll` and `epoll`; reading
//! it gives Linux's `QSIZE:` line. A process may ask to be told by a
//! signal when a message comes to an empty queue nobody waits on.
//!
//! The limits are `/proc/sys/fs/mqueue`'s: `queues_max` queues,
//! `msg_max` messages and `msgsize_max` bytes each for those who are not
//! root.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};
use core::time::Duration;

use kestrel_core::sync::SpinLock;
use kestrel_sync::WaitQueue;
use kestrel_vfs::{Errno, FileType, Metadata, Result, Times};

use crate::credentials::Ids;
use crate::family;
use crate::file::{File, Readiness};
use crate::poll;
use crate::signal::SigInfo;

/// The longest name, and the most a queue may hold even for root.
const NAME_MAX: usize = 255;
const HARD_MSGMAX: u64 = 65_536;
const HARD_MSGSIZEMAX: u64 = 16 << 20;
/// Priorities are below this.
pub const PRIO_MAX: u32 = 32_768;
/// `si_code` of a message queue's notification.
const SI_MESGQ: i32 = -3;

/// The size a queue is made with: how many messages, how long each.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Attributes {
    pub max_messages: u64,
    pub message_size: u64,
}

impl Default for Attributes {
    /// Linux's defaults (`msg_default`, `msgsize_default`).
    fn default() -> Attributes {
        Attributes {
            max_messages: 10,
            message_size: 8192,
        }
    }
}

/// Who is told of a message, and how: a process, and a signal with a
/// value, or nothing (`SIGEV_NONE`).
#[derive(Clone, Copy, Debug)]
pub struct Notification {
    pub pid: u32,
    pub signal: Option<(u8, u64)>,
}

pub struct Queue {
    attributes: Attributes,
    uid: u32,
    gid: u32,
    mode: u16,
    /// Highest priority first; within one, the oldest first.
    messages: SpinLock<Vec<(u32, Vec<u8>)>>,
    notification: SpinLock<Option<Notification>>,
    /// Receivers waiting now: a notification is only for a queue nobody
    /// waits on.
    receivers: SpinLock<usize>,
    changed: WaitQueue,
}

fn limit(name: &str, default: u64) -> u64 {
    crate::procfs::sys_number("fs/mqueue", name).unwrap_or(default)
}

/// The name a program gave, as Linux takes it: what is after the C
/// library's leading `/`, with no `/` of its own.
fn check_name(name: &str) -> Result<()> {
    if name.len() > NAME_MAX {
        return Err(Errno::ENAMETOOLONG);
    }
    if name.is_empty() {
        return Err(Errno::ENOENT);
    }
    if name.contains('/') {
        return Err(Errno::EACCES);
    }
    Ok(())
}

/// Whether `ids` may have `want` (read 4, write 2) of a queue.
fn allowed(queue: &Queue, ids: &Ids, want: u16) -> bool {
    if ids.fsuid == 0 {
        return true;
    }
    let bits = if ids.fsuid == queue.uid {
        queue.mode >> 6
    } else if ids.fsgid == queue.gid || ids.groups.contains(&queue.gid) {
        queue.mode >> 3
    } else {
        queue.mode
    };
    bits & want == want
}

/// `mq_open`: the queue named `name`, made with `attributes` (or the
/// defaults) if `create` and it is not there, refused if `exclusive` and
/// it is. `read`, `write`: how it is opened. Says whether it was made.
#[allow(clippy::too_many_arguments)]
pub fn open(
    space: &crate::ipc::Space,
    name: &str,
    create: bool,
    exclusive: bool,
    mode: u16,
    attributes: Option<Attributes>,
    read: bool,
    write: bool,
    ids: &Ids,
) -> Result<(MessageQueue, bool)> {
    check_name(name)?;
    let mut made = false;
    let mut queues = space.message_queues.lock();
    let queue = match queues.get(name) {
        Some(_) if create && exclusive => return Err(Errno::EEXIST),
        Some(queue) => {
            let want = (u16::from(read) * 4) | (u16::from(write) * 2);
            if !allowed(queue, ids, want) {
                return Err(Errno::EACCES);
            }
            queue.clone()
        }
        None if !create => return Err(Errno::ENOENT),
        None => {
            let privileged = ids.euid == 0;
            let attributes = attributes.unwrap_or_default();
            let (max_messages, message_size) = if privileged {
                (HARD_MSGMAX, HARD_MSGSIZEMAX)
            } else {
                (limit("msg_max", 10), limit("msgsize_max", 8192))
            };
            if attributes.max_messages == 0
                || attributes.message_size == 0
                || attributes.max_messages > max_messages
                || attributes.message_size > message_size
            {
                return Err(Errno::EINVAL);
            }
            if !privileged && queues.len() as u64 >= limit("queues_max", 256) {
                return Err(Errno::ENOSPC);
            }
            let queue = Arc::new(Queue {
                attributes,
                uid: ids.fsuid,
                gid: ids.fsgid,
                mode: mode & 0o777,
                messages: SpinLock::new(Vec::new()),
                notification: SpinLock::new(None),
                receivers: SpinLock::new(0),
                changed: WaitQueue::new(),
            });
            queues.insert(String::from(name), queue.clone());
            made = true;
            queue
        }
    };
    let queue = MessageQueue {
        queue,
        read,
        write,
        nonblocking: AtomicBool::new(false),
    };
    Ok((queue, made))
}

/// A queue `open` just made goes again: its descriptor could not be
/// had.
pub fn unmake(space: &crate::ipc::Space, name: &str) {
    space.message_queues.lock().remove(name);
}

/// `mq_unlink`: the name goes; the queue lives on while it is open.
pub fn unlink(space: &crate::ipc::Space, name: &str, ids: &Ids) -> Result<()> {
    check_name(name)?;
    let mut queues = space.message_queues.lock();
    let queue = queues.get(name).ok_or(Errno::ENOENT)?;
    // As for a file in a world-writable directory owned by root: the
    // owner (or root) may take the name away.
    if ids.euid != 0 && ids.euid != queue.uid {
        return Err(Errno::EACCES);
    }
    queues.remove(name);
    Ok(())
}

/// An open message queue: a descriptor's file.
pub struct MessageQueue {
    queue: Arc<Queue>,
    read: bool,
    write: bool,
    /// `O_NONBLOCK`, as `mq_getsetattr` sees and changes it.
    pub nonblocking: AtomicBool,
}

/// Wait on `queue` until `ready` holds, a signal comes (`EINTR`) or the
/// wall clock passes `deadline` (`ETIMEDOUT`).
fn wait(queue: &Queue, deadline: Option<Duration>, ready: impl Fn() -> bool) -> Result<()> {
    loop {
        if ready() {
            return Ok(());
        }
        if family::interrupted() {
            return Err(Errno::EINTR);
        }
        let check = || (ready() || family::interrupted()).then_some(());
        match deadline {
            None => queue.changed.wait_until(check),
            Some(deadline) => {
                let left = deadline.saturating_sub(crate::process::wall_clock());
                if left.is_zero() {
                    return Err(Errno::ETIMEDOUT);
                }
                let _ = queue.changed.wait_until_timeout(left, check);
            }
        }
    }
}

impl MessageQueue {
    /// `mq_timedsend`: put `message` in with `priority`, waiting for room
    /// until `deadline` (the wall clock) unless non-blocking.
    pub fn send(
        &self,
        message: &[u8],
        priority: u32,
        deadline: impl FnOnce() -> Result<Option<Duration>>,
        sender: (u32, u32),
    ) -> Result<()> {
        let queue = &self.queue;
        if !self.write {
            return Err(Errno::EBADF);
        }
        if message.len() as u64 > queue.attributes.message_size {
            return Err(Errno::EMSGSIZE);
        }
        if priority >= PRIO_MAX {
            return Err(Errno::EINVAL);
        }
        let room = || (queue.messages.lock().len() as u64) < queue.attributes.max_messages;
        if !room() {
            if self.nonblocking.load(Ordering::Relaxed) {
                return Err(Errno::EAGAIN);
            }
            // The timeout is looked at only when there is a wait.
            wait(queue, deadline()?, room)?;
        }
        let was_empty = {
            let mut messages = queue.messages.lock();
            let was_empty = messages.is_empty();
            let at = messages
                .iter()
                .position(|(other, _)| *other < priority)
                .unwrap_or(messages.len());
            messages.insert(at, (priority, Vec::from(message)));
            was_empty
        };
        // To an empty queue nobody waits on: the one who asked is told,
        // once.
        if was_empty && *queue.receivers.lock() == 0 {
            let notification = queue.notification.lock().take();
            if let Some(Notification {
                pid,
                signal: Some((number, value)),
            }) = notification
                && let Some(process) = family::find(pid)
            {
                process.send_info(SigInfo {
                    value,
                    ..SigInfo::from_process(number, SI_MESGQ, sender.0, sender.1)
                });
            }
        }
        queue.changed.wake_all();
        poll::notify();
        Ok(())
    }

    /// `mq_timedreceive`: the first message, into `buffer`, with its
    /// priority, waiting until `deadline` unless non-blocking.
    pub fn receive(
        &self,
        buffer: &mut [u8],
        deadline: impl FnOnce() -> Result<Option<Duration>>,
    ) -> Result<(usize, u32)> {
        let queue = &self.queue;
        if !self.read {
            return Err(Errno::EBADF);
        }
        if (buffer.len() as u64) < queue.attributes.message_size {
            return Err(Errno::EMSGSIZE);
        }
        let some = || !queue.messages.lock().is_empty();
        if !some() {
            if self.nonblocking.load(Ordering::Relaxed) {
                return Err(Errno::EAGAIN);
            }
            let deadline = deadline()?;
            *queue.receivers.lock() += 1;
            let waited = wait(queue, deadline, some);
            *queue.receivers.lock() -= 1;
            waited?;
        }
        let (priority, message) = {
            let mut messages = queue.messages.lock();
            if messages.is_empty() {
                return Err(Errno::EAGAIN);
            }
            messages.remove(0)
        };
        buffer[..message.len()].copy_from_slice(&message);
        queue.changed.wake_all();
        poll::notify();
        Ok((message.len(), priority))
    }

    /// `mq_notify`: `pid` asks to be told (`Some`), or no longer
    /// (`None`). Another process's request is `EBUSY`.
    pub fn notify(&self, pid: u32, notification: Option<Notification>) -> Result<()> {
        let mut current = self.queue.notification.lock();
        match (notification, *current) {
            (Some(_), Some(other)) if other.pid != pid => Err(Errno::EBUSY),
            (Some(new), _) => {
                *current = Some(new);
                Ok(())
            }
            (None, Some(other)) if other.pid == pid => {
                *current = None;
                Ok(())
            }
            (None, _) => Ok(()),
        }
    }

    /// `struct mq_attr`'s numbers: flags, maximum messages, message size,
    /// messages in it.
    pub fn attributes(&self) -> [i64; 4] {
        let flags = if self.nonblocking.load(Ordering::Relaxed) {
            crate::abi::O_NONBLOCK as i64
        } else {
            0
        };
        [
            flags,
            self.queue.attributes.max_messages as i64,
            self.queue.attributes.message_size as i64,
            self.queue.messages.lock().len() as i64,
        ]
    }
}

impl File for MessageQueue {
    /// Where the queue is. Its changes are announced to everybody.
    fn wait_key(&self) -> usize {
        Arc::as_ptr(&self.queue) as usize
    }

    /// Linux's line about the queue: bytes in it and who is told.
    fn read(&self, buffer: &mut [u8]) -> Result<usize> {
        let bytes: usize = self
            .queue
            .messages
            .lock()
            .iter()
            .map(|(_, message)| message.len())
            .sum();
        let notification = *self.queue.notification.lock();
        let (how, number, pid) = match notification {
            None => (0, 0, 0),
            Some(Notification { pid, signal: None }) => (1, 0, pid),
            Some(Notification {
                pid,
                signal: Some((number, _)),
            }) => (0, number, pid),
        };
        let line = alloc::format!(
            "QSIZE:{bytes:<10} NOTIFY:{how:<5} SIGNO:{number:<5} NOTIFY_PID:{pid:<6}\n"
        );
        let len = line.len().min(buffer.len());
        buffer[..len].copy_from_slice(&line.as_bytes()[..len]);
        Ok(len)
    }

    fn readiness(&self) -> Readiness {
        let count = self.queue.messages.lock().len() as u64;
        Readiness {
            readable: self.read && count > 0,
            writable: self.write && count < self.queue.attributes.max_messages,
            hangup: false,
        }
    }

    fn metadata(&self) -> Metadata {
        Metadata {
            device: 0,
            inode: Arc::as_ptr(&self.queue) as usize as u64,
            kind: FileType::Regular,
            permissions: self.queue.mode,
            links: 1,
            uid: self.queue.uid,
            gid: self.queue.gid,
            size: 0,
            rdev: (0, 0),
            times: Times::default(),
        }
    }

    fn access_mode(&self) -> u64 {
        match (self.read, self.write) {
            (true, false) => 0,
            (false, true) => 1,
            _ => 2,
        }
    }

    fn describe(&self, _vfs: &kestrel_vfs::Vfs) -> String {
        String::from("/dev/mqueue")
    }

    fn message_queue(&self) -> Option<&MessageQueue> {
        Some(self)
    }
}
