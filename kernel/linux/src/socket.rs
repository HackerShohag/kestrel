// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Sockets: `kestrel-net`'s sockets as files, and the waiting the network
//! stack leaves to its caller.
//!
//! The stack's operations never wait. Here a blocking call tries, and
//! while the answer is `EAGAIN` waits for the stack to report a change
//! (through `poll::notify`) or for a signal. A non-blocking descriptor or
//! `MSG_DONTWAIT` tries once. TCP's timers run on a kernel task that
//! sleeps until the earliest deadline, and not at all while there is none.

use alloc::sync::{Arc, Weak};
use core::sync::atomic::{AtomicU64, Ordering};
use core::time::Duration;

use kestrel_core::sync::Once;
use kestrel_core::{cpu, time};
use kestrel_net::{Endpoint, Family, Hooks, Kind, Socket, Stack};
use kestrel_sync::WaitQueue;
use kestrel_vfs::{Errno, FileType, Metadata, Result};

use crate::family;
use crate::file::{File, Readiness};
use crate::poll;
use crate::signal::SIGPIPE;

static STACK: Once<Arc<Stack>> = Once::new();
static TIMERS: WaitQueue = WaitQueue::new();
/// Bumped whenever some stack arms a timer: every stack's timer task
/// looks again when it changes.
static ARMS: AtomicU64 = AtomicU64::new(0);

fn now() -> Duration {
    time::now()
}

fn changed() {
    poll::notify();
}

fn timer_armed() {
    ARMS.fetch_add(1, Ordering::Release);
    TIMERS.wake_all();
}

/// A stack with its timer task, which holds it weakly and ends with it.
fn make_stack() -> Arc<Stack> {
    let stack = Stack::new(
        cpu::present_count(),
        Hooks {
            now,
            changed,
            timer_armed,
        },
    );
    let timers: Weak<Stack> = Arc::downgrade(&stack);
    let started = kestrel_sched::spawn("net timers", move || {
        loop {
            let seen = ARMS.load(Ordering::Acquire);
            let Some(stack) = timers.upgrade() else {
                return;
            };
            let next = stack.run_timers();
            drop(stack);
            let armed = || (ARMS.load(Ordering::Acquire) != seen).then_some(());
            // Without a deadline, now and then to see whether the stack
            // is gone.
            let wait = next.map_or(Duration::from_secs(1), |deadline| {
                deadline.saturating_sub(time::now())
            });
            if !wait.is_zero() {
                let _ = TIMERS.wait_until_timeout(wait, armed);
            }
        }
    });
    if started.is_none() {
        kestrel_core::warn!("net: no task for TCP timers; retransmission will not happen");
    }
    stack
}

/// The network stack of the first network namespace, made on first use.
/// The network devices drivers register join it.
pub fn stack() -> &'static Arc<Stack> {
    STACK.call_once(|| {
        let stack = make_stack();
        kestrel_net::device::set_home(stack.clone());
        stack
    })
}

/// A stack for a new network namespace: its loopback starts down.
pub fn new_stack() -> Arc<Stack> {
    let stack = make_stack();
    stack.set_up(false);
    stack
}

/// Try `op`; while it would wait and `block` says to, wait until `ready`
/// (or a signal) and try again.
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

/// A socket as a file.
pub struct SocketFile {
    socket: Socket,
}

impl SocketFile {
    /// A socket on `stack`, its creator's network namespace's; a TCP one
    /// starts with what `/proc/sys/net/ipv4` says.
    pub fn new(stack: Arc<Stack>, family: Family, kind: Kind) -> SocketFile {
        let socket = Socket::new(stack, family, kind);
        if kind == Kind::Stream {
            socket.set_options(crate::procfs::tcp_options());
        }
        SocketFile { socket }
    }

    pub fn socket(&self) -> &Socket {
        &self.socket
    }

    fn readable(&self) -> bool {
        let ready = self.socket.readiness();
        ready.readable || ready.hangup
    }

    fn writable(&self) -> bool {
        let ready = self.socket.readiness();
        ready.writable || ready.hangup
    }

    pub fn accept(&self, nonblocking: bool) -> Result<(SocketFile, Endpoint)> {
        wait(!nonblocking, || self.readable(), || self.socket.accept())
            .map(|(socket, peer)| (SocketFile { socket }, peer))
    }

    pub fn connect(&self, peer: Endpoint, nonblocking: bool) -> Result<()> {
        match self.socket.connect(peer) {
            Err(Errno::EINPROGRESS) if !nonblocking => wait(
                true,
                || self.socket.connect_status().is_some(),
                || self.socket.connect_status().unwrap_or(Err(Errno::EAGAIN)),
            ),
            result => result,
        }
    }

    /// Send all of `data` (a blocking stream sends it all, as on Linux),
    /// to `peer` for a datagram socket, `more` to come for `MSG_MORE`.
    /// `EPIPE` raises `SIGPIPE` unless `quiet`.
    pub fn send(
        &self,
        data: &[u8],
        peer: Option<Endpoint>,
        more: bool,
        nonblocking: bool,
        quiet: bool,
    ) -> Result<usize> {
        let mut sent = 0;
        let result = loop {
            let step = wait(
                !nonblocking,
                || self.writable(),
                || self.socket.send_to(&data[sent..], peer, more),
            );
            match step {
                Ok(len) => {
                    sent += len;
                    if sent == data.len() || nonblocking || !self.socket.kind().is_stream() {
                        break Ok(sent);
                    }
                }
                Err(error) if sent > 0 => {
                    let _ = error;
                    break Ok(sent);
                }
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

    /// Receive, and from where for a datagram socket.
    /// Receive, waiting unless `nonblocking`; with `peek` (`MSG_PEEK`)
    /// what is read stays.
    pub fn recv(
        &self,
        buffer: &mut [u8],
        nonblocking: bool,
        peek: bool,
    ) -> Result<(usize, Option<Endpoint>)> {
        let datagram = !self.socket.kind().is_stream();
        wait(
            !nonblocking,
            || self.readable(),
            || {
                if datagram {
                    self.socket
                        .recv_from(buffer, peek)
                        .map(|(len, from)| (len, Some(from)))
                } else {
                    self.socket.recv(buffer, peek).map(|len| (len, None))
                }
            },
        )
    }
}

impl File for SocketFile {
    fn read(&self, buffer: &mut [u8]) -> Result<usize> {
        self.recv(buffer, false, false).map(|(len, _)| len)
    }

    fn write(&self, data: &[u8]) -> Result<usize> {
        self.send(data, None, false, false, false)
    }

    fn try_read(&self, buffer: &mut [u8]) -> Result<usize> {
        self.recv(buffer, true, false).map(|(len, _)| len)
    }

    fn try_write(&self, data: &[u8]) -> Result<usize> {
        self.send(data, None, false, true, false)
    }

    fn readiness(&self) -> Readiness {
        let ready = self.socket.readiness();
        Readiness {
            readable: ready.readable,
            writable: ready.writable,
            hangup: ready.hangup,
        }
    }

    fn metadata(&self) -> Metadata {
        Metadata {
            device: 0,
            inode: self as *const SocketFile as usize as u64,
            kind: FileType::Socket,
            permissions: 0o777,
            links: 1,
            uid: 0,
            gid: 0,
            size: 0,
            rdev: (0, 0),
            times: kestrel_vfs::Times::default(),
        }
    }

    fn socket(&self) -> Option<&SocketFile> {
        Some(self)
    }
}
