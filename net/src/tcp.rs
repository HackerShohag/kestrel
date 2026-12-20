// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! A TCP connection (RFC 9293) as a state machine: segments and calls go
//! in, segments come out. It holds no lock and reads no clock (`now` is
//! passed in), so the stack decides where it runs, and tests can run two
//! of them against each other over a link that loses segments.
//!
//! What it does: the three-way handshake, a sliding window both ways,
//! retransmission on a timer with exponential backoff (go-back-N), slow
//! start and congestion avoidance, probes into a closed window, orderly
//! close with `FIN` and `TIME_WAIT`, resets. What it leaves out for now:
//! window scaling, selective acknowledgements, fast retransmit, keeping
//! segments that arrive out of order (they are dropped and come again),
//! and measuring the round-trip time (the timeout starts at one second).

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::time::Duration;

use kestrel_vfs::{Errno, Result};

use crate::wire::{ACK, FIN, PSH, RST, SYN, Segment};

/// Send and receive buffers.
pub const BUFFER: usize = 64 * 1024;
const INITIAL_RTO: Duration = Duration::from_secs(1);
const MAX_RTO: Duration = Duration::from_secs(60);
const MAX_RETRIES: u32 = 8;
/// `TIME_WAIT` lasts twice this. Short, since the stack only has loopback
/// so far, where nothing lingers in the network.
const MSL: Duration = Duration::from_millis(500);
/// The segment size assumed when the peer does not say.
pub const DEFAULT_MSS: usize = 536;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Closed,
    SynSent,
    SynReceived,
    Established,
    FinWait1,
    FinWait2,
    CloseWait,
    Closing,
    LastAck,
    TimeWait,
}

/// `a` before `b` in sequence space, which wraps.
fn before(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) < 0
}

fn at_or_before(a: u32, b: u32) -> bool {
    a == b || before(a, b)
}

pub struct Tcb {
    pub state: State,
    pub local_port: u16,
    pub remote_port: u16,
    iss: u32,
    snd_una: u32,
    snd_nxt: u32,
    snd_wnd: u32,
    rcv_nxt: u32,
    mss: usize,
    /// Bytes from `snd_una` on: sent and not acknowledged, then unsent.
    send: VecDeque<u8>,
    recv: VecDeque<u8>,
    /// The application has shut down sending.
    fin_queued: bool,
    /// The sequence number our `FIN` takes, once it has one.
    fin_seq: Option<u32>,
    fin_received: bool,
    rto: Duration,
    rto_at: Option<Duration>,
    retries: u32,
    time_wait_until: Option<Duration>,
    cwnd: usize,
    ssthresh: usize,
    /// Why the connection ended, if it did not end well.
    pub error: Option<Errno>,
}

impl Tcb {
    fn new(local_port: u16, remote_port: u16, iss: u32, mss: usize) -> Tcb {
        Tcb {
            state: State::Closed,
            local_port,
            remote_port,
            iss,
            snd_una: iss,
            snd_nxt: iss.wrapping_add(1),
            snd_wnd: 0,
            rcv_nxt: 0,
            mss,
            send: VecDeque::new(),
            recv: VecDeque::new(),
            fin_queued: false,
            fin_seq: None,
            fin_received: false,
            rto: INITIAL_RTO,
            rto_at: None,
            retries: 0,
            time_wait_until: None,
            cwnd: 10 * mss,
            ssthresh: usize::MAX,
            error: None,
        }
    }

    /// Open a connection: the `SYN` to send.
    pub fn connect(
        local_port: u16,
        remote_port: u16,
        iss: u32,
        mss: usize,
        now: Duration,
    ) -> (Tcb, Segment) {
        let mut tcb = Tcb::new(local_port, remote_port, iss, mss);
        tcb.state = State::SynSent;
        tcb.rto_at = Some(now + tcb.rto);
        let syn = tcb.syn();
        (tcb, syn)
    }

    /// Answer a `SYN` that reached a listening port: the `SYN`-`ACK`.
    pub fn accept(
        local_port: u16,
        syn: &Segment,
        iss: u32,
        mss: usize,
        now: Duration,
    ) -> (Tcb, Segment) {
        let mut tcb = Tcb::new(local_port, syn.source_port, iss, mss);
        tcb.state = State::SynReceived;
        tcb.rcv_nxt = syn.seq.wrapping_add(1);
        tcb.snd_wnd = u32::from(syn.window);
        tcb.mss = mss.min(usize::from(syn.mss.unwrap_or(DEFAULT_MSS as u16)).max(64));
        tcb.cwnd = 10 * tcb.mss;
        tcb.rto_at = Some(now + tcb.rto);
        let syn_ack = tcb.syn();
        (tcb, syn_ack)
    }

    fn window(&self) -> u16 {
        (BUFFER - self.recv.len()).min(usize::from(u16::MAX)) as u16
    }

    fn segment(&self, seq: u32, flags: u8, payload: Vec<u8>) -> Segment {
        Segment {
            source_port: self.local_port,
            destination_port: self.remote_port,
            seq,
            ack: if flags & ACK != 0 { self.rcv_nxt } else { 0 },
            flags,
            window: self.window(),
            payload,
            ..Segment::default()
        }
    }

    fn syn(&self) -> Segment {
        let flags = if self.state == State::SynReceived {
            SYN | ACK
        } else {
            SYN
        };
        let mut syn = self.segment(self.iss, flags, Vec::new());
        syn.mss = Some(self.mss.min(usize::from(u16::MAX)) as u16);
        syn
    }

    fn ack(&self) -> Segment {
        self.segment(self.snd_nxt, ACK, Vec::new())
    }

    /// The `RST` that answers `segment` where there is no connection for it.
    pub fn reset_for(segment: &Segment) -> Option<Segment> {
        if segment.has(RST) {
            return None;
        }
        let mut reset = Segment {
            source_port: segment.destination_port,
            destination_port: segment.source_port,
            ..Segment::default()
        };
        if segment.has(ACK) {
            reset.seq = segment.ack;
            reset.flags = RST;
        } else {
            reset.ack = segment.seq.wrapping_add(segment.len());
            reset.flags = RST | ACK;
        }
        Some(reset)
    }

    fn reset(&mut self, error: Errno) {
        self.state = State::Closed;
        self.error = Some(error);
        self.send.clear();
        self.rto_at = None;
        self.time_wait_until = None;
    }

    fn fin_sent(&self) -> bool {
        self.fin_seq
            .is_some_and(|fin| self.snd_nxt == fin.wrapping_add(1))
    }

    fn fin_acked(&self) -> bool {
        self.fin_seq
            .is_some_and(|fin| self.snd_una == fin.wrapping_add(1))
    }

    /// The application has let go: what it has not read can go, and the
    /// send buffer keeps only what still has to be sent (`FIN` follows
    /// it), so a connection lingering in `TIME_WAIT` holds no buffers.
    pub fn release(&mut self) {
        self.recv = VecDeque::new();
        self.send.shrink_to_fit();
    }

    fn enter_time_wait(&mut self, now: Duration) {
        self.send = VecDeque::new();
        self.state = State::TimeWait;
        self.rto_at = None;
        self.time_wait_until = Some(now + 2 * MSL);
    }

    /// The window and congestion window allow this much in flight.
    fn sendable(&self) -> usize {
        (self.snd_wnd as usize).min(self.cwnd)
    }

    /// Send what the windows allow, and our `FIN` once all data is out.
    fn output(&mut self, now: Duration) -> Vec<Segment> {
        self.output_holding(now, false)
    }

    /// Send what the windows allow; with `hold` (`MSG_MORE`), keep back a
    /// last segment shorter than the MSS for the data still to come.
    fn output_holding(&mut self, now: Duration, hold: bool) -> Vec<Segment> {
        let mut out = Vec::new();
        let sending = matches!(
            self.state,
            State::Established
                | State::CloseWait
                | State::FinWait1
                | State::Closing
                | State::LastAck
        );
        if !sending {
            return out;
        }
        loop {
            let in_flight = self.snd_nxt.wrapping_sub(self.snd_una) as usize;
            let data_sent = in_flight - usize::from(self.fin_sent());
            let unsent = self.send.len() - data_sent.min(self.send.len());
            if unsent > 0 {
                let window = self.sendable();
                if window <= in_flight {
                    break;
                }
                let len = self.mss.min(window - in_flight).min(unsent);
                if hold && len == unsent && len < self.mss {
                    break;
                }
                let payload: Vec<u8> = self
                    .send
                    .range(data_sent..data_sent + len)
                    .copied()
                    .collect();
                out.push(self.segment(self.snd_nxt, ACK | PSH, payload));
                self.snd_nxt = self.snd_nxt.wrapping_add(len as u32);
                continue;
            }
            if self.fin_queued && !self.fin_sent() && !self.fin_acked() {
                let first = self.fin_seq.is_none();
                self.fin_seq = Some(self.snd_nxt);
                out.push(self.segment(self.snd_nxt, FIN | ACK, Vec::new()));
                self.snd_nxt = self.snd_nxt.wrapping_add(1);
                if first {
                    self.state = match self.state {
                        State::Established => State::FinWait1,
                        State::CloseWait => State::LastAck,
                        state => state,
                    };
                }
            }
            break;
        }
        // Something waits for an acknowledgement, or for a closed window to
        // open: the timer runs.
        let data_sent = (self.snd_nxt.wrapping_sub(self.snd_una) as usize)
            .saturating_sub(usize::from(self.fin_sent()));
        let waiting = self.snd_una != self.snd_nxt || self.send.len() > data_sent;
        if waiting && self.rto_at.is_none() {
            self.rto_at = Some(now + self.rto);
        }
        out
    }

    /// Everything up to `ack` arrived.
    fn acknowledge(&mut self, ack: u32, now: Duration) {
        let mut bytes = ack.wrapping_sub(self.snd_una) as usize;
        if self.snd_una == self.iss {
            bytes -= 1;
        }
        if self.fin_seq.is_some_and(|fin| ack == fin.wrapping_add(1)) {
            bytes -= 1;
        }
        let bytes = bytes.min(self.send.len());
        self.send.drain(..bytes);
        self.snd_una = ack;
        self.retries = 0;
        self.rto = INITIAL_RTO;
        self.rto_at = (self.snd_una != self.snd_nxt).then(|| now + self.rto);
        if self.cwnd < self.ssthresh {
            self.cwnd += bytes.min(self.mss);
        } else {
            self.cwnd += (self.mss * self.mss / self.cwnd).max(1);
        }
    }

    /// A segment for this connection arrived.
    pub fn input(&mut self, segment: &Segment, now: Duration) -> Vec<Segment> {
        let mut out = Vec::new();
        match self.state {
            State::Closed => return out,
            State::SynSent => {
                if segment.has(ACK) && segment.ack != self.snd_nxt {
                    if !segment.has(RST) {
                        out.extend(Tcb::reset_for(segment));
                    }
                    return out;
                }
                if segment.has(RST) {
                    if segment.has(ACK) {
                        self.reset(Errno::ECONNREFUSED);
                    }
                    return out;
                }
                if segment.has(SYN) && segment.has(ACK) {
                    self.rcv_nxt = segment.seq.wrapping_add(1);
                    self.snd_una = segment.ack;
                    self.snd_wnd = u32::from(segment.window);
                    if let Some(mss) = segment.mss {
                        self.mss = self.mss.min(usize::from(mss).max(64));
                        self.cwnd = 10 * self.mss;
                    }
                    self.state = State::Established;
                    self.rto_at = None;
                    self.retries = 0;
                    out.push(self.ack());
                    out.extend(self.output(now));
                }
                return out;
            }
            _ => {}
        }
        if segment.has(RST) {
            // Only a reset inside the window counts; anything else could be
            // forged or stale.
            let window = u32::from(self.window()).max(1);
            if segment.seq.wrapping_sub(self.rcv_nxt) < window {
                let error = if self.state == State::SynReceived {
                    Errno::ECONNREFUSED
                } else {
                    Errno::ECONNRESET
                };
                self.reset(error);
            }
            return out;
        }
        if self.state == State::TimeWait {
            if segment.has(FIN) {
                out.push(self.ack());
                self.enter_time_wait(now);
            }
            return out;
        }
        if segment.has(SYN) {
            if self.state == State::SynReceived && segment.seq.wrapping_add(1) == self.rcv_nxt {
                // Our SYN-ACK was lost: say it again.
                out.push(self.syn());
            } else {
                out.push(self.ack());
            }
            return out;
        }
        if !segment.has(ACK) {
            return out;
        }
        if before(self.snd_una, segment.ack) && at_or_before(segment.ack, self.snd_nxt) {
            self.acknowledge(segment.ack, now);
        } else if segment.ack == self.snd_una && segment.window == 0 {
            // The peer answers our probes of its closed window: it is
            // alive, so probing goes on for as long as it takes.
            self.retries = 0;
        } else if before(self.snd_nxt, segment.ack) {
            out.push(self.ack());
            return out;
        }
        self.snd_wnd = u32::from(segment.window);
        if self.state == State::SynReceived && self.snd_una != self.iss {
            self.state = State::Established;
        }
        if self.fin_acked() {
            match self.state {
                State::FinWait1 => self.state = State::FinWait2,
                State::Closing => self.enter_time_wait(now),
                State::LastAck => {
                    self.state = State::Closed;
                    self.rto_at = None;
                }
                _ => {}
            }
        }
        let mut answer = false;
        if !segment.payload.is_empty() {
            if matches!(
                self.state,
                State::Established | State::FinWait1 | State::FinWait2
            ) && at_or_before(segment.seq, self.rcv_nxt)
            {
                let skip = self.rcv_nxt.wrapping_sub(segment.seq) as usize;
                if skip < segment.payload.len() {
                    let take = (BUFFER - self.recv.len()).min(segment.payload.len() - skip);
                    self.recv.extend(&segment.payload[skip..skip + take]);
                    self.rcv_nxt = self.rcv_nxt.wrapping_add(take as u32);
                }
            }
            // In order, duplicate or out of order: say where we are.
            answer = true;
        }
        if segment.has(FIN) {
            let fin = segment.seq.wrapping_add(segment.payload.len() as u32);
            if fin == self.rcv_nxt && !self.fin_received {
                self.rcv_nxt = self.rcv_nxt.wrapping_add(1);
                self.fin_received = true;
                match self.state {
                    State::Established => self.state = State::CloseWait,
                    State::FinWait1 => self.state = State::Closing,
                    State::FinWait2 => self.enter_time_wait(now),
                    _ => {}
                }
            }
            answer = true;
        }
        let data = self.output(now);
        if data.is_empty() && answer {
            out.push(self.ack());
        }
        out.extend(data);
        out
    }

    /// The application writes: how much was taken, and what to send. With
    /// `more`, more is coming soon (`MSG_MORE`): a short last segment
    /// waits for it.
    pub fn send(
        &mut self,
        data: &[u8],
        more: bool,
        now: Duration,
    ) -> Result<(usize, Vec<Segment>)> {
        if let Some(error) = self.error {
            return Err(error);
        }
        match self.state {
            State::SynSent | State::SynReceived => return Err(Errno::EAGAIN),
            State::Established | State::CloseWait if !self.fin_queued => {}
            _ => return Err(Errno::EPIPE),
        }
        let take = (BUFFER - self.send.len()).min(data.len());
        if take == 0 && !data.is_empty() {
            return Err(Errno::EAGAIN);
        }
        self.send.extend(&data[..take]);
        Ok((take, self.output_holding(now, more)))
    }

    /// The application reads: how much, and a window update to send if
    /// the window has opened far enough to matter. `EAGAIN` while more may
    /// come; 0 once the peer has closed.
    pub fn recv(&mut self, buffer: &mut [u8]) -> Result<(usize, Vec<Segment>)> {
        if !self.recv.is_empty() {
            let before = self.window();
            let len = buffer.len().min(self.recv.len());
            for (slot, byte) in buffer.iter_mut().zip(self.recv.drain(..len)) {
                *slot = byte;
            }
            let opened =
                usize::from(before) < BUFFER / 2 && usize::from(self.window()) >= BUFFER / 2;
            let update = opened
                && matches!(
                    self.state,
                    State::Established | State::FinWait1 | State::FinWait2
                );
            return Ok((
                len,
                if update {
                    alloc::vec![self.ack()]
                } else {
                    Vec::new()
                },
            ));
        }
        if self.fin_received {
            return Ok((0, Vec::new()));
        }
        if let Some(error) = self.error {
            return Err(error);
        }
        match self.state {
            State::Closed => Ok((0, Vec::new())),
            _ => Err(Errno::EAGAIN),
        }
    }

    /// The application shuts down sending: a `FIN` follows the data.
    pub fn shutdown(&mut self, now: Duration) -> Vec<Segment> {
        match self.state {
            State::SynSent => {
                self.state = State::Closed;
                self.rto_at = None;
                Vec::new()
            }
            State::Closed | State::TimeWait => Vec::new(),
            _ => {
                self.fin_queued = true;
                self.output(now)
            }
        }
    }

    /// Drop the connection at once: a `RST` for the peer.
    pub fn abort(&mut self) -> Vec<Segment> {
        let synchronized = !matches!(self.state, State::Closed | State::SynSent | State::TimeWait);
        let reset = self.segment(self.snd_nxt, RST, Vec::new());
        self.reset(Errno::ECONNRESET);
        self.error = None;
        if synchronized {
            alloc::vec![reset]
        } else {
            Vec::new()
        }
    }

    /// When [`timer`](Tcb::timer) wants to run next.
    pub fn deadline(&self) -> Option<Duration> {
        match (self.rto_at, self.time_wait_until) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    /// Time passed: retransmit, probe, or end `TIME_WAIT`.
    pub fn timer(&mut self, now: Duration) -> Vec<Segment> {
        if self.time_wait_until.is_some_and(|until| now >= until) {
            self.state = State::Closed;
            self.time_wait_until = None;
            return Vec::new();
        }
        let Some(at) = self.rto_at else {
            return Vec::new();
        };
        if now < at {
            return Vec::new();
        }
        self.retries += 1;
        if self.retries > MAX_RETRIES {
            let reset = self.segment(self.snd_nxt, RST, Vec::new());
            self.reset(Errno::ETIMEDOUT);
            return alloc::vec![reset];
        }
        self.rto = (self.rto * 2).min(MAX_RTO);
        self.rto_at = Some(now + self.rto);
        let in_flight = self.snd_nxt.wrapping_sub(self.snd_una) as usize;
        self.ssthresh = (in_flight / 2).max(2 * self.mss);
        self.cwnd = self.mss;
        match self.state {
            State::SynSent | State::SynReceived => alloc::vec![self.syn()],
            _ => {
                // Go back to the first unacknowledged byte.
                self.snd_nxt = self.snd_una;
                let mut out = self.output(now);
                if out.is_empty() && self.snd_wnd == 0 && !self.send.is_empty() {
                    // A closed window: probe it with one byte.
                    let byte = alloc::vec![self.send[0]];
                    out.push(self.segment(self.snd_una, ACK | PSH, byte));
                    self.snd_nxt = self.snd_una.wrapping_add(1);
                }
                out
            }
        }
    }

    pub fn readable(&self) -> bool {
        !self.recv.is_empty()
            || self.fin_received
            || self.error.is_some()
            || self.state == State::Closed
    }

    pub fn writable(&self) -> bool {
        let open = matches!(self.state, State::Established | State::CloseWait) && !self.fin_queued;
        (open && self.send.len() < BUFFER) || self.error.is_some() || self.state == State::Closed
    }

    /// Nothing more will happen on this connection: it can go.
    pub fn finished(&self) -> bool {
        self.state == State::Closed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    /// Two connections and the link between them. Every `loss`-th segment
    /// is lost (0: none).
    struct Link {
        a: Tcb,
        b: Tcb,
        now: Duration,
        loss: usize,
        sent: usize,
        lost: usize,
    }

    impl Link {
        /// Carry segments until both sides are quiet, running timers as
        /// time passes, for at most half a minute of it (a sender probing
        /// a closed window is never quiet).
        fn run(&mut self, mut to_b: Vec<Segment>, mut to_a: Vec<Segment>) {
            let horizon = self.now + Duration::from_secs(30);
            for _ in 0..100_000 {
                if to_b.is_empty() && to_a.is_empty() {
                    let next = [self.a.deadline(), self.b.deadline()]
                        .into_iter()
                        .flatten()
                        .min();
                    let Some(next) = next.filter(|&next| next <= horizon) else {
                        return;
                    };
                    self.now = next.max(self.now);
                    to_b.extend(self.a.timer(self.now));
                    to_a.extend(self.b.timer(self.now));
                    if to_b.is_empty()
                        && to_a.is_empty()
                        && self.a.deadline().is_none()
                        && self.b.deadline().is_none()
                    {
                        return;
                    }
                    continue;
                }
                for segment in core::mem::take(&mut to_b) {
                    if self.deliver() {
                        to_a.extend(self.b.input(&segment, self.now));
                    }
                }
                for segment in core::mem::take(&mut to_a) {
                    if self.deliver() {
                        to_b.extend(self.a.input(&segment, self.now));
                    }
                }
            }
            panic!("the link never went quiet");
        }

        fn deliver(&mut self) -> bool {
            self.sent += 1;
            let lose = self.loss != 0 && self.sent.is_multiple_of(self.loss);
            self.lost += usize::from(lose);
            !lose
        }
    }

    fn connected(loss: usize) -> Link {
        let now = Duration::ZERO;
        let (a, syn) = Tcb::connect(40000, 80, 1000, 1460, now);
        let (b, syn_ack) = Tcb::accept(80, &syn, 0xffff_ff00, 1460, now);
        let mut link = Link {
            a,
            b,
            now,
            loss,
            sent: 0,
            lost: 0,
        };
        link.run(Vec::new(), alloc::vec![syn_ack]);
        assert_eq!(link.a.state, State::Established);
        link
    }

    fn pattern(len: usize) -> Vec<u8> {
        (0..len).map(|index| (index * 7 % 251) as u8).collect()
    }

    /// Push `data` from one side and read it all on the other.
    fn transfer(link: &mut Link, data: &[u8], a_to_b: bool) -> Vec<u8> {
        let mut received = Vec::new();
        let mut offset = 0;
        let mut buffer = alloc::vec![0u8; 4096];
        for _ in 0..10_000 {
            let now = link.now;
            let (sender, _) = if a_to_b {
                (&mut link.a, ())
            } else {
                (&mut link.b, ())
            };
            let mut out = Vec::new();
            if offset < data.len()
                && let Ok((taken, segments)) = sender.send(&data[offset..], false, now)
            {
                offset += taken;
                out = segments;
            }
            if a_to_b {
                link.run(out, Vec::new())
            } else {
                link.run(Vec::new(), out)
            }
            let receiver = if a_to_b { &mut link.b } else { &mut link.a };
            let mut updates = Vec::new();
            while let Ok((len, update)) = receiver.recv(&mut buffer) {
                if len == 0 {
                    break;
                }
                received.extend_from_slice(&buffer[..len]);
                updates.extend(update);
            }
            if a_to_b {
                link.run(Vec::new(), updates)
            } else {
                link.run(updates, Vec::new())
            }
            if received.len() == data.len() {
                return received;
            }
        }
        panic!("only {} of {} bytes arrived", received.len(), data.len());
    }

    #[test]
    fn the_handshake_and_a_transfer_both_ways() {
        let mut link = connected(0);
        assert_eq!(link.b.state, State::Established);
        let data = pattern(300_000);
        assert!(transfer(&mut link, &data, true) == data);
        assert!(transfer(&mut link, &data[..50_000], false) == data[..50_000]);
        assert_eq!(link.lost, 0);
    }

    #[test]
    fn lost_segments_come_again() {
        // Every seventh segment is lost, handshake included.
        let now = Duration::ZERO;
        let (a, syn) = Tcb::connect(40000, 80, 77, 1000, now);
        let (b, syn_ack) = Tcb::accept(80, &syn, 5, 1000, now);
        let mut link = Link {
            a,
            b,
            now,
            loss: 7,
            sent: 0,
            lost: 0,
        };
        link.run(Vec::new(), alloc::vec![syn_ack]);
        let data = pattern(200_000);
        assert!(transfer(&mut link, &data, true) == data);
        assert!(link.lost > 10);
    }

    #[test]
    fn closing_from_both_ends() {
        let mut link = connected(0);
        let now = link.now;
        let fin = link.a.shutdown(now);
        assert_eq!(link.a.state, State::FinWait1);
        link.run(fin, Vec::new());
        assert_eq!(
            (link.a.state, link.b.state),
            (State::FinWait2, State::CloseWait)
        );
        // The peer sees the end, then can still send.
        let mut buffer = [0u8; 8];
        assert_eq!(link.b.recv(&mut buffer).unwrap().0, 0);
        let (_, out) = link.b.send(b"last", false, link.now).unwrap();
        link.run(Vec::new(), out);
        assert_eq!(link.a.recv(&mut buffer).unwrap().0, 4);
        let fin = link.b.shutdown(link.now);
        assert_eq!(link.b.state, State::LastAck);
        link.run(Vec::new(), fin);
        // TIME_WAIT ends on its timer.
        assert!(link.a.finished() && link.b.finished());
        assert_eq!(link.a.send(b"x", false, link.now).err(), Some(Errno::EPIPE));
    }

    #[test]
    fn resets_and_refusals() {
        let now = Duration::ZERO;
        let (mut a, syn) = Tcb::connect(40000, 81, 1, 1460, now);
        // Nobody listens: the stack answers with this.
        let reset = Tcb::reset_for(&syn).unwrap();
        assert!(reset.has(RST) && reset.ack == 2);
        a.input(&reset, now);
        assert_eq!(
            (a.state, a.error),
            (State::Closed, Some(Errno::ECONNREFUSED))
        );

        let mut link = connected(0);
        let reset = link.b.abort();
        link.run(Vec::new(), reset);
        assert_eq!(link.a.error, Some(Errno::ECONNRESET));
        let mut buffer = [0u8; 4];
        assert_eq!(link.a.recv(&mut buffer).err(), Some(Errno::ECONNRESET));
        // A reset outside the window is ignored.
        let mut link = connected(0);
        let mut stray = Tcb::reset_for(&link.a.ack()).unwrap();
        stray.seq = stray.seq.wrapping_add(1 << 30);
        link.b.input(&stray, link.now);
        assert_eq!(link.b.state, State::Established);
    }

    #[test]
    fn a_dead_peer_times_out() {
        let mut link = connected(0);
        let (_, segments) = link.a.send(b"anyone?", false, link.now).unwrap();
        drop(segments);
        // Nothing gets through: the timer fires until it gives up.
        let mut now = link.now;
        while let Some(deadline) = link.a.deadline() {
            now = deadline;
            let _ = link.a.timer(now);
        }
        assert_eq!(link.a.error, Some(Errno::ETIMEDOUT));
        assert!(now > Duration::from_secs(100));
    }

    #[test]
    fn a_full_receiver_closes_its_window() {
        let mut link = connected(0);
        // B does not read: A can fill B's window and its own buffer, then
        // has to wait.
        let data = pattern(3 * BUFFER);
        let mut offset = 0;
        while let Ok((taken, out)) = link.a.send(&data[offset..], false, link.now) {
            offset += taken;
            link.run(out, Vec::new());
        }
        assert!(offset > BUFFER && offset < data.len());
        assert!(!link.a.writable());
        // Reading makes room, the window opens, and the rest flows.
        let mut received = Vec::new();
        let mut buffer = alloc::vec![0u8; 8192];
        for _ in 0..10_000 {
            while let Ok((len, update)) = link.b.recv(&mut buffer) {
                if len == 0 {
                    break;
                }
                received.extend_from_slice(&buffer[..len]);
                link.run(Vec::new(), update);
            }
            if offset < data.len()
                && let Ok((taken, out)) = link.a.send(&data[offset..], false, link.now)
            {
                offset += taken;
                link.run(out, Vec::new());
            }
            if received.len() == data.len() {
                break;
            }
        }
        assert!(received == data);
    }
}
