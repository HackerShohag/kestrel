// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Unix domain stream sockets: `socketpair`, and `bind`, `listen`,
//! `accept`, `connect` on a path in the file system or on an abstract
//! name (one that starts with a NUL byte).
//!
//! A connection is two channels, one each way. A channel is a pipe: its
//! reader sees the end once its writer is gone, its writer gets `EPIPE`
//! once its reader is. Binding makes a socket node at the path, as on
//! Linux; connecting finds the listener by the node's identity.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use kestrel_core::sync::SpinLock;
use kestrel_vfs::{Credentials, Errno, FileType, Location, Metadata, Result, Times, Vfs};

use crate::family;
use crate::file::{File, Readiness};
use crate::poll;
use crate::signal::SIGPIPE;

const CAPACITY: usize = 64 * 1024;

/// Bytes one way.
struct Channel {
    data: SpinLock<VecDeque<u8>>,
    reader_gone: AtomicBool,
    writer_gone: AtomicBool,
}

impl Channel {
    fn new() -> Arc<Channel> {
        Arc::new(Channel {
            data: SpinLock::new(VecDeque::new()),
            reader_gone: AtomicBool::new(false),
            writer_gone: AtomicBool::new(false),
        })
    }

    fn take(&self, buffer: &mut [u8]) -> Result<usize> {
        let mut data = self.data.lock();
        if data.is_empty() {
            // The writer is gone, or the reader shut its side: the end.
            return if self.writer_gone.load(Ordering::Acquire)
                || self.reader_gone.load(Ordering::Acquire)
            {
                Ok(0)
            } else {
                Err(Errno::EAGAIN)
            };
        }
        let len = buffer.len().min(data.len());
        for (slot, byte) in buffer.iter_mut().zip(data.drain(..len)) {
            *slot = byte;
        }
        drop(data);
        poll::notify();
        Ok(len)
    }

    fn put(&self, bytes: &[u8]) -> Result<usize> {
        // The reader went, or this side shut its writing.
        if self.reader_gone.load(Ordering::Acquire) || self.writer_gone.load(Ordering::Acquire) {
            return Err(Errno::EPIPE);
        }
        let mut data = self.data.lock();
        let room = CAPACITY - data.len();
        if room == 0 {
            return Err(Errno::EAGAIN);
        }
        let len = room.min(bytes.len());
        data.extend(&bytes[..len]);
        drop(data);
        poll::notify();
        Ok(len)
    }

    fn readable(&self) -> bool {
        !self.data.lock().is_empty()
            || self.writer_gone.load(Ordering::Acquire)
            || self.reader_gone.load(Ordering::Acquire)
    }

    fn writable(&self) -> bool {
        self.data.lock().len() < CAPACITY || self.reader_gone.load(Ordering::Acquire)
    }
}

/// One end of a connection.
struct Stream {
    inbound: Arc<Channel>,
    outbound: Arc<Channel>,
    /// The address of the other end, for `getpeername`.
    peer: Vec<u8>,
    /// Who the other end was when the connection was made
    /// (`SO_PEERCRED`): pid, user and group.
    peer_credentials: Ucred,
}

/// A process's pid, effective user and group, as `struct ucred` has them.
pub type Ucred = (u32, u32, u32);

/// The calling process's, for `SO_PEERCRED`.
fn own_credentials() -> Ucred {
    family::current().map_or((0, 0, 0), |process| {
        let ids = process.ids();
        (process.pid, ids.euid, ids.egid)
    })
}

impl Stream {
    /// Two connected ends: the first named `first`, made by `first_is`,
    /// the second likewise.
    fn pair(
        (first, first_is): (Vec<u8>, Ucred),
        (second, second_is): (Vec<u8>, Ucred),
    ) -> (Stream, Stream) {
        let (a_to_b, b_to_a) = (Channel::new(), Channel::new());
        (
            Stream {
                inbound: b_to_a.clone(),
                outbound: a_to_b.clone(),
                peer: second,
                peer_credentials: second_is,
            },
            Stream {
                inbound: a_to_b,
                outbound: b_to_a,
                peer: first,
                peer_credentials: first_is,
            },
        )
    }

    fn shut_writing(&self) {
        self.outbound.writer_gone.store(true, Ordering::Release);
        poll::notify();
    }

    /// `SHUT_RD`: reads find the end once what came is read, and the
    /// other end's writes fail (`EPIPE`), as on Linux.
    fn shut_reading(&self) {
        self.inbound.reader_gone.store(true, Ordering::Release);
        poll::notify();
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.inbound.reader_gone.store(true, Ordering::Release);
        self.outbound.writer_gone.store(true, Ordering::Release);
        poll::notify();
    }
}

struct Listener {
    backlog: usize,
    queue: SpinLock<VecDeque<Stream>>,
    name: Vec<u8>,
    /// Who listens, as connections see it.
    credentials: Ucred,
}

/// Where listeners are: by the (device, inode) of their socket node, or by
/// abstract name.
static BOUND: SpinLock<BTreeMap<(u64, u64), Weak<Listener>>> = SpinLock::new(BTreeMap::new());
static ABSTRACT: SpinLock<BTreeMap<Vec<u8>, Weak<Listener>>> = SpinLock::new(BTreeMap::new());

enum State {
    Fresh {
        name: Option<Vec<u8>>,
        node: Option<(u64, u64)>,
    },
    Listening {
        listener: Arc<Listener>,
        node: Option<(u64, u64)>,
    },
    Connected(Stream),
}

/// A Unix domain stream socket.
pub struct UnixSocket {
    state: SpinLock<State>,
}

/// A socket's address: a path, or `\0` and an abstract name.
pub type Name = Vec<u8>;

fn wait<T>(block: bool, ready: impl Fn() -> bool, mut op: impl FnMut() -> Result<T>) -> Result<T> {
    loop {
        match op() {
            Err(Errno::EAGAIN) if block => {}
            result => return result,
        }
        if family::interrupted() {
            return Err(Errno::EINTR);
        }
        poll::wait_for_change(None, || ready() || family::interrupted());
    }
}

impl UnixSocket {
    pub fn new() -> UnixSocket {
        UnixSocket {
            state: SpinLock::new(State::Fresh {
                name: None,
                node: None,
            }),
        }
    }

    /// `socketpair`: two sockets connected to each other.
    pub fn pair() -> (UnixSocket, UnixSocket) {
        let me = own_credentials();
        let (a, b) = Stream::pair((Vec::new(), me), (Vec::new(), me));
        (
            UnixSocket {
                state: SpinLock::new(State::Connected(a)),
            },
            UnixSocket {
                state: SpinLock::new(State::Connected(b)),
            },
        )
    }

    /// `bind`: a path gets a socket node; an abstract name is taken.
    pub fn bind(
        &self,
        vfs: &Vfs,
        creds: &Credentials,
        cwd: &Arc<Location>,
        name: Name,
        permissions: u16,
    ) -> Result<()> {
        let mut state = self.state.lock();
        let State::Fresh { name: None, .. } = &*state else {
            return Err(Errno::EINVAL);
        };
        if name.first() == Some(&0) {
            if ABSTRACT
                .lock()
                .get(&name)
                .is_some_and(|listener| listener.strong_count() > 0)
            {
                return Err(Errno::EADDRINUSE);
            }
            *state = State::Fresh {
                name: Some(name),
                node: None,
            };
            return Ok(());
        }
        let path = core::str::from_utf8(&name).map_err(|_| Errno::EINVAL)?;
        vfs.make_node_as(creds, cwd, path, FileType::Socket, permissions, (0, 0))
            .map_err(|error| {
                if error == Errno::EEXIST {
                    Errno::EADDRINUSE
                } else {
                    error
                }
            })?;
        let metadata = vfs.stat_as(creds, cwd, path, true)?;
        *state = State::Fresh {
            name: Some(name),
            node: Some((metadata.device, metadata.inode)),
        };
        Ok(())
    }

    pub fn listen(&self, backlog: usize) -> Result<()> {
        let mut state = self.state.lock();
        let (name, node) = match &*state {
            State::Fresh {
                name: Some(name),
                node,
            } => (name.clone(), *node),
            State::Listening { .. } => return Ok(()),
            _ => return Err(Errno::EINVAL),
        };
        let listener = Arc::new(Listener {
            backlog: backlog.clamp(1, 4096),
            queue: SpinLock::new(VecDeque::new()),
            name: name.clone(),
            credentials: own_credentials(),
        });
        match node {
            Some(node) => {
                BOUND.lock().insert(node, Arc::downgrade(&listener));
            }
            None => {
                ABSTRACT.lock().insert(name, Arc::downgrade(&listener));
            }
        }
        *state = State::Listening { listener, node };
        Ok(())
    }

    fn listener(&self) -> Result<Arc<Listener>> {
        match &*self.state.lock() {
            State::Listening { listener, .. } => Ok(listener.clone()),
            _ => Err(Errno::EINVAL),
        }
    }

    /// `accept`: a connection that came, as a new socket.
    pub fn accept(&self, nonblocking: bool) -> Result<UnixSocket> {
        let listener = self.listener()?;
        let stream = wait(
            !nonblocking,
            || !listener.queue.lock().is_empty(),
            || listener.queue.lock().pop_front().ok_or(Errno::EAGAIN),
        )?;
        Ok(UnixSocket {
            state: SpinLock::new(State::Connected(stream)),
        })
    }

    /// `connect` to the socket named `name`. On Unix sockets a
    /// connection is made at once, or refused.
    /// Connecting takes write permission on the socket's node, as on
    /// Linux.
    pub fn connect(
        &self,
        vfs: &Vfs,
        creds: &Credentials,
        cwd: &Arc<Location>,
        name: Name,
    ) -> Result<()> {
        let listener = if name.first() == Some(&0) {
            ABSTRACT.lock().get(&name).and_then(Weak::upgrade)
        } else {
            let path = core::str::from_utf8(&name).map_err(|_| Errno::EINVAL)?;
            let metadata = vfs.stat_as(creds, cwd, path, true)?;
            if metadata.kind != FileType::Socket {
                return Err(Errno::ECONNREFUSED);
            }
            creds.check(&metadata, kestrel_vfs::permission::WRITE)?;
            BOUND
                .lock()
                .get(&(metadata.device, metadata.inode))
                .and_then(Weak::upgrade)
        };
        let listener = listener.ok_or(Errno::ECONNREFUSED)?;
        let mut state = self.state.lock();
        if matches!(*state, State::Connected(_)) {
            return Err(Errno::EISCONN);
        }
        let own = match &*state {
            State::Fresh {
                name: Some(name), ..
            } => name.clone(),
            _ => Vec::new(),
        };
        let mut queue = listener.queue.lock();
        if queue.len() >= listener.backlog {
            return Err(Errno::EAGAIN);
        }
        let (mine, theirs) = Stream::pair(
            (own, own_credentials()),
            (listener.name.clone(), listener.credentials),
        );
        queue.push_back(theirs);
        drop(queue);
        *state = State::Connected(mine);
        drop(state);
        poll::notify();
        Ok(())
    }

    /// Who the other end of the connection is (`SO_PEERCRED`).
    pub fn peer_credentials(&self) -> Option<Ucred> {
        match &*self.state.lock() {
            State::Connected(stream) => Some(stream.peer_credentials),
            _ => None,
        }
    }

    /// The socket's own name, and the peer's.
    pub fn names(&self) -> (Name, Option<Name>) {
        match &*self.state.lock() {
            State::Fresh { name, .. } => (name.clone().unwrap_or_default(), None),
            State::Listening { listener, .. } => (listener.name.clone(), None),
            State::Connected(stream) => (Vec::new(), Some(stream.peer.clone())),
        }
    }

    fn with_stream<T>(&self, op: impl FnOnce(&Stream) -> Result<T>) -> Result<T> {
        match &*self.state.lock() {
            State::Connected(stream) => op(stream),
            _ => Err(Errno::ENOTCONN),
        }
    }

    /// `shutdown`: `how` is `SHUT_RD` (0), `SHUT_WR` (1) or `SHUT_RDWR`
    /// (2).
    pub fn shutdown(&self, how: u64) -> Result<()> {
        self.with_stream(|stream| {
            if how != 0 {
                stream.shut_writing();
            }
            if how != 1 {
                stream.shut_reading();
            }
            Ok(())
        })
    }

    /// Send all of `data` (some of it, without waiting); `EPIPE` raises
    /// `SIGPIPE` unless `quiet`.
    pub fn send(&self, data: &[u8], nonblocking: bool, quiet: bool) -> Result<usize> {
        let mut sent = 0;
        let result = loop {
            let step = wait(
                !nonblocking,
                || {
                    self.with_stream(|stream| Ok(stream.outbound.writable()))
                        .unwrap_or(true)
                },
                || self.with_stream(|stream| stream.outbound.put(&data[sent..])),
            );
            match step {
                Ok(len) => {
                    sent += len;
                    if sent == data.len() || nonblocking {
                        break Ok(sent);
                    }
                }
                Err(_) if sent > 0 => break Ok(sent),
                Err(error) => break Err(error),
            }
        };
        if result == Err(Errno::EPIPE)
            && !quiet
            && let Some(me) = family::current()
        {
            me.send(SIGPIPE);
        }
        result
    }

    pub fn recv(&self, buffer: &mut [u8], nonblocking: bool) -> Result<usize> {
        wait(
            !nonblocking,
            || {
                self.with_stream(|stream| Ok(stream.inbound.readable()))
                    .unwrap_or(true)
            },
            || self.with_stream(|stream| stream.inbound.take(buffer)),
        )
    }
}

impl Default for UnixSocket {
    fn default() -> UnixSocket {
        UnixSocket::new()
    }
}

impl Drop for UnixSocket {
    fn drop(&mut self) {
        if let State::Listening { listener, node } = &*self.state.lock() {
            match node {
                Some(node) => {
                    BOUND.lock().remove(node);
                }
                None => {
                    ABSTRACT.lock().remove(&listener.name);
                }
            }
        }
    }
}

impl File for UnixSocket {
    fn read(&self, buffer: &mut [u8]) -> Result<usize> {
        self.recv(buffer, false)
    }

    fn try_read(&self, buffer: &mut [u8]) -> Result<usize> {
        self.recv(buffer, true)
    }

    fn write(&self, data: &[u8]) -> Result<usize> {
        self.send(data, false, false)
    }

    fn try_write(&self, data: &[u8]) -> Result<usize> {
        self.send(data, true, false)
    }

    fn readiness(&self) -> Readiness {
        match &*self.state.lock() {
            State::Connected(stream) => Readiness {
                readable: stream.inbound.readable(),
                writable: stream.outbound.writable(),
                hangup: stream.inbound.writer_gone.load(Ordering::Acquire)
                    && stream.outbound.reader_gone.load(Ordering::Acquire),
            },
            State::Listening { listener, .. } => Readiness {
                readable: !listener.queue.lock().is_empty(),
                ..Readiness::default()
            },
            State::Fresh { .. } => Readiness::default(),
        }
    }

    fn metadata(&self) -> Metadata {
        Metadata {
            device: 0,
            inode: self as *const UnixSocket as usize as u64,
            kind: FileType::Socket,
            permissions: 0o777,
            links: 1,
            uid: 0,
            gid: 0,
            size: 0,
            rdev: (0, 0),
            times: Times::default(),
        }
    }

    fn unix(&self) -> Option<&UnixSocket> {
        Some(self)
    }
}
