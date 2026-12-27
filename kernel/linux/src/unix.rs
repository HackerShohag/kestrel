// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Unix domain sockets: streams, sequenced packets and datagrams;
//! `socketpair`, and `bind`, `listen`, `accept`, `connect` on a path in
//! the file system or on an abstract name (one that starts with a NUL
//! byte).
//!
//! A connection is two channels, one each way. A channel is a pipe: its
//! reader sees the end once its writer is gone, its writer gets `EPIPE`
//! once its reader is. A packet channel also keeps where each message
//! ends. Binding makes a socket node at the path, as on Linux; connecting
//! finds the listener by the node's identity.
//!
//! A datagram socket has a mailbox instead, which any datagram socket can
//! send to by name; connecting one only sets where its sends go by
//! default.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use kestrel_core::sync::{Mutex, SpinLock};
use kestrel_vfs::{Credentials, Errno, FileType, Location, Metadata, Result, Times, Vfs};

use crate::family;
use crate::file::{File, Readiness};
use crate::poll;
use crate::signal::SIGPIPE;

const CAPACITY: usize = 64 * 1024;

/// The largest datagram, Linux's default send buffer less its overhead.
const LARGEST_DATAGRAM: usize = 212_992 - 32;

/// How many datagrams, and how many bytes, a mailbox holds.
const MAILBOX_COUNT: usize = 256;
const MAILBOX_BYTES: usize = 212_992;

/// What `socket` asks for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Style {
    Stream,
    /// `SOCK_SEQPACKET`: a connection that keeps message boundaries.
    Packet,
    Datagram,
}

/// Open files passed with a message (`SCM_RIGHTS`).
pub type Rights = Vec<Arc<dyn File>>;

/// What a read got: bytes copied, the message's length, the sender's
/// name, the files passed.
pub type Received = (usize, usize, Name, Option<Rights>);

/// The bytes in a channel, for a packet channel the length of each
/// message in them, and the files passed with them.
struct Queued {
    bytes: VecDeque<u8>,
    messages: Option<VecDeque<usize>>,
    /// Where in the stream the first byte of `bytes` is.
    start: u64,
    /// Files passed, by where in the stream the message they came with
    /// starts. A read never goes past the start of such a message, so
    /// they reach the reader with the bytes they were sent with.
    rights: VecDeque<(u64, Rights)>,
}

/// Bytes one way.
struct Channel {
    data: SpinLock<Queued>,
    /// The wait key of the connection: both its channels have it.
    key: usize,
    reader_gone: AtomicBool,
    writer_gone: AtomicBool,
}

impl Channel {
    fn new(packets: bool, key: usize) -> Arc<Channel> {
        Arc::new(Channel {
            key,
            data: SpinLock::new(Queued {
                bytes: VecDeque::new(),
                messages: packets.then(VecDeque::new),
                start: 0,
                rights: VecDeque::new(),
            }),
            reader_gone: AtomicBool::new(false),
            writer_gone: AtomicBool::new(false),
        })
    }

    /// Read what came: for a packet channel one message, the part that
    /// does not fit dropped. Also how long that message was, and the files
    /// passed with it.
    fn take(&self, buffer: &mut [u8]) -> Result<(usize, usize, Option<Rights>)> {
        let mut queued = self.data.lock();
        let Queued {
            bytes,
            messages,
            start,
            rights,
        } = &mut *queued;
        let passed = rights
            .front()
            .filter(|(at, _)| at == start)
            .is_some()
            .then(|| rights.pop_front().map(|(_, files)| files))
            .flatten();
        // Up to the next message that brings files.
        let until = rights
            .front()
            .map_or(usize::MAX, |(at, _)| (at - *start) as usize);
        let waiting = match messages {
            Some(messages) => messages.front().copied(),
            None => (!bytes.is_empty()).then_some(bytes.len().min(until)),
        };
        let Some(waiting) = waiting else {
            // The writer is gone, or the reader shut its side: the end.
            return if self.writer_gone.load(Ordering::Acquire)
                || self.reader_gone.load(Ordering::Acquire)
            {
                Ok((0, 0, None))
            } else {
                Err(Errno::EAGAIN)
            };
        };
        let len = buffer.len().min(waiting);
        for (slot, byte) in buffer.iter_mut().zip(bytes.drain(..len)) {
            *slot = byte;
        }
        let mut taken = len;
        if let Some(messages) = messages {
            bytes.drain(..waiting - len);
            messages.pop_front();
            taken = waiting;
        }
        *start += taken as u64;
        drop(queued);
        poll::notify_on(self.key);
        Ok((len, waiting, passed))
    }

    /// Queue `bytes` (some of them, for a stream), with the files in
    /// `rights`, which are taken if anything is queued.
    fn put(&self, bytes: &[u8], rights: &mut Option<Rights>) -> Result<usize> {
        // The reader went, or this side shut its writing.
        if self.reader_gone.load(Ordering::Acquire) || self.writer_gone.load(Ordering::Acquire) {
            return Err(Errno::EPIPE);
        }
        let mut queued = self.data.lock();
        let room = CAPACITY - queued.bytes.len();
        let len = match &mut queued.messages {
            // A message goes whole or waits.
            Some(_) if bytes.len() > CAPACITY => return Err(Errno::EMSGSIZE),
            Some(_) if bytes.len() > room => return Err(Errno::EAGAIN),
            Some(messages) => {
                messages.push_back(bytes.len());
                bytes.len()
            }
            None if room == 0 => return Err(Errno::EAGAIN),
            None => room.min(bytes.len()),
        };
        if let Some(files) = rights.take() {
            let at = queued.start + queued.bytes.len() as u64;
            queued.rights.push_back((at, files));
        }
        queued.bytes.extend(&bytes[..len]);
        drop(queued);
        poll::notify_on(self.key);
        Ok(len)
    }

    fn readable(&self) -> bool {
        let queued = self.data.lock();
        let waiting = match &queued.messages {
            Some(messages) => !messages.is_empty(),
            None => !queued.bytes.is_empty(),
        };
        drop(queued);
        waiting
            || self.writer_gone.load(Ordering::Acquire)
            || self.reader_gone.load(Ordering::Acquire)
    }

    /// Whether `len` more bytes can go in now (a packet channel takes a
    /// message whole; one larger than the channel fails at once).
    fn fits(&self, len: usize) -> bool {
        let queued = self.data.lock();
        let fits =
            queued.messages.is_none() || len > CAPACITY || queued.bytes.len() + len <= CAPACITY;
        drop(queued);
        (fits && self.writable()) || self.reader_gone.load(Ordering::Acquire)
    }

    fn writable(&self) -> bool {
        self.data.lock().bytes.len() < CAPACITY || self.reader_gone.load(Ordering::Acquire)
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
    /// the second likewise; `packets` keeps message boundaries.
    fn pair(
        packets: bool,
        (first, first_is): (Vec<u8>, Ucred),
        (second, second_is): (Vec<u8>, Ucred),
    ) -> (Stream, Stream) {
        let key = poll::new_key();
        let (a_to_b, b_to_a) = (Channel::new(packets, key), Channel::new(packets, key));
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
        poll::notify_on(self.outbound.key);
    }

    /// `SHUT_RD`: reads find the end once what came is read, and the
    /// other end's writes fail (`EPIPE`), as on Linux.
    fn shut_reading(&self) {
        self.inbound.reader_gone.store(true, Ordering::Release);
        poll::notify_on(self.inbound.key);
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.inbound.reader_gone.store(true, Ordering::Release);
        self.outbound.writer_gone.store(true, Ordering::Release);
        poll::notify_on(self.inbound.key);
    }
}

struct Listener {
    /// Its wait key: a connection that comes is announced under it.
    key: usize,
    backlog: usize,
    packets: bool,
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

/// A Unix domain socket.
pub struct UnixSocket {
    state: SpinLock<State>,
    /// Held across `bind`, which makes a node in a file system that may
    /// sleep, so `state` cannot be (Linux's `bindlock`).
    bind_lock: Mutex<()>,
    /// A sequenced-packet socket's connections keep message boundaries.
    packets: bool,
    /// What a datagram socket is instead; `state` stays fresh.
    datagram: Option<Datagram>,
}

/// What finds a socket's name: the tree, as whom, and from where.
pub type Lookup<'a> = (&'a Vfs, &'a Credentials, &'a Arc<Location>);

/// Where a datagram socket's datagrams wait: each with its sender's name.
/// A datagram waiting: its bytes, its sender's name, the files it passes.
type Letter = (Vec<u8>, Name, Option<Rights>);

struct Mailbox {
    /// Its wait key: letters that come are announced under it, and what
    /// changes for the senders (room, the end) to everybody.
    key: usize,
    queue: SpinLock<VecDeque<Letter>>,
    /// `SHUT_RD`: reads find the end once the queue is empty.
    read_shut: AtomicBool,
    /// The socket is closed: sends to it are refused.
    gone: AtomicBool,
}

impl Mailbox {
    fn new() -> Arc<Mailbox> {
        Arc::new(Mailbox {
            key: poll::new_key(),
            queue: SpinLock::new(VecDeque::new()),
            read_shut: AtomicBool::new(false),
            gone: AtomicBool::new(false),
        })
    }

    fn has_room(&self) -> bool {
        let queue = self.queue.lock();
        queue.len() < MAILBOX_COUNT
            && queue.iter().map(|(data, _, _)| data.len()).sum::<usize>() < MAILBOX_BYTES
    }

    fn put(&self, data: &[u8], sender: &Name, rights: &mut Option<Rights>) -> Result<usize> {
        if self.gone.load(Ordering::Acquire) {
            return Err(Errno::ECONNREFUSED);
        }
        let mut queue = self.queue.lock();
        let held = queue.iter().map(|(data, _, _)| data.len()).sum::<usize>();
        if queue.len() >= MAILBOX_COUNT || held + data.len() > MAILBOX_BYTES {
            return Err(Errno::EAGAIN);
        }
        queue.push_back((data.to_vec(), sender.clone(), rights.take()));
        drop(queue);
        poll::notify_on(self.key);
        Ok(data.len())
    }

    fn readable(&self) -> bool {
        !self.queue.lock().is_empty() || self.read_shut.load(Ordering::Acquire)
    }
}

/// Datagram sockets' mailboxes by the (device, inode) of their socket
/// node, or by abstract name.
static MAILBOXES: SpinLock<BTreeMap<(u64, u64), Weak<Mailbox>>> = SpinLock::new(BTreeMap::new());
static ABSTRACT_MAILBOXES: SpinLock<BTreeMap<Vec<u8>, Weak<Mailbox>>> =
    SpinLock::new(BTreeMap::new());

struct Datagram {
    mailbox: Arc<Mailbox>,
    state: SpinLock<DatagramState>,
}

#[derive(Default)]
struct DatagramState {
    name: Option<Name>,
    node: Option<(u64, u64)>,
    /// Where sends without a name go, and its name.
    peer: Option<(Weak<Mailbox>, Name)>,
    /// From `socketpair`, who the other end is.
    peer_credentials: Option<Ucred>,
    write_shut: bool,
}

/// The mailbox bound at `name`. Sending to a path takes write permission
/// on its node, as connecting does.
fn find_mailbox(
    vfs: &Vfs,
    creds: &Credentials,
    cwd: &Arc<Location>,
    name: &Name,
) -> Result<Arc<Mailbox>> {
    let mailbox = if name.first() == Some(&0) {
        ABSTRACT_MAILBOXES.lock().get(name).and_then(Weak::upgrade)
    } else {
        let path = core::str::from_utf8(name).map_err(|_| Errno::EINVAL)?;
        let metadata = vfs.stat_as(creds, cwd, path, true)?;
        if metadata.kind != FileType::Socket {
            return Err(Errno::ECONNREFUSED);
        }
        creds.check(&metadata, kestrel_vfs::permission::WRITE)?;
        MAILBOXES
            .lock()
            .get(&(metadata.device, metadata.inode))
            .and_then(Weak::upgrade)
    };
    mailbox
        .filter(|mailbox| !mailbox.gone.load(Ordering::Acquire))
        .ok_or(Errno::ECONNREFUSED)
}

impl Datagram {
    fn new() -> Datagram {
        Datagram {
            mailbox: Mailbox::new(),
            state: SpinLock::new(DatagramState::default()),
        }
    }

    fn pair() -> (Datagram, Datagram) {
        let (a, b) = (Datagram::new(), Datagram::new());
        let me = Some(own_credentials());
        for (from, to) in [(&a, &b), (&b, &a)] {
            let mut state = from.state.lock();
            state.peer = Some((Arc::downgrade(&to.mailbox), Vec::new()));
            state.peer_credentials = me;
        }
        (a, b)
    }

    fn connect(
        &self,
        vfs: &Vfs,
        creds: &Credentials,
        cwd: &Arc<Location>,
        name: Name,
    ) -> Result<()> {
        let mailbox = find_mailbox(vfs, creds, cwd, &name)?;
        self.state.lock().peer = Some((Arc::downgrade(&mailbox), name));
        Ok(())
    }

    fn send(
        &self,
        to: Option<Arc<Mailbox>>,
        data: &[u8],
        mut rights: Option<Rights>,
        nonblocking: bool,
    ) -> Result<usize> {
        if data.len() > LARGEST_DATAGRAM {
            return Err(Errno::EMSGSIZE);
        }
        let (mailbox, sender) = {
            let mut state = self.state.lock();
            if state.write_shut {
                return Err(Errno::EPIPE);
            }
            let sender = state.name.clone().unwrap_or_default();
            match to {
                Some(mailbox) => (mailbox, sender),
                None => {
                    let (peer, _) = state.peer.as_ref().ok_or(Errno::ENOTCONN)?;
                    match peer
                        .upgrade()
                        .filter(|peer| !peer.gone.load(Ordering::Acquire))
                    {
                        Some(peer) => (peer, sender),
                        None => {
                            // The peer is gone: refused once, then not
                            // connected, as on Linux.
                            state.peer = None;
                            return Err(Errno::ECONNREFUSED);
                        }
                    }
                }
            }
        };
        wait(
            mailbox.key,
            !nonblocking,
            || mailbox.has_room() || mailbox.gone.load(Ordering::Acquire),
            || mailbox.put(data, &sender, &mut rights),
        )
    }

    /// One datagram: how much was copied, how long it was, who sent it,
    /// and the files that came with it.
    fn recv(&self, buffer: &mut [u8], nonblocking: bool) -> Result<Received> {
        let mailbox = &self.mailbox;
        wait(
            mailbox.key,
            !nonblocking,
            || mailbox.readable(),
            || {
                let mut queue = mailbox.queue.lock();
                let Some((data, sender, rights)) = queue.pop_front() else {
                    return if mailbox.read_shut.load(Ordering::Acquire) {
                        Ok((0, 0, Vec::new(), None))
                    } else {
                        Err(Errno::EAGAIN)
                    };
                };
                drop(queue);
                poll::notify();
                let len = buffer.len().min(data.len());
                buffer[..len].copy_from_slice(&data[..len]);
                Ok((len, data.len(), sender, rights))
            },
        )
    }

    fn readiness(&self) -> Readiness {
        let peer = self
            .state
            .lock()
            .peer
            .as_ref()
            .map(|(peer, _)| peer.upgrade());
        Readiness {
            readable: self.mailbox.readable(),
            writable: match peer {
                Some(Some(peer)) => peer.has_room() || peer.gone.load(Ordering::Acquire),
                _ => true,
            },
            hangup: false,
        }
    }
}

impl Drop for Datagram {
    fn drop(&mut self) {
        self.mailbox.gone.store(true, Ordering::Release);
        let state = self.state.lock();
        let ours =
            |entry: &Weak<Mailbox>| core::ptr::eq(entry.as_ptr(), Arc::as_ptr(&self.mailbox));
        match (&state.node, &state.name) {
            (Some(node), _) => {
                let mut bound = MAILBOXES.lock();
                if bound.get(node).is_some_and(ours) {
                    bound.remove(node);
                }
            }
            (None, Some(name)) => {
                let mut bound = ABSTRACT_MAILBOXES.lock();
                if bound.get(name).is_some_and(ours) {
                    bound.remove(name);
                }
            }
            (None, None) => {}
        }
        drop(state);
        poll::notify();
    }
}

/// A socket's address: a path, or `\0` and an abstract name.
pub type Name = Vec<u8>;

fn wait<T>(
    key: usize,
    block: bool,
    ready: impl Fn() -> bool,
    mut op: impl FnMut() -> Result<T>,
) -> Result<T> {
    loop {
        match op() {
            Err(Errno::EAGAIN) if block => {}
            result => return result,
        }
        if family::interrupted() {
            return Err(Errno::EINTR);
        }
        poll::wait_on(&[key], None, || ready() || family::interrupted());
    }
}

impl UnixSocket {
    pub fn new(style: Style) -> UnixSocket {
        UnixSocket {
            state: SpinLock::new(State::Fresh {
                name: None,
                node: None,
            }),
            bind_lock: Mutex::new(()),
            packets: style == Style::Packet,
            datagram: (style == Style::Datagram).then(Datagram::new),
        }
    }

    fn with_state(state: State, style: Style, datagram: Option<Datagram>) -> UnixSocket {
        UnixSocket {
            state: SpinLock::new(state),
            bind_lock: Mutex::new(()),
            packets: style == Style::Packet,
            datagram,
        }
    }

    /// `socketpair`: two sockets connected to each other.
    pub fn pair(style: Style) -> (UnixSocket, UnixSocket) {
        let fresh = || State::Fresh {
            name: None,
            node: None,
        };
        if style == Style::Datagram {
            let (a, b) = Datagram::pair();
            return (
                UnixSocket::with_state(fresh(), style, Some(a)),
                UnixSocket::with_state(fresh(), style, Some(b)),
            );
        }
        let me = own_credentials();
        let (a, b) = Stream::pair(style == Style::Packet, (Vec::new(), me), (Vec::new(), me));
        (
            UnixSocket::with_state(State::Connected(a), style, None),
            UnixSocket::with_state(State::Connected(b), style, None),
        )
    }

    fn style(&self) -> Style {
        match (&self.datagram, self.packets) {
            (Some(_), _) => Style::Datagram,
            (None, true) => Style::Packet,
            (None, false) => Style::Stream,
        }
    }

    /// Whether the socket is a datagram socket.
    pub fn is_datagram(&self) -> bool {
        self.datagram.is_some()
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
        if let Some(datagram) = &self.datagram
            && datagram.state.lock().name.is_some()
        {
            return Err(Errno::EINVAL);
        }
        // Binds are serialised: only `bind` names a fresh socket, so what
        // is checked here stays true until the name is set below.
        let _binding = self.bind_lock.lock();
        if !self.unnamed() {
            return Err(Errno::EINVAL);
        }
        if name.first() == Some(&0) {
            // Streams and datagrams share the abstract names.
            if ABSTRACT
                .lock()
                .get(&name)
                .is_some_and(|listener| listener.strong_count() > 0)
                || ABSTRACT_MAILBOXES
                    .lock()
                    .get(&name)
                    .is_some_and(|mailbox| mailbox.strong_count() > 0)
            {
                return Err(Errno::EADDRINUSE);
            }
            if let Some(datagram) = &self.datagram {
                ABSTRACT_MAILBOXES
                    .lock()
                    .insert(name.clone(), Arc::downgrade(&datagram.mailbox));
                datagram.state.lock().name = Some(name);
                return Ok(());
            }
            return self.name_fresh(name, None);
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
        let node = (metadata.device, metadata.inode);
        if let Some(datagram) = &self.datagram {
            MAILBOXES
                .lock()
                .insert(node, Arc::downgrade(&datagram.mailbox));
            let mut own = datagram.state.lock();
            own.name = Some(name);
            own.node = Some(node);
            return Ok(());
        }
        self.name_fresh(name, Some(node))
    }

    /// Whether the socket is fresh and has no name yet, as `bind` needs.
    fn unnamed(&self) -> bool {
        matches!(&*self.state.lock(), State::Fresh { name: None, .. })
    }

    /// Give the fresh socket its name. `EINVAL` if it connected while
    /// `bind` worked without the state lock.
    fn name_fresh(&self, name: Name, node: Option<(u64, u64)>) -> Result<()> {
        let mut state = self.state.lock();
        if !matches!(&*state, State::Fresh { name: None, .. }) {
            return Err(Errno::EINVAL);
        }
        *state = State::Fresh {
            name: Some(name),
            node,
        };
        Ok(())
    }

    pub fn listen(&self, backlog: usize) -> Result<()> {
        if self.datagram.is_some() {
            return Err(Errno::EOPNOTSUPP);
        }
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
            key: poll::new_key(),
            backlog: backlog.clamp(1, 4096),
            packets: self.packets,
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
        if self.datagram.is_some() {
            return Err(Errno::EOPNOTSUPP);
        }
        let listener = self.listener()?;
        let stream = wait(
            listener.key,
            !nonblocking,
            || !listener.queue.lock().is_empty(),
            || listener.queue.lock().pop_front().ok_or(Errno::EAGAIN),
        )?;
        Ok(UnixSocket::with_state(
            State::Connected(stream),
            self.style(),
            None,
        ))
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
        if let Some(datagram) = &self.datagram {
            return datagram.connect(vfs, creds, cwd, name);
        }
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
        if listener.packets != self.packets {
            return Err(Errno::EPROTOTYPE);
        }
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
            self.packets,
            (own, own_credentials()),
            (listener.name.clone(), listener.credentials),
        );
        queue.push_back(theirs);
        drop(queue);
        *state = State::Connected(mine);
        drop(state);
        poll::notify_on(listener.key);
        Ok(())
    }

    /// Who the other end of the connection is (`SO_PEERCRED`).
    pub fn peer_credentials(&self) -> Option<Ucred> {
        if let Some(datagram) = &self.datagram {
            return datagram.state.lock().peer_credentials;
        }
        match &*self.state.lock() {
            State::Connected(stream) => Some(stream.peer_credentials),
            _ => None,
        }
    }

    /// The socket's own name, and the peer's.
    pub fn names(&self) -> (Name, Option<Name>) {
        if let Some(datagram) = &self.datagram {
            let state = datagram.state.lock();
            return (
                state.name.clone().unwrap_or_default(),
                state.peer.as_ref().map(|(_, name)| name.clone()),
            );
        }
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
        if let Some(datagram) = &self.datagram {
            if how != 0 {
                datagram.state.lock().write_shut = true;
            }
            if how != 1 {
                datagram.mailbox.read_shut.store(true, Ordering::Release);
            }
            poll::notify();
            return Ok(());
        }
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

    /// Send all of `data` (some of it, without waiting) to the peer;
    /// `EPIPE` raises `SIGPIPE` unless `quiet`.
    pub fn send(&self, data: &[u8], nonblocking: bool, quiet: bool) -> Result<usize> {
        self.send_message(None, data, None, nonblocking, quiet)
    }

    /// `sendmsg`: `data` with the files in `rights`, to the peer or, for a
    /// datagram socket, to the socket named `to` (found from `cwd` with
    /// `creds`). A connection takes no name.
    pub fn send_message(
        &self,
        to: Option<(Lookup<'_>, Name)>,
        data: &[u8],
        rights: Option<Rights>,
        nonblocking: bool,
        quiet: bool,
    ) -> Result<usize> {
        let mailbox = match to {
            Some(_) if self.datagram.is_none() => {
                return Err(match &*self.state.lock() {
                    State::Connected(_) => Errno::EISCONN,
                    _ => Errno::EOPNOTSUPP,
                });
            }
            Some(((vfs, creds, cwd), name)) => Some(find_mailbox(vfs, creds, cwd, &name)?),
            None => None,
        };
        let result = match &self.datagram {
            Some(datagram) => datagram.send(mailbox, data, rights, nonblocking),
            None => self.send_on_stream(data, rights, nonblocking),
        };
        if result == Err(Errno::EPIPE)
            && !quiet
            && let Some(me) = family::current()
        {
            me.send(SIGPIPE);
        }
        result
    }

    fn send_on_stream(
        &self,
        data: &[u8],
        mut rights: Option<Rights>,
        nonblocking: bool,
    ) -> Result<usize> {
        // Nothing to send sends no files either, as on Linux.
        if data.is_empty() {
            return self.with_stream(|_| Ok(0));
        }
        let mut sent = 0;
        loop {
            let step = wait(
                self.wait_key(),
                !nonblocking,
                || {
                    self.with_stream(|stream| Ok(stream.outbound.fits(data.len() - sent)))
                        .unwrap_or(true)
                },
                || self.with_stream(|stream| stream.outbound.put(&data[sent..], &mut rights)),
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
        }
    }

    /// Read; files passed with what is read are closed, as on Linux when
    /// nobody asks for them.
    pub fn recv(&self, buffer: &mut [u8], nonblocking: bool) -> Result<usize> {
        self.recv_message(buffer, nonblocking)
            .map(|(len, _, _, _)| len)
    }

    /// Read: how much was copied, how long the message was (for a stream
    /// the same), who sent it (for a connection, nobody named), and the
    /// files passed with it.
    pub fn recv_message(&self, buffer: &mut [u8], nonblocking: bool) -> Result<Received> {
        if let Some(datagram) = &self.datagram {
            return datagram.recv(buffer, nonblocking);
        }
        wait(
            self.wait_key(),
            !nonblocking,
            || {
                self.with_stream(|stream| Ok(stream.inbound.readable()))
                    .unwrap_or(true)
            },
            || self.with_stream(|stream| stream.inbound.take(buffer)),
        )
        .map(|(len, whole, rights)| (len, whole, Vec::new(), rights))
    }
}

impl Default for UnixSocket {
    fn default() -> UnixSocket {
        UnixSocket::new(Style::Stream)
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
    fn wait_key(&self) -> usize {
        if let Some(datagram) = &self.datagram {
            return datagram.mailbox.key;
        }
        match &*self.state.lock() {
            State::Connected(stream) => stream.inbound.key,
            State::Listening { listener, .. } => listener.key,
            State::Fresh { .. } => 0,
        }
    }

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
        if let Some(datagram) = &self.datagram {
            return datagram.readiness();
        }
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
