// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! A TCP connection (RFC 9293) as a state machine: segments and calls go
//! in, segments come out. It holds no lock and reads no clock (`now` is
//! passed in), so the stack decides where it runs, and tests can run two
//! of them against each other over a link that loses and reorders
//! segments.
//!
//! What it does: the three-way handshake; a sliding window both ways,
//! scaled (RFC 7323) when both ends offer it; the round-trip time measured
//! as RFC 6298 asks, with Karn's rule, and a retransmission timeout from
//! it no shorter than Linux's 200 ms, backing off exponentially; slow
//! start and congestion avoidance (RFC 5681); fast retransmit and NewReno
//! recovery (RFC 6582); selective acknowledgements (RFC 2018) both ways,
//! with recovery guided by them as RFC 6675 has it, its rescue
//! retransmission included; segments that arrive
//! out of order are kept; acknowledgements are delayed (40 ms, or until
//! more than a full segment came, quick ones at first, as Linux does); Nagle's
//! algorithm, `TCP_CORK` and `MSG_MORE`; silly window avoidance (RFC
//! 1122) of the receiver and of the sender; probes into a closed window; keepalive probes;
//! orderly close with `FIN` and `TIME_WAIT`; resets; timestamps (RFC
//! 7323), for round-trip times and to drop old duplicates (PAWS);
//! D-SACK (RFC 2883) both ways, undoing a window cut that a D-SACK shows
//! was for nothing, as Linux does.
//!
//! RACK-TLP (RFC 8985): a segment is lost once one sent after it has
//! arrived and a round trip and a reordering window have passed, and a
//! lost tail is probed for before the retransmission timer runs out.
//!
//! ECN (RFC 3168), agreed to when the peer asks, as Linux's default has
//! it, or asked for: congestion a router marks cuts the window as a loss
//! would, once a window, with nothing lost.
//!
//! The buffers grow by themselves as Linux's do, unless a socket option
//! set them: the receive buffer to twice what the reader takes in a round
//! trip, the send buffer to twice the congestion window.

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::time::Duration;

use kestrel_vfs::{Errno, Result};

use crate::bytes::Bytes;
use crate::wire::{ACK, CE, CWR, ECE, ECT0, FIN, MAX_SACK_BLOCKS, NOT_ECT, PSH, RST, SYN, Segment};

/// The send and receive buffers a socket starts with.
pub const DEFAULT_BUFFER: usize = 256 * 1024;
/// The largest buffer `SO_SNDBUF` and `SO_RCVBUF` give (Kestrel's
/// `rmem_max` and `wmem_max`, doubled as Linux reports them).
pub const MAX_BUFFER: usize = 4 * 1024 * 1024;
/// The smallest buffers Linux gives (`SOCK_MIN_RCVBUF`, `SOCK_MIN_SNDBUF`).
pub const MIN_RCVBUF: usize = 2304;
pub const MIN_SNDBUF: usize = 2 * MIN_RCVBUF;
/// How far the buffers grow by themselves: Linux's `tcp_rmem[2]` and
/// `tcp_wmem[2]`.
pub const RCVBUF_LIMIT: usize = 6 * 1024 * 1024;
pub const SNDBUF_LIMIT: usize = 4 * 1024 * 1024;
/// The window shift offered: enough for [`RCVBUF_LIMIT`], 7 as on Linux.
const WINDOW_SHIFT: u8 = 7;
const INITIAL_RTO: Duration = Duration::from_secs(1);
/// Linux's `TCP_RTO_MIN` and `TCP_RTO_MAX`.
const MIN_RTO: Duration = Duration::from_millis(200);
const MAX_RTO: Duration = Duration::from_secs(120);
/// Retransmissions before giving up: Linux's `tcp_retries2` for data and
/// `tcp_syn_retries` for the handshake.
const MAX_RETRIES: u32 = 15;
const SYN_RETRIES: u32 = 6;
/// Duplicate acknowledgements that start fast retransmit.
const DUP_THRESHOLD: u32 = 3;
/// The longest a receiver may delay an acknowledgement, which a probe
/// waits for when one segment is in flight (RFC 8985's WCDelAckT, Linux's
/// `TCP_RTO_MIN` there).
const WORST_DELAYED_ACK: Duration = Duration::from_millis(200);
/// The least time before a probe (Linux's `TCP_TIMEOUT_MIN`, 2 ms).
const MIN_PROBE: Duration = Duration::from_millis(2);
/// Linux's `TCP_DELACK_MIN`.
const DELAYED_ACK: Duration = Duration::from_millis(40);
/// Acknowledgements sent at once when data starts to flow (Linux's
/// `TCP_MAX_QUICKACKS`).
const QUICK_ACKS: u32 = 16;
/// How long `TIME_WAIT` lasts unless the stack says otherwise: twice a
/// maximum segment lifetime of 30 s, Linux's `TCP_TIMEWAIT_LEN`.
pub const TIME_WAIT: Duration = Duration::from_secs(60);
/// The room a timestamp option takes in every segment (Linux's
/// `TCPOLEN_TSTAMP_ALIGNED`).
const TIMESTAMP_ROOM: usize = 12;
/// How long a peer's timestamp stays the one later ones are held to
/// (RFC 7323 5.5, Linux's `TCP_PAWS_24DAYS`).
/// How long a connection stays in `TIME_WAIT` before `tw_reuse` lets a
/// new one take its quad (Linux's `tcp_tw_reuse_delay`, in ms there).
const TW_REUSE_DELAY: Duration = Duration::from_secs(1);
const PAWS_IDLE: Duration = Duration::from_secs(24 * 24 * 3600);

/// The segment size assumed when the peer does not say.
pub const DEFAULT_MSS: usize = 536;
/// The bounds of `TCP_MAXSEG` (Linux's `TCP_MIN_MSS` and
/// `MAX_TCP_WINDOW`).
pub const MIN_MSS: usize = 88;
pub const MAX_MSS: usize = 32767;

/// What a socket's options make of its connections.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Options {
    /// `TCP_NODELAY`: no Nagle.
    pub nodelay: bool,
    /// `TCP_CORK`: only full segments go until it is taken off.
    pub cork: bool,
    /// `SO_KEEPALIVE`, and `TCP_KEEPIDLE`, `TCP_KEEPINTVL`, `TCP_KEEPCNT`.
    pub keepalive: bool,
    pub keep_idle: Duration,
    pub keep_interval: Duration,
    pub keep_count: u32,
    /// `SO_RCVBUF` and `SO_SNDBUF`, as `getsockopt` reports them.
    pub rcv_buf: usize,
    pub snd_buf: usize,
    /// `TCP_MAXSEG`: the most the connection's segments carry.
    pub max_seg: Option<usize>,
    /// Offer and answer timestamps (Linux's `net.ipv4.tcp_timestamps`).
    pub timestamps: bool,
    /// ECN (RFC 3168), as Linux's `net.ipv4.tcp_ecn`: 0 never, 1 asked
    /// for on our connections and agreed to, 2 agreed to when asked.
    pub ecn: u8,
    /// `SO_RCVBUF` or `SO_SNDBUF` was set: that buffer stays as asked
    /// (Linux's `SOCK_RCVBUF_LOCK` and `SOCK_SNDBUF_LOCK`).
    pub rcv_locked: bool,
    pub snd_locked: bool,
    /// How far the buffers grow by themselves (`tcp_rmem[2]`,
    /// `tcp_wmem[2]`), and whether the receive buffer does
    /// (`tcp_moderate_rcvbuf`).
    pub rcv_buf_limit: usize,
    pub snd_buf_limit: usize,
    pub moderate_rcvbuf: bool,
    /// `TCP_USER_TIMEOUT`: how long sent data may go unacknowledged, or
    /// a closed window unopened, before the connection gives up; zero
    /// leaves that to the retry counts.
    pub user_timeout: Duration,
    /// `SO_LINGER`: on, for how long `close` waits for what was sent to
    /// be acknowledged; on for no time, `close` resets the connection.
    pub linger: Option<Duration>,
    /// Whether a new connection may take over its quad from one in
    /// `TIME_WAIT`, as Linux's `net.ipv4.tcp_tw_reuse`: 0 never, 1 yes,
    /// 2 on loopback only. Timestamps must tell the two apart.
    pub tw_reuse: u8,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            nodelay: false,
            cork: false,
            keepalive: false,
            keep_idle: Duration::from_secs(7200),
            keep_interval: Duration::from_secs(75),
            keep_count: 9,
            rcv_buf: DEFAULT_BUFFER,
            snd_buf: DEFAULT_BUFFER,
            max_seg: None,
            timestamps: true,
            ecn: 2,
            tw_reuse: 2,
            rcv_locked: false,
            snd_locked: false,
            rcv_buf_limit: RCVBUF_LIMIT,
            snd_buf_limit: SNDBUF_LIMIT,
            moderate_rcvbuf: true,
            user_timeout: Duration::ZERO,
            linger: None,
        }
    }
}

/// The buffer `SO_RCVBUF` or `SO_SNDBUF` with `value` gives, as Linux
/// gives it: doubled, within bounds.
pub fn buffer_size(value: i32, minimum: usize) -> usize {
    let value = usize::try_from(value.max(0)).unwrap_or(0);
    (value.min(MAX_BUFFER / 2) * 2).max(minimum)
}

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

/// The later of two times: the clock a connection keeps never goes back.
fn latest_time(a: Duration, b: Duration) -> Duration {
    a.max(b)
}

/// The later of two sequence numbers.
fn latest(a: u32, b: u32) -> u32 {
    if before(a, b) { b } else { a }
}

/// A connection as `TCP_INFO` tells it (Linux's `struct tcp_info`, by
/// its field names): times in microseconds, the windows and thresholds
/// in segments, as Linux gives them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Info {
    /// Linux's numbering of the states (`TCP_ESTABLISHED` is 1).
    pub state: u8,
    /// Open, disorder, CWR, recovery or loss: 0 to 4.
    pub ca_state: u8,
    pub retransmits: u8,
    pub probes: u8,
    pub backoff: u8,
    /// `TCPI_OPT_*`: timestamps 1, SACK 2, window scaling 4, ECN 8, ECT
    /// seen 16.
    pub options: u8,
    pub snd_wscale: u8,
    pub rcv_wscale: u8,
    pub rto: u32,
    pub ato: u32,
    pub snd_mss: u32,
    pub rcv_mss: u32,
    pub unacked: u32,
    pub sacked: u32,
    pub lost: u32,
    pub retrans: u32,
    /// Milliseconds since.
    pub last_data_sent: u32,
    pub last_data_recv: u32,
    pub last_ack_recv: u32,
    pub pmtu: u32,
    pub rcv_ssthresh: u32,
    pub rtt: u32,
    pub rttvar: u32,
    pub snd_ssthresh: u32,
    pub snd_cwnd: u32,
    pub advmss: u32,
    pub reordering: u32,
    pub rcv_rtt: u32,
    pub rcv_space: u32,
    pub total_retrans: u32,
    /// Bytes a second.
    pub pacing_rate: u64,
    pub max_pacing_rate: u64,
    pub bytes_acked: u64,
    pub bytes_received: u64,
    pub segs_out: u32,
    pub segs_in: u32,
    pub notsent_bytes: u32,
    pub min_rtt: u32,
    pub data_segs_in: u32,
    pub data_segs_out: u32,
    pub delivered: u32,
    pub delivered_ce: u32,
    pub bytes_sent: u64,
    pub bytes_retrans: u64,
    pub dsack_dups: u32,
    pub reord_seen: u32,
    pub rcv_ooopack: u32,
    pub snd_wnd: u32,
    pub rcv_wnd: u32,
    pub total_rto: u16,
    pub total_rto_recoveries: u16,
    /// Milliseconds.
    pub total_rto_time: u32,
    pub received_ce: u32,
    /// `TCPI_ECN_MODE_*`: none 0, RFC 3168 1, being agreed 3.
    pub ecn_mode: u8,
}

/// Linux's `TCP_INFINITE_SSTHRESH`, and its `~0U` for a minimum round
/// trip not yet measured.
pub const INFINITE_SSTHRESH: u32 = 0x7fff_ffff;
const NO_RTT: u32 = u32::MAX;

impl Info {
    /// A TCP socket with no connection: what Linux's fresh socket says,
    /// in `state` (`TCP_CLOSE`, or `TCP_LISTEN` with `backlog` waiting
    /// of `most`).
    pub fn unconnected(listening: Option<(u32, u32)>) -> Info {
        let mut info = Info {
            state: if listening.is_some() { 10 } else { 7 },
            reordering: DUP_THRESHOLD,
            snd_cwnd: 10,
            pacing_rate: u64::MAX,
            max_pacing_rate: u64::MAX,
            ..Info::default()
        };
        if let Some((waiting, most)) = listening {
            info.unacked = waiting;
            info.sacked = most;
            return info;
        }
        info.rto = INITIAL_RTO.as_micros() as u32;
        info.snd_mss = DEFAULT_MSS as u32;
        info.snd_ssthresh = INFINITE_SSTHRESH;
        info.min_rtt = NO_RTT;
        info
    }
}

/// A segment in flight, for RACK.
#[derive(Clone, Copy, Debug)]
struct Xmit {
    start: u32,
    end: u32,
    sent: Duration,
    /// When it was sent, among all sendings: Linux tells them apart by a
    /// microsecond clock and the end sequence number, which puts a
    /// retransmission before data sent earlier in the same tick; a count
    /// never does.
    order: u64,
    again: bool,
}

/// Counts and times for `TCP_INFO`, as Linux keeps them.
#[derive(Clone, Copy, Debug, Default)]
struct Stats {
    segs_in: u32,
    segs_out: u32,
    data_segs_in: u32,
    data_segs_out: u32,
    bytes_sent: u64,
    bytes_retrans: u64,
    bytes_acked: u64,
    bytes_received: u64,
    delivered: u32,
    delivered_ce: u32,
    received_ce: u32,
    dsack_dups: u32,
    reord_seen: u32,
    rcv_ooopack: u32,
    rto_recoveries: u16,
    rto_time: Duration,
    /// A recovery by the retransmission timer under way since then.
    rto_since: Option<Duration>,
    ect_seen: bool,
    /// The segment size our `SYN` announced.
    advmss: u32,
    last_data_sent: Duration,
    last_data_recv: Duration,
    last_ack_recv: Duration,
}

pub struct Tcb {
    pub state: State,
    pub local_port: u16,
    pub remote_port: u16,
    options: Options,
    iss: u32,
    snd_una: u32,
    snd_nxt: u32,
    /// The highest sequence number sent: `snd_nxt` goes back to `snd_una`
    /// after a timeout, while acknowledgements may still come up to here.
    snd_max: u32,
    /// The end of the last segment sent shorter than the MSS (Linux's
    /// `snd_sml`, for Minshall's Nagle).
    snd_sml: u32,
    snd_wnd: u32,
    /// The largest window the peer has offered.
    max_wnd: u32,
    /// The segment and acknowledgement that last set `snd_wnd` (RFC 9293's
    /// SND.WL1 and SND.WL2).
    snd_wl1: u32,
    snd_wl2: u32,
    /// The peer's window shift, and ours; 0 unless both ends offered one.
    snd_shift: u8,
    rcv_shift: u8,
    /// Both ends offered selective acknowledgements.
    sack_ok: bool,
    /// Both ends offered timestamps (RFC 7323).
    ts_ok: bool,
    /// The peer's latest timestamp, which ours echo, and when it came.
    ts_recent: u32,
    ts_recent_stamp: Duration,
    /// Added to the clock for our timestamps, so that they say nothing
    /// about when the machine started (Linux's `ts_offset`).
    ts_offset: u32,
    /// The time of the latest call that said what time it is.
    clock: Duration,
    /// `rcv_nxt` when a window was last advertised (Linux's `rcv_wup`,
    /// RFC 7323's Last.ACK.sent).
    rcv_wup: u32,
    rcv_nxt: u32,
    /// The right edge of the window last advertised, which never moves
    /// left.
    rcv_adv: u32,
    /// The largest segment received so far (Linux's `rcv_mss`).
    rcv_mss: usize,
    mss: usize,
    /// Bytes from `snd_una` on: sent and not acknowledged, then unsent.
    send: Bytes,
    recv: Bytes,
    /// Data beyond `rcv_nxt`: blocks in sequence order, apart, inside the
    /// window.
    out_of_order: Vec<(u32, Bytes)>,
    /// The sequence number of a `FIN` that came beyond `rcv_nxt`.
    out_of_order_fin: Option<u32>,
    /// Where the latest out-of-order segment went: its block is the first
    /// SACK block.
    latest_block: Option<u32>,
    /// Data that arrived again, for the next acknowledgement's first SACK
    /// block (a D-SACK, RFC 2883).
    dsack: Option<(u32, u32)>,
    /// The window and threshold before the latest cut, while it may yet
    /// turn out to have been for nothing, and the segments sent again
    /// since that the peer has not reported twice (Linux's `undo_marker`,
    /// `prior_cwnd`, `prior_ssthresh` and `undo_retrans`).
    undo: Option<(u32, usize, usize)>,
    undo_retrans: u32,
    /// What the peer said it holds beyond `snd_una`: blocks in order,
    /// apart.
    scoreboard: Vec<(u32, u32)>,
    /// The application has shut down sending.
    fin_queued: bool,
    /// The sequence number our `FIN` takes, once it has one.
    fin_seq: Option<u32>,
    fin_received: bool,
    srtt: Option<Duration>,
    rttvar: Duration,
    rto: Duration,
    /// The end of the segment being timed, and when it went.
    timing: Option<(u32, Duration)>,
    rto_at: Option<Duration>,
    retries: u32,
    time_wait: Duration,
    time_wait_until: Option<Duration>,
    cwnd: usize,
    ssthresh: usize,
    dupacks: u32,
    /// In fast recovery until this is acknowledged (RFC 6582's `recover`).
    recovery: Option<u32>,
    /// Fast recovery starts only when acknowledgements pass this.
    recover: u32,
    /// The highest sequence number retransmitted in this recovery (RFC
    /// 6675's HighRxt).
    high_rxt: u32,
    /// The recovery point of the recovery whose rescue retransmission was
    /// sent (RFC 6675's RescueRxt).
    rescue_rxt: Option<u32>,
    /// RACK (RFC 8985): the segments in flight, in order, each with when
    /// it last went and whether it went more than once.
    xmits: VecDeque<Xmit>,
    /// The send time and order of the most recently sent segment the
    /// peer has, and the round trip it took (RACK.xmit_ts, RACK.end_seq,
    /// RACK.rtt).
    rack: Option<(Duration, u64)>,
    sendings: u64,
    rack_rtt: Duration,
    min_rtt: Option<Duration>,
    /// Segments arrived out of the order they were sent in, and how far
    /// D-SACKs have widened the reordering window.
    reordering_seen: bool,
    reo_wnd_mult: u32,
    /// Data sent once below this is lost, by RACK.
    rack_lost: u32,
    /// When RACK's reordering timer runs out.
    rack_at: Option<Duration>,
    /// Tail loss probe (RFC 8985 7): when the probe goes, and while one is
    /// unanswered, the end of what was sent with it and whether it was
    /// sent again (Linux's `tlp_high_seq` and `tlp_retrans`).
    pto_at: Option<Duration>,
    tlp_high: Option<(u32, bool)>,
    /// ECN was agreed on the handshake (asked for, until the peer says).
    ecn_ok: bool,
    /// Congestion was experienced on the way here: every acknowledgement
    /// says so (ECE) until the peer's CWR.
    ece_pending: bool,
    /// The window was cut: the next new data says so (CWR).
    cwr_pending: bool,
    /// After a cut for ECE, none again until this is acknowledged: one a
    /// window (Linux's CWR state).
    cwr_high: Option<u32>,
    /// Bytes the reader has taken, all told.
    copied: u64,
    /// What `TCP_INFO` counts.
    stats: Stats,
    /// When the oldest data that had to go again first went (Linux's
    /// `retrans_stamp`), and when probing a closed window began
    /// (`icsk_probes_tstamp`): what `TCP_USER_TIMEOUT` counts from.
    retrans_stamp: Option<Duration>,
    probe_stamp: Option<Duration>,
    /// A short segment held back by a cork or `MSG_MORE`, with nothing in
    /// flight, goes anyway then: Linux's probe timer, which makes the
    /// cork's 200 ms ceiling.
    push_at: Option<Duration>,
    /// Receive buffer autotuning (Linux's `rcvq_space`): what the reader
    /// took in the last round trip measured, and where and when the one
    /// being measured began.
    rcv_space: usize,
    rcv_space_copied: u64,
    rcv_space_time: Duration,
    /// The round trip as the receiver sees it (Linux's `rcv_rtt_est`),
    /// and, without timestamps, the sequence number a window from where
    /// it was last measured and when that was.
    rcv_rtt: Option<Duration>,
    rcv_rtt_seq: u32,
    rcv_rtt_time: Option<Duration>,
    /// Data received and not yet acknowledged, and when the delayed
    /// acknowledgement goes.
    unacked: usize,
    ack_at: Option<Duration>,
    quick_acks: u32,
    last_data: Option<Duration>,
    /// When anything last came from the peer, and keepalive probes sent
    /// since.
    last_heard: Duration,
    probes: u32,
    /// Segments sent again, retransmission timeouts, and window cuts
    /// undone.
    retransmitted: u64,
    timeouts: u64,
    undone: u64,
    /// Why the connection ended, if it did not end well.
    pub error: Option<Errno>,
}

impl Tcb {
    fn new(
        local_port: u16,
        remote_port: u16,
        iss: u32,
        mss: usize,
        options: &Options,
        now: Duration,
    ) -> Tcb {
        let mss = options.max_seg.map_or(mss, |max| mss.min(max)).max(64);
        Tcb {
            state: State::Closed,
            local_port,
            remote_port,
            options: *options,
            iss,
            snd_una: iss,
            snd_nxt: iss.wrapping_add(1),
            snd_max: iss.wrapping_add(1),
            snd_sml: iss,
            snd_wnd: 0,
            max_wnd: 0,
            snd_wl1: 0,
            snd_wl2: iss,
            snd_shift: 0,
            rcv_shift: 0,
            sack_ok: false,
            ts_ok: false,
            ts_recent: 0,
            ts_recent_stamp: now,
            // From the initial sequence number, which the stack makes
            // unpredictable: no clock of its own.
            ts_offset: iss.rotate_left(16) ^ 0x5bd1_e995,
            clock: now,
            rcv_wup: 0,
            rcv_nxt: 0,
            rcv_adv: 0,
            rcv_mss: mss.min(DEFAULT_MSS),
            mss,
            send: Bytes::new(),
            recv: Bytes::new(),
            out_of_order: Vec::new(),
            out_of_order_fin: None,
            latest_block: None,
            dsack: None,
            undo: None,
            undo_retrans: 0,
            scoreboard: Vec::new(),
            fin_queued: false,
            fin_seq: None,
            fin_received: false,
            srtt: None,
            rttvar: Duration::ZERO,
            rto: INITIAL_RTO,
            timing: Some((iss.wrapping_add(1), now)),
            rto_at: None,
            retries: 0,
            time_wait: TIME_WAIT,
            time_wait_until: None,
            cwnd: 10 * mss,
            ssthresh: usize::MAX,
            dupacks: 0,
            recovery: None,
            recover: iss,
            high_rxt: iss,
            rescue_rxt: None,
            xmits: VecDeque::new(),
            rack: None,
            sendings: 0,
            rack_rtt: Duration::ZERO,
            min_rtt: None,
            reordering_seen: false,
            reo_wnd_mult: 1,
            rack_lost: iss,
            rack_at: None,
            pto_at: None,
            tlp_high: None,
            ecn_ok: false,
            ece_pending: false,
            cwr_pending: false,
            cwr_high: None,
            copied: 0,
            stats: Stats::default(),
            retrans_stamp: None,
            probe_stamp: None,
            push_at: None,
            rcv_space: 0,
            rcv_space_copied: 0,
            rcv_space_time: now,
            rcv_rtt: None,
            rcv_rtt_seq: 0,
            rcv_rtt_time: None,
            unacked: 0,
            ack_at: None,
            quick_acks: QUICK_ACKS,
            last_data: None,
            last_heard: now,
            probes: 0,
            retransmitted: 0,
            timeouts: 0,
            undone: 0,
            error: None,
        }
    }

    /// Open a connection: the `SYN` to send.
    pub fn connect(
        local_port: u16,
        remote_port: u16,
        iss: u32,
        mss: usize,
        options: &Options,
        now: Duration,
    ) -> (Tcb, Segment) {
        let mut tcb = Tcb::new(local_port, remote_port, iss, mss, options, now);
        tcb.state = State::SynSent;
        tcb.ecn_ok = options.ecn == 1;
        tcb.rto_at = Some(now + tcb.rto);
        tcb.retrans_stamp = Some(now);
        let syn = tcb.syn(true, true);
        (tcb, syn)
    }

    /// Answer a `SYN` that reached a listening port: the `SYN`-`ACK`.
    pub fn accept(
        local_port: u16,
        syn: &Segment,
        iss: u32,
        mss: usize,
        options: &Options,
        now: Duration,
    ) -> (Tcb, Segment) {
        let mut tcb = Tcb::new(local_port, syn.source_port, iss, mss, options, now);
        tcb.state = State::SynReceived;
        tcb.rcv_nxt = syn.seq.wrapping_add(1);
        tcb.rcv_wup = tcb.rcv_nxt;
        tcb.peer_options(syn);
        // An ECN setup SYN has both flags (RFC 3168 6.1.1).
        tcb.ecn_ok = options.ecn != 0 && syn.has(ECE) && syn.has(CWR);
        tcb.rto_at = Some(now + tcb.rto);
        tcb.retrans_stamp = Some(now);
        let syn_ack = tcb.syn(syn.window_scale.is_some(), syn.sack_permitted);
        (tcb, syn_ack)
    }

    /// What the peer's `SYN` or `SYN`-`ACK` says: its window, segment size,
    /// window shift and whether it takes SACK.
    fn peer_options(&mut self, syn: &Segment) {
        self.snd_wnd = u32::from(syn.window);
        self.max_wnd = self.snd_wnd;
        self.snd_wl1 = syn.seq;
        self.snd_wl2 = syn.ack;
        if let Some(mss) = syn.mss {
            self.mss = self.mss.min(usize::from(mss).max(64));
        } else {
            self.mss = self.mss.min(DEFAULT_MSS);
        }
        self.rcv_mss = self.mss.min(DEFAULT_MSS);
        self.cwnd = 10 * self.mss;
        if let Some(shift) = syn.window_scale {
            self.snd_shift = shift;
            self.rcv_shift = WINDOW_SHIFT;
        }
        self.sack_ok = syn.sack_permitted;
        // We offer timestamps on every SYN, and answer them on a SYN-ACK
        // only when offered.
        if let Some((value, _)) = syn.timestamp.filter(|_| self.options.timestamps) {
            self.ts_ok = true;
            self.ts_recent = value;
            self.ts_recent_stamp = self.clock;
            // Every segment carries one, so a segment's data has that much
            // less room (Linux's `mss_cache`).
            self.mss = self.mss.saturating_sub(TIMESTAMP_ROOM).max(64);
            self.rcv_mss = self.mss.min(DEFAULT_MSS);
            self.cwnd = 10 * self.mss;
        }
        // What the reader is first expected to take in a round trip
        // (Linux's `tcp_init_buffer_space`).
        self.rcv_space = self.options.rcv_buf.min(10 * self.mss);
        self.rcv_space_time = self.clock;
    }

    /// The receiver's round trip (Linux's `tcp_rcv_rtt_measure` and
    /// `tcp_rcv_rtt_measure_ts`): with timestamps, from the echo on a
    /// full segment, smoothed; without, the time a window takes to come,
    /// at least one round trip, the least kept.
    fn measure_rcv_rtt(&mut self, segment: &Segment, now: Duration) {
        if self.ts_ok {
            let Some((_, echo)) = self.peer_timestamp(segment) else {
                return;
            };
            if segment.payload.len() < self.rcv_mss || echo == 0 {
                return;
            }
            let ms = self.ts_value().wrapping_sub(echo);
            if ms > 1 << 30 {
                return;
            }
            let sample = Duration::from_millis(u64::from(ms.max(1)));
            self.rcv_rtt = Some(match self.rcv_rtt {
                Some(rtt) => (rtt * 7 + sample) / 8,
                None => sample,
            });
            return;
        }
        if let Some(time) = self.rcv_rtt_time {
            if before(self.rcv_nxt, self.rcv_rtt_seq) {
                return;
            }
            let sample = now.saturating_sub(time);
            if !sample.is_zero() {
                self.rcv_rtt = Some(self.rcv_rtt.map_or(sample, |rtt| rtt.min(sample)));
            }
        }
        self.rcv_rtt_seq = self.rcv_nxt.wrapping_add(self.advertised() as u32);
        self.rcv_rtt_time = Some(now);
    }

    /// Once a round trip, grow the receive buffer to what the reader
    /// took in it, twice over and more if that is growing (Linux's
    /// `tcp_rcv_space_adjust`): enough for the sender to keep sending
    /// while the reader catches up, and no more.
    fn rcv_space_adjust(&mut self) {
        let Some(rtt) = self.rcv_rtt else {
            return;
        };
        if self.clock.saturating_sub(self.rcv_space_time) < rtt {
            return;
        }
        let copied = (self.copied - self.rcv_space_copied) as usize;
        let space = self.rcv_space.max(1);
        if copied > space {
            if self.options.moderate_rcvbuf && !self.options.rcv_locked {
                let window = 2 * copied + 16 * self.mss;
                let grow = window * (copied - space) / space;
                let buffer = (window + 2 * grow).min(self.options.rcv_buf_limit);
                self.options.rcv_buf = self.options.rcv_buf.max(buffer);
            }
            self.rcv_space = copied;
        }
        self.rcv_space_copied = self.copied;
        self.rcv_space_time = self.clock;
    }

    /// The send buffer holds twice the congestion window, at least ten
    /// segments' worth, while the window is not full (Linux's
    /// `tcp_sndbuf_expand`): what recovery needs to keep sending.
    fn expand_send_buffer(&mut self) {
        if self.options.snd_locked || self.data_in_flight() >= self.cwnd {
            return;
        }
        let want = 2 * self.cwnd.max(10 * self.mss);
        let buffer = want.min(self.options.snd_buf_limit);
        self.options.snd_buf = self.options.snd_buf.max(buffer);
    }

    /// Our clock as the timestamp option carries it: milliseconds.
    fn ts_value(&self) -> u32 {
        (self.clock.as_millis() as u32).wrapping_add(self.ts_offset)
    }

    /// The peer's timestamp on `segment`, if it is one held to RFC 7323's
    /// rules.
    fn peer_timestamp(&self, segment: &Segment) -> Option<(u32, u32)> {
        segment.timestamp.filter(|_| self.ts_ok)
    }

    /// PAWS (RFC 7323 5.3): `segment` is an old duplicate, its timestamp
    /// older than the latest. A reset is never one (Linux takes it
    /// anyway), and a timestamp that has stood for 24 days no longer
    /// counts.
    fn paws_rejects(&self, segment: &Segment) -> bool {
        !segment.has(RST)
            && self.peer_timestamp(segment).is_some_and(|(value, _)| {
                before(value, self.ts_recent)
                    && self.clock.saturating_sub(self.ts_recent_stamp) < PAWS_IDLE
            })
    }

    /// Keep the peer's timestamp if `segment` is the one RFC 7323 4.3
    /// says to: not older than the latest, and not beyond what our last
    /// acknowledgement asked for (so a delayed acknowledgement echoes
    /// the earliest of the segments it covers).
    fn take_timestamp(&mut self, segment: &Segment) {
        if let Some((value, _)) = self.peer_timestamp(segment)
            && at_or_before(segment.seq, self.rcv_wup)
            && at_or_before(self.ts_recent, value)
        {
            self.ts_recent = value;
            self.ts_recent_stamp = self.clock;
        }
    }

    /// What the receive buffer has room for.
    fn free(&self) -> usize {
        self.options.rcv_buf.saturating_sub(self.recv.len())
    }

    /// The window still open at the last advertisement.
    fn advertised(&self) -> usize {
        if before(self.rcv_nxt, self.rcv_adv) {
            self.rcv_adv.wrapping_sub(self.rcv_nxt) as usize
        } else {
            0
        }
    }

    /// The window to advertise now, as the field carries it, and where its
    /// right edge is. The edge never moves left (RFC 9293), and moves
    /// right only by a segment or half the buffer at a time, so that the
    /// peer does not send in dribs (RFC 1122's receiver SWS avoidance).
    fn window(&self) -> (u16, u32) {
        let open = self.advertised();
        let free = self.free();
        let step = (self.options.rcv_buf / 2).min(self.rcv_mss).max(1);
        let mut window = if free < open || free - open < step {
            open
        } else {
            free
        };
        window = window.min(usize::from(u16::MAX) << self.rcv_shift);
        let mut field = window >> self.rcv_shift;
        if field << self.rcv_shift < open {
            field += 1;
        }
        let field = field.min(usize::from(u16::MAX));
        let edge = self.rcv_nxt.wrapping_add((field << self.rcv_shift) as u32);
        (field as u16, latest(edge, self.rcv_adv))
    }

    /// A segment of this connection; one that acknowledges carries the
    /// window and SACK blocks, and takes the place of any acknowledgement
    /// that was waiting.
    fn segment(&mut self, seq: u32, flags: u8, payload: Vec<u8>) -> Segment {
        self.stats.segs_out = self.stats.segs_out.wrapping_add(1);
        if !payload.is_empty() {
            self.stats.data_segs_out = self.stats.data_segs_out.wrapping_add(1);
            self.stats.bytes_sent += payload.len() as u64;
            self.stats.last_data_sent = self.clock;
        }
        let (window, edge) = self.window();
        let mut segment = Segment {
            source_port: self.local_port,
            destination_port: self.remote_port,
            seq,
            flags,
            window,
            payload,
            timestamp: self.ts_ok.then(|| (self.ts_value(), self.ts_recent)),
            ..Segment::default()
        };
        if flags & ACK != 0 {
            if self.ece_pending {
                segment.flags |= ECE;
            }
            segment.ack = self.rcv_nxt;
            segment.sack = self.sack_blocks();
            self.dsack = None;
            self.rcv_adv = edge;
            self.rcv_wup = self.rcv_nxt;
            self.unacked = 0;
            self.ack_at = None;
        }
        segment
    }

    /// Our `SYN` or `SYN`-`ACK`, offering a window shift and SACK when
    /// asked to. Its window is not scaled.
    fn syn(&mut self, scale: bool, sack: bool) -> Segment {
        let flags = if self.state == State::SynReceived {
            SYN | ACK
        } else {
            SYN
        };
        let mut syn = self.segment(self.iss, flags, Vec::new());
        let window = self.free().min(usize::from(u16::MAX));
        syn.window = window as u16;
        self.rcv_adv = self.rcv_nxt.wrapping_add(window as u32);
        // What we take, options aside (Linux's `tcp_advertise_mss`): a
        // timestamp's room is not the peer's business.
        let advertised = self.mss + if self.ts_ok { TIMESTAMP_ROOM } else { 0 };
        syn.mss = Some(advertised.min(usize::from(u16::MAX)) as u16);
        self.stats.advmss = advertised.min(usize::from(u16::MAX)) as u32;
        syn.window_scale = scale.then_some(WINDOW_SHIFT);
        syn.sack_permitted = sack;
        // Offered on our SYN, answered on a SYN-ACK when offered.
        if (self.state == State::SynSent && self.options.timestamps) || self.ts_ok {
            syn.timestamp = Some((self.ts_value(), self.ts_recent));
        }
        // ECN is asked for on the first SYN only, in case a box on the way
        // drops SYNs that ask (Linux's `tcp_ecn_fallback`), and agreed to
        // with ECE alone.
        if self.state == State::SynSent && self.retries > 0 {
            self.ecn_ok = false;
        }
        if self.ecn_ok {
            syn.flags |= if self.state == State::SynSent {
                ECE | CWR
            } else {
                ECE
            };
        }
        syn
    }

    /// New data goes ECN-capable, with CWR if the window was cut since;
    /// retransmissions, acknowledgements and probes never do (RFC 3168
    /// 6.1.5 and 6.1.6, Linux's `tcp_ecn_send`).
    fn mark_new_data(&mut self, segment: &mut Segment) {
        if self.ecn_ok {
            segment.ecn = ECT0;
            if core::mem::take(&mut self.cwr_pending) {
                segment.flags |= CWR;
            }
        }
    }

    /// The window is cut: with ECN, the peer hears of it.
    fn queue_cwr(&mut self) {
        self.cwr_pending = self.ecn_ok;
    }

    /// The peer saw congestion on the way (ECE): the window is cut as for
    /// a loss, once a window, and never undone (Linux's `tcp_enter_cwr`).
    fn congestion_echoed(&mut self) {
        let cutting = self.recovery.is_none()
            && self
                .cwr_high
                .is_none_or(|high| at_or_before(high, self.snd_una));
        if !cutting {
            return;
        }
        self.ssthresh = (self.cwnd / 2).max(2 * self.mss);
        self.cwnd = self.ssthresh;
        self.undo = None;
        self.cwr_high = Some(self.snd_nxt);
        self.queue_cwr();
    }

    fn ack(&mut self) -> Segment {
        self.segment(self.snd_nxt, ACK, Vec::new())
    }

    /// The SACK blocks to send: the block of the latest out-of-order
    /// segment first, then the others in order (RFC 2018).
    fn sack_blocks(&self) -> Vec<(u32, u32)> {
        if !self.sack_ok {
            return Vec::new();
        }
        // A duplicate goes first, once (RFC 2883 4).
        let dsack = self.dsack.into_iter();
        if self.out_of_order.is_empty() {
            return dsack.collect();
        }
        let blocks = self
            .out_of_order
            .iter()
            .map(|(start, data)| (*start, start.wrapping_add(data.len() as u32)));
        let latest = self.latest_block.and_then(|seq| {
            blocks
                .clone()
                .find(|&(start, end)| at_or_before(start, seq) && before(seq, end))
        });
        dsack
            .chain(latest)
            .chain(blocks.filter(|&block| Some(block) != latest))
            .take(MAX_SACK_BLOCKS)
            .collect()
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
        self.send = Bytes::new();
        self.out_of_order.clear();
        self.scoreboard.clear();
        self.rto_at = None;
        self.ack_at = None;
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
        self.recv = Bytes::new();
        self.out_of_order = Vec::new();
        self.send.trim();
    }

    /// How long `TIME_WAIT` lasts; the stack shortens it on loopback,
    /// where nothing lingers in the network.
    pub fn set_time_wait(&mut self, time_wait: Duration) {
        self.time_wait = time_wait;
    }

    /// A new connection may take this one's quad: it is in `TIME_WAIT`
    /// with timestamps, so the peer's PAWS tells an old duplicate from
    /// the new connection's segments, and either the port was bound by
    /// hand (`bound`) or `tw_reuse` allows it and `TIME_WAIT` has lasted
    /// a second (Linux's `tcp_twsk_unique` and `tcp_tw_reuse_delay`).
    /// The sequence number to start at, past anything this one sent and
    /// a full window more.
    pub fn time_wait_successor(
        &self,
        tw_reuse: u8,
        loopback: bool,
        bound: bool,
        now: Duration,
    ) -> Option<u32> {
        let entered = self.time_wait_until?.checked_sub(self.time_wait)?;
        let allowed = match tw_reuse {
            1 => true,
            2 => loopback,
            _ => false,
        };
        let waited = now > entered + TW_REUSE_DELAY;
        if self.state != State::TimeWait || !self.ts_ok || !(bound || allowed && waited) {
            return None;
        }
        let iss = self.snd_nxt.wrapping_add(65535 + 2);
        Some(if iss == 0 { 1 } else { iss })
    }

    fn enter_time_wait(&mut self, now: Duration) {
        self.send = Bytes::new();
        self.state = State::TimeWait;
        self.rto_at = None;
        self.time_wait_until = Some(now + self.time_wait);
    }

    pub fn options(&self) -> Options {
        self.options
    }

    /// The segment size in use (`TCP_MAXSEG` reads it).
    pub fn mss(&self) -> usize {
        self.mss
    }

    /// Change the options of a connection. Taking off Nagle or the cork
    /// sends what they held back, as on Linux.
    pub fn set_options(&mut self, options: Options, now: Duration) -> Vec<Segment> {
        self.clock = latest_time(self.clock, now);
        let pushed =
            (options.nodelay && !self.options.nodelay) || (self.options.cork && !options.cork);
        if options.keepalive && !self.options.keepalive {
            self.probes = 0;
        }
        self.options = options;
        if pushed { self.output(now) } else { Vec::new() }
    }

    /// Bytes sent and not acknowledged, `FIN` aside.
    fn data_in_flight(&self) -> usize {
        (self.snd_nxt.wrapping_sub(self.snd_una) as usize)
            .saturating_sub(usize::from(self.fin_sent()))
    }

    /// The bytes the peer holds in `[from, to)` by its SACK blocks.
    fn sacked(&self, from: u32, to: u32) -> usize {
        self.scoreboard
            .iter()
            .map(|&(start, end)| {
                let start = latest(start, from);
                let end = if before(end, to) { end } else { to };
                if before(start, end) {
                    end.wrapping_sub(start) as usize
                } else {
                    0
                }
            })
            .sum()
    }

    /// Below this, a byte the peer does not hold is lost: more than
    /// `DUP_THRESHOLD - 1` segments' worth arrived beyond it (RFC 6675's
    /// IsLost).
    fn lost_below(&self) -> u32 {
        // And below what RACK found lost.
        let rack =
            if before(self.snd_una, self.rack_lost) && at_or_before(self.rack_lost, self.snd_max) {
                self.rack_lost
            } else {
                self.snd_una
            };
        let mut above = 0;
        for &(start, end) in self.scoreboard.iter().rev() {
            above += end.wrapping_sub(start) as usize;
            if above > (DUP_THRESHOLD as usize - 1) * self.mss {
                return latest(start, rack);
            }
        }
        rack
    }

    /// RFC 6675's pipe: bytes thought to be in the network. Those the peer
    /// does not hold and that are not lost, and those retransmitted.
    fn pipe(&self) -> usize {
        let lost = self.lost_below();
        let unsacked = |from: u32, to: u32| {
            if before(from, to) {
                to.wrapping_sub(from) as usize - self.sacked(from, to)
            } else {
                0
            }
        };
        unsacked(lost, self.snd_max) + unsacked(self.snd_una, self.high_rxt)
    }

    /// The next lost piece to retransmit in recovery with SACK (RFC 6675's
    /// NextSeg, first rule): from `high_rxt` on, below what is lost, not
    /// held by the peer.
    fn next_hole(&self) -> Option<(u32, usize)> {
        let lost = self.lost_below();
        let mut at = latest(self.high_rxt, self.snd_una);
        for &(start, end) in &self.scoreboard {
            if !before(at, lost) {
                return None;
            }
            if before(at, start) {
                let until = if before(start, lost) { start } else { lost };
                return Some((at, (until.wrapping_sub(at) as usize).min(self.mss)));
            }
            at = latest(at, end);
        }
        None
    }

    /// The rescue retransmission (RFC 6675's NextSeg, fourth rule): with
    /// no hole to repair and nothing new to send, once a recovery, the
    /// segment that ends with the highest byte the peer does not hold,
    /// if that is above what was sent again. A lost tail then needs no
    /// timeout.
    fn rescue(&self) -> Option<(u32, usize)> {
        if self.recovery.is_none() || self.rescue_rxt == self.recovery {
            return None;
        }
        // The highest byte not held: below the last block, if that reaches
        // the end, or the last byte sent.
        let top = match self.scoreboard.last() {
            Some(&(start, end)) if end == self.snd_max => start,
            _ => self.snd_max,
        };
        // Our FIN takes the last sequence number and is no data.
        let top = match self.fin_seq {
            Some(fin) if top == fin.wrapping_add(1) => fin,
            _ => top,
        };
        if !before(self.high_rxt, top) || !before(self.snd_una, top) {
            return None;
        }
        // The last segment as it went, as Linux sends its last skb again;
        // a full segment back from the top could reach into the one
        // before it.
        let start = self
            .xmits
            .iter()
            .rev()
            .find(|xmit| before(xmit.start, top) && at_or_before(top, xmit.end))
            .map_or(top.wrapping_sub(self.mss as u32), |xmit| xmit.start);
        let start = latest(
            start,
            latest(self.snd_una, top.wrapping_sub(self.mss as u32)),
        );
        let len = top.wrapping_sub(start) as usize;
        Some((start, len))
    }

    /// The segment that sends again what lies at `seq`, at most `len`
    /// bytes of it, with our `FIN` if it reaches it.
    fn resend(&mut self, seq: u32, len: usize) -> Option<Segment> {
        let offset = seq.wrapping_sub(self.snd_una) as usize;
        let fin_out = self.fin_seq.filter(|&fin| before(fin, self.snd_max));
        self.retransmitted += 1;
        self.undo_retrans += u32::from(self.undo.is_some());
        let end = seq.wrapping_add(len as u32);
        // RACK times what went again; a segment the peer holds whole and
        // that a resend only overlaps keeps its first sending, or its
        // SACK would pass for the resend's arrival.
        self.stamp_retransmission();
        let clock = self.clock;
        let order = self.next_sending();
        let held: Vec<bool> = self
            .xmits
            .iter()
            .map(|xmit| {
                self.sacked(xmit.start, xmit.end) >= xmit.end.wrapping_sub(xmit.start) as usize
            })
            .collect();
        for (xmit, held) in self.xmits.iter_mut().zip(held) {
            if before(xmit.start, end) && before(seq, xmit.end) && !held {
                xmit.sent = clock;
                xmit.order = order;
                xmit.again = true;
            }
        }
        if offset < self.send.len() {
            let len = len.min(self.send.len() - offset);
            self.stats.bytes_retrans += len as u64;
            let payload = self.send.copy(offset, len);
            let end = seq.wrapping_add(len as u32);
            let fin = if fin_out == Some(end) { FIN } else { 0 };
            Some(self.segment(seq, ACK | PSH | fin, payload))
        } else if fin_out == Some(seq) {
            Some(self.segment(seq, ACK | FIN, Vec::new()))
        } else {
            None
        }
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
        let sack_recovery = self.recovery.is_some() && self.sack_ok;
        loop {
            let in_flight = if sack_recovery {
                self.pipe()
            } else {
                self.snd_nxt.wrapping_sub(self.snd_una) as usize
            };
            let room = self.cwnd.saturating_sub(in_flight);
            if sack_recovery
                && room >= self.mss
                && let Some((seq, len)) = self.next_hole()
            {
                out.extend(self.resend(seq, len));
                self.high_rxt = seq.wrapping_add(len as u32);
                continue;
            }
            let data_sent = self.data_in_flight();
            let unsent = self.send.len().saturating_sub(data_sent);
            if unsent == 0 {
                if sack_recovery
                    && room >= self.mss
                    && let Some((seq, len)) = self.rescue()
                {
                    out.extend(self.resend(seq, len));
                    self.rescue_rxt = self.recovery;
                }
                break;
            }
            let window_end = self.snd_una.wrapping_add(self.snd_wnd);
            let window = if before(self.snd_nxt, window_end) {
                window_end.wrapping_sub(self.snd_nxt) as usize
            } else {
                0
            };
            let whole = self.mss.min(unsent);
            let len = whole.min(window).min(room);
            if len == 0 {
                break;
            }
            // The sender's silly window avoidance (RFC 1122 4.2.3.4): what
            // the windows would cut waits for the next acknowledgement. A
            // small segment would be acknowledged by itself, make room for
            // one as small, and so on for as long as there is data. A peer
            // whose window is never large gets half of it.
            let worth_it = len == window && window >= self.max_wnd as usize / 2;
            if len < whole && in_flight > 0 && !worth_it {
                break;
            }
            // A short last piece waits: for more data (`MSG_MORE`, the
            // cork), or under Nagle for the short segment in flight to be
            // acknowledged (Minshall's variant, as Linux has it: one short
            // segment at a time, whatever else is in flight). Closing
            // sends it.
            let short = len < self.mss && len == unsent && !self.fin_queued;
            let nagle = !self.options.nodelay
                && before(self.snd_una, self.snd_sml)
                && at_or_before(self.snd_sml, self.snd_nxt);
            let pushed = self.push_at.is_some_and(|at| now >= at);
            if short && (hold || self.options.cork || nagle) && !pushed {
                if self.snd_una == self.snd_max && self.push_at.is_none() {
                    // Linux's `tcp_check_probe_timer`.
                    self.push_at = Some(now + self.rto.max(MIN_RTO));
                }
                break;
            }
            self.push_at = None;
            let payload = self.send.copy(data_sent, len);
            let seq = self.snd_nxt;
            out.push(self.segment(seq, ACK | PSH, payload));
            self.snd_nxt = self.snd_nxt.wrapping_add(len as u32);
            if len < self.mss {
                self.snd_sml = self.snd_nxt;
            }
            // Below `snd_max` it went before: after a timeout, going back.
            if before(seq, self.snd_max) {
                self.stats.bytes_retrans += len as u64;
                self.retransmitted += 1;
                self.undo_retrans += u32::from(self.undo.is_some());
            }
            if !before(seq, self.snd_max) {
                if let Some(mut last) = out.pop() {
                    self.mark_new_data(&mut last);
                    out.push(last);
                }
                let order = self.next_sending();
                self.xmits.push_back(Xmit {
                    start: seq,
                    end: self.snd_nxt,
                    sent: now,
                    order,
                    again: false,
                });
            }
            if before(self.snd_max, self.snd_nxt) {
                // New data: time it if nothing else is timed.
                self.snd_max = self.snd_nxt;
                if self.timing.is_none() {
                    self.timing = Some((self.snd_nxt, now));
                }
            }
        }
        let unsent = self.send.len().saturating_sub(self.data_in_flight());
        if unsent == 0 && self.fin_queued && !self.fin_sent() && !self.fin_acked() {
            let first = self.fin_seq.is_none();
            let seq = self.snd_nxt;
            self.fin_seq = Some(seq);
            out.push(self.segment(seq, FIN | ACK, Vec::new()));
            self.snd_nxt = self.snd_nxt.wrapping_add(1);
            self.snd_max = latest(self.snd_max, self.snd_nxt);
            if first {
                self.state = match self.state {
                    State::Established => State::FinWait1,
                    State::CloseWait => State::LastAck,
                    state => state,
                };
            }
        }
        // Something waits for an acknowledgement, or for a closed window to
        // open: the timer runs. (Data held back by Nagle waits for an
        // acknowledgement; by a cork, for the application or `push_at`.)
        let unsent = self.send.len() > self.data_in_flight();
        let waiting = self.snd_una != self.snd_max || (unsent && self.snd_wnd == 0);
        if waiting && self.rto_at.is_none() {
            self.rto_at = Some(now + self.rto);
        }
        self.arm_probe(now);
        out
    }

    /// Arm the tail loss probe (RFC 8985 7.2, Linux's
    /// `tcp_schedule_loss_probe`): with data in flight, outside recovery
    /// and with no probe unanswered, two round trips from now (and the
    /// longest delayed acknowledgement more for a single segment), at the
    /// latest when the retransmission timer runs out.
    fn arm_probe(&mut self, now: Duration) {
        let in_flight = self.data_in_flight();
        let eligible = self.sack_ok
            && self.recovery.is_none()
            && self.tlp_high.is_none()
            && self.retries == 0
            && in_flight > 0
            && matches!(self.state, State::Established | State::CloseWait);
        let (Some(srtt), true) = (self.srtt, eligible) else {
            self.pto_at = None;
            return;
        };
        let mut pto = srtt * 2 + MIN_PROBE;
        if in_flight <= self.mss {
            pto += WORST_DELAYED_ACK;
        }
        let at = now + pto;
        // No later than the retransmission timer: the probe goes then in
        // its place, and does not back the timer off.
        self.pto_at = Some(self.rto_at.map_or(at, |rto| rto.min(at)));
    }

    /// The probe timeout ran out (Linux's `tcp_send_loss_probe`): one new
    /// segment if the window has room for one, or else the last segment
    /// again, so that a lost tail is reported without waiting for the
    /// retransmission timer.
    fn probe(&mut self, now: Duration) -> Vec<Segment> {
        self.pto_at = None;
        let data_sent = self.data_in_flight();
        let unsent = self.send.len().saturating_sub(data_sent);
        let window_end = self.snd_una.wrapping_add(self.snd_wnd);
        let room = if before(self.snd_nxt, window_end) {
            window_end.wrapping_sub(self.snd_nxt) as usize
        } else {
            0
        };
        let mut out = Vec::new();
        let len = self.mss.min(unsent).min(room);
        let again = if len > 0 && self.snd_nxt == self.snd_max {
            let payload = self.send.copy(data_sent, len);
            let seq = self.snd_nxt;
            let mut segment = self.segment(seq, ACK | PSH, payload);
            self.mark_new_data(&mut segment);
            out.push(segment);
            self.snd_nxt = self.snd_nxt.wrapping_add(len as u32);
            self.snd_max = self.snd_nxt;
            let order = self.next_sending();
            self.xmits.push_back(Xmit {
                start: seq,
                end: self.snd_nxt,
                sent: now,
                order,
                again: false,
            });
            false
        } else {
            let top = match self.fin_seq {
                Some(fin) if self.snd_max == fin.wrapping_add(1) => fin,
                _ => self.snd_max,
            };
            let len = (top.wrapping_sub(self.snd_una) as usize).min(self.mss);
            if len > 0 {
                out.extend(self.resend(top.wrapping_sub(len as u32), len));
            } else {
                out.extend(self.resend(top, 0));
            }
            true
        };
        if !out.is_empty() {
            self.tlp_high = Some((self.snd_max, again));
            self.rto_at = Some(now + self.rto);
        }
        out
    }

    /// Something goes again: from the first sending of the oldest data
    /// out, unless that is counted already.
    fn stamp_retransmission(&mut self) {
        if self.retrans_stamp.is_none() {
            let first = self.xmits.front().filter(|xmit| !xmit.again);
            self.retrans_stamp = Some(first.map_or(self.clock, |xmit| xmit.sent));
        }
    }

    /// `TCP_USER_TIMEOUT` has passed since `since`.
    fn user_timed_out(&self, since: Option<Duration>, now: Duration) -> bool {
        let timeout = self.options.user_timeout;
        !timeout.is_zero() && since.is_some_and(|since| now.saturating_sub(since) >= timeout)
    }

    /// The timer's next run, no later than `TCP_USER_TIMEOUT` from
    /// `since` (Linux's `tcp_clamp_rto_to_user_timeout`), and no sooner
    /// than `least` from now.
    fn clamped(
        &self,
        after: Duration,
        since: Option<Duration>,
        least: Duration,
        now: Duration,
    ) -> Duration {
        let timeout = self.options.user_timeout;
        match since {
            Some(since) if !timeout.is_zero() => {
                let remaining = (since + timeout).saturating_sub(now).max(least);
                now + after.min(remaining)
            }
            _ => now + after,
        }
    }

    fn next_sending(&mut self) -> u64 {
        self.sendings += 1;
        self.sendings
    }

    /// RACK (RFC 8985 6.2): what the peer now has tells which segment sent
    /// latest it holds, and how long that took. `fack` is the end of the
    /// highest block it reported before.
    fn rack_update(&mut self, ack: u32, fack: Option<u32>, now: Duration) {
        let mut newest: Option<(Duration, u64)> = self.rack;
        let mut reordered = false;
        for xmit in &self.xmits {
            let acked = at_or_before(xmit.end, ack);
            if !acked
                && self.sacked(xmit.start, xmit.end) < xmit.end.wrapping_sub(xmit.start) as usize
            {
                continue;
            }
            // A segment sent again may be answered for its first sending:
            // one that came back sooner than any round trip was (RFC 8985
            // 6.2 step 1).
            let rtt = now.saturating_sub(xmit.sent);
            if xmit.again && self.min_rtt.is_some_and(|min| rtt < min) {
                continue;
            }
            if !xmit.again && fack.is_some_and(|fack| before(xmit.end, fack)) && acked {
                reordered = true;
            }
            if newest.is_none_or(|(_, order)| xmit.order > order) {
                newest = Some((xmit.sent, xmit.order));
                self.rack_rtt = rtt;
            }
        }
        self.rack = newest;
        self.reordering_seen |= reordered;
        self.stats.reord_seen = self.stats.reord_seen.wrapping_add(u32::from(reordered));
    }

    /// RACK's reordering window (RFC 8985 6.2 step 4): none before any
    /// reordering was seen once loss is clear, else a quarter of the least
    /// round trip, widened by D-SACKs, at most a smoothed round trip.
    fn reo_wnd(&self) -> Duration {
        let sacked = self.sacked(self.snd_una, self.snd_max);
        if !self.reordering_seen
            && (self.recovery.is_some() || sacked >= DUP_THRESHOLD as usize * self.mss)
        {
            return Duration::ZERO;
        }
        let window = self.min_rtt.unwrap_or(Duration::ZERO) / 4 * self.reo_wnd_mult;
        self.srtt.map_or(window, |srtt| window.min(srtt))
    }

    /// RACK's loss detection (RFC 8985 6.2 step 5): a segment sent before
    /// the latest the peer has, and not answered within a round trip and
    /// the reordering window since, is lost. Whether any newly was; the
    /// reordering timer runs for those that may yet be.
    fn rack_detect(&mut self, now: Duration) -> bool {
        self.rack_at = None;
        let Some((_, newest)) = self.rack else {
            return false;
        };
        let reo_wnd = self.reo_wnd();
        let mut lost = false;
        let mut wait: Option<Duration> = None;
        let mut lost_again: Option<u32> = None;
        for xmit in &self.xmits {
            if xmit.order >= newest
                || self.sacked(xmit.start, xmit.end) >= xmit.end.wrapping_sub(xmit.start) as usize
            {
                continue;
            }
            let deadline = xmit.sent + self.rack_rtt + reo_wnd;
            if deadline > now {
                wait = Some(wait.map_or(deadline, |wait: Duration| wait.max(deadline)));
                continue;
            }
            if xmit.again {
                // A retransmission lost too: it goes again.
                if self.recovery.is_some() && before(xmit.start, self.high_rxt) {
                    lost_again = Some(lost_again.map_or(xmit.start, |at| {
                        if before(xmit.start, at) {
                            xmit.start
                        } else {
                            at
                        }
                    }));
                }
            } else if before(self.rack_lost, xmit.end) {
                self.rack_lost = xmit.end;
                lost = true;
            }
        }
        if let Some(start) = lost_again {
            self.high_rxt = latest(start, self.snd_una);
            lost = true;
        }
        self.rack_at = wait;
        lost
    }

    /// RFC 6298: fold a round-trip sample into the estimate, and the
    /// timeout from it, no shorter than Linux's floor.
    fn sample_rtt(&mut self, rtt: Duration) {
        self.min_rtt = Some(self.min_rtt.map_or(rtt, |min| min.min(rtt)));
        match self.srtt {
            None => {
                self.srtt = Some(rtt);
                self.rttvar = rtt / 2;
            }
            Some(srtt) => {
                let error = srtt.abs_diff(rtt);
                self.rttvar = (self.rttvar * 3 + error) / 4;
                self.srtt = Some((srtt * 7 + rtt) / 8);
            }
        }
        self.rto = self.computed_rto();
    }

    fn computed_rto(&self) -> Duration {
        match self.srtt {
            Some(srtt) => (srtt + (self.rttvar * 4).max(MIN_RTO)).min(MAX_RTO),
            None => INITIAL_RTO,
        }
    }

    /// Segments sent again, and how many times the retransmission timer
    /// ran out (Linux's `tcpi_total_retrans` and `tcpi_retransmits`).
    pub fn retransmissions(&self) -> (u64, u64) {
        (self.retransmitted, self.timeouts)
    }

    /// How many window cuts D-SACKs showed were for nothing, and undid.
    pub fn undone(&self) -> u64 {
        self.undone
    }

    /// The smoothed round-trip time and its variation, once measured.
    pub fn rtt(&self) -> Option<(Duration, Duration)> {
        self.srtt.map(|srtt| (srtt, self.rttvar))
    }

    /// Everything up to `ack` arrived: what to send again for it.
    /// `TCP_INFO`'s counts of what came in.
    fn count_in(&mut self, segment: &Segment, now: Duration) {
        let stats = &mut self.stats;
        stats.segs_in = stats.segs_in.wrapping_add(1);
        if !segment.payload.is_empty() {
            stats.data_segs_in = stats.data_segs_in.wrapping_add(1);
            stats.last_data_recv = now;
        }
        if segment.has(ACK) {
            stats.last_ack_recv = now;
        }
        if segment.ecn != NOT_ECT {
            stats.ect_seen = true;
        }
        if segment.ecn == CE {
            stats.received_ce = stats.received_ce.wrapping_add(1);
        }
    }

    /// `TCP_INFO`'s counts of what the peer took: Linux counts segments
    /// delivered, here the acknowledged bytes in segments of the current
    /// size, at least one. The end of a recovery by the timer adds its
    /// time (Linux's `tcp_update_rto_time`).
    fn count_delivered(&mut self, bytes: usize, ack: u32, now: Duration) {
        let stats = &mut self.stats;
        stats.bytes_acked += bytes as u64;
        if bytes > 0 {
            let segments = bytes.div_ceil(self.mss.max(1)) as u32;
            stats.delivered = stats.delivered.wrapping_add(segments);
            if self.ecn_ok && self.cwr_high.is_some() {
                stats.delivered_ce = stats.delivered_ce.wrapping_add(segments);
            }
        }
        if let Some(since) = stats.rto_since
            && at_or_before(self.recover, ack)
        {
            stats.rto_time += now.saturating_sub(since);
            stats.rto_since = None;
        }
    }

    fn acknowledge(&mut self, ack: u32, echo: Option<u32>, now: Duration) -> Vec<Segment> {
        let mut bytes = ack.wrapping_sub(self.snd_una) as usize;
        if self.snd_una == self.iss {
            bytes -= 1;
        }
        if self.fin_seq.is_some_and(|fin| ack == fin.wrapping_add(1)) {
            bytes -= 1;
        }
        let bytes = bytes.min(self.send.len());
        self.send.consume(bytes);
        self.count_delivered(bytes, ack, now);
        self.snd_una = ack;
        while self
            .xmits
            .front()
            .is_some_and(|xmit| at_or_before(xmit.end, ack))
        {
            self.xmits.pop_front();
        }
        if before(self.snd_nxt, ack) {
            self.snd_nxt = ack;
        }
        if let Some((end, sent)) = self.timing
            && at_or_before(end, ack)
        {
            self.timing = None;
            self.sample_rtt(now.saturating_sub(sent));
        } else if let Some(echo) = echo.filter(|&echo| echo != 0) {
            // No segment of ours was timed (Karn's rule after a
            // retransmission, or the timed one is still out): the echoed
            // timestamp times this acknowledgement instead, as Linux
            // falls back to (RFC 7323 4.1). One that echoes a time ahead
            // of ours, or long gone, is ignored.
            let rtt = self.ts_value().wrapping_sub(echo);
            if (rtt as u128) < MAX_RTO.as_millis() {
                self.sample_rtt(Duration::from_millis(u64::from(rtt)));
            }
        }
        self.retries = 0;
        self.retrans_stamp = None;
        self.rto = self.computed_rto();
        self.rto_at = (self.snd_una != self.snd_max).then(|| now + self.rto);
        self.scoreboard.retain_mut(|(start, end)| {
            *start = latest(*start, ack);
            before(ack, *end)
        });
        let mut out = Vec::new();
        match self.recovery {
            Some(recover) if at_or_before(recover, ack) => {
                // A full acknowledgement ends recovery (RFC 6582 3.2 3).
                self.recovery = None;
                self.dupacks = 0;
                let in_flight = self.snd_max.wrapping_sub(self.snd_una) as usize;
                self.cwnd = self.ssthresh.min(in_flight.max(self.mss) + self.mss);
            }
            Some(_) if !self.sack_ok => {
                // A partial one: the next hole goes again at once, and the
                // window deflates by what was acknowledged (RFC 6582 3.2 4).
                out.extend(self.resend(self.snd_una, self.mss));
                self.cwnd = self.cwnd.saturating_sub(bytes);
                if bytes >= self.mss {
                    self.cwnd += self.mss;
                }
            }
            Some(_) => {}
            None => {
                self.dupacks = 0;
                if self.cwnd < self.ssthresh {
                    self.cwnd += bytes.min(self.mss);
                } else {
                    self.cwnd += (self.mss * self.mss / self.cwnd).max(1);
                }
            }
        }
        out
    }

    /// What an acknowledgement says of an unanswered probe (Linux's
    /// `tcp_process_tlp_ack`): new data probed, or the probe's copy
    /// reported twice, or a bare duplicate acknowledgement, was no loss;
    /// an acknowledgement beyond a probe sent again means the probe
    /// repaired a loss, and the window is cut once for it.
    fn tlp_answered(&mut self, ack: u32, bare_duplicate: bool) {
        let Some((high, again)) = self.tlp_high else {
            return;
        };
        if before(ack, high) {
            return;
        }
        if !again || bare_duplicate {
            self.tlp_high = None;
        } else if before(high, ack) {
            self.ssthresh = (self.cwnd / 2).max(2 * self.mss);
            self.cwnd = self.ssthresh;
            self.tlp_high = None;
            self.queue_cwr();
        }
    }

    /// The window is about to be cut: remember it, in case the cut turns
    /// out to be for nothing (Linux's `tcp_init_undo`).
    fn start_undo(&mut self) {
        let ssthresh = self.ssthresh.max(self.cwnd / 4 * 3);
        self.undo = Some((self.snd_una, self.cwnd, ssthresh));
        self.undo_retrans = 0;
    }

    /// The peer got `[start, end)` twice (a D-SACK, RFC 2883). When that
    /// is data we sent again since the last cut, one retransmission fewer
    /// was needed; once none was, the cut was for nothing and is undone
    /// (Linux's `tcp_try_undo_dsack`, RFC 3708).
    fn take_dsack(&mut self, start: u32, end: u32) {
        // Something arrived twice: the network reorders, or we were too
        // quick (RFC 8985 6.2 step 4).
        self.stats.dsack_dups = self.stats.dsack_dups.wrapping_add(1);
        self.reordering_seen = true;
        self.reo_wnd_mult = (self.reo_wnd_mult + 1).min(16);
        if let Some((high, true)) = self.tlp_high
            && at_or_before(end, high)
        {
            // The probe's copy arrived as well as the original: no loss.
            self.tlp_high = None;
        }
        let Some((marker, cwnd, ssthresh)) = self.undo else {
            return;
        };
        if !before(start, end)
            || before(start, marker)
            || before(self.snd_max, end)
            || self.undo_retrans == 0
        {
            return;
        }
        let segments = (end.wrapping_sub(start) as usize).div_ceil(self.mss) as u32;
        self.undo_retrans = self.undo_retrans.saturating_sub(segments);
        if self.undo_retrans == 0 {
            self.cwnd = self.cwnd.max(cwnd);
            self.ssthresh = self.ssthresh.max(ssthresh);
            self.undo = None;
            self.undone += 1;
        }
    }

    /// Take the peer's SACK blocks into the scoreboard; blocks outside
    /// what is in flight are ignored.
    fn take_sack(&mut self, blocks: &[(u32, u32)]) {
        for &(start, end) in blocks {
            if !before(start, end)
                || !before(self.snd_una, end)
                || before(self.snd_max, end)
                || before(self.snd_max, start)
            {
                continue;
            }
            let mut start = latest(start, self.snd_una);
            let mut end = end;
            self.scoreboard.retain(|&(s, e)| {
                let apart = before(e, start) || before(end, s);
                if !apart {
                    if before(s, start) {
                        start = s;
                    }
                    end = latest(end, e);
                }
                apart
            });
            let at = self
                .scoreboard
                .iter()
                .position(|&(s, _)| before(start, s))
                .unwrap_or(self.scoreboard.len());
            self.scoreboard.insert(at, (start, end));
        }
    }

    /// A duplicate acknowledgement, or SACK news: perhaps the start of
    /// fast retransmit.
    fn duplicate_ack(&mut self) -> Vec<Segment> {
        self.dupacks += 1;
        let mut out = Vec::new();
        match self.recovery {
            Some(_) => {
                if !self.sack_ok {
                    // Each segment that left the network makes room for one
                    // more (RFC 6582 3.2 3).
                    self.cwnd += self.mss;
                }
            }
            None => {
                let lost = self.sack_ok && self.lost_below() != self.snd_una;
                if self.dupacks >= DUP_THRESHOLD || lost {
                    out.extend(self.enter_recovery());
                }
            }
        }
        out
    }

    /// Fast retransmit (RFC 5681 3.2, RFC 6675 5), unless this recovery
    /// already happened for the data in flight.
    fn enter_recovery(&mut self) -> Vec<Segment> {
        let mut out = Vec::new();
        if self.recovery.is_some() || !before(self.recover, self.snd_una.wrapping_add(1)) {
            return out;
        }
        self.start_undo();
        self.queue_cwr();
        let in_flight = self.snd_max.wrapping_sub(self.snd_una) as usize;
        self.ssthresh = (in_flight / 2).max(2 * self.mss);
        self.recovery = Some(self.snd_max);
        self.recover = self.snd_max;
        self.timing = None;
        self.high_rxt = self.snd_una;
        self.pto_at = None;
        if self.sack_ok {
            self.cwnd = self.ssthresh;
        } else {
            self.cwnd = self.ssthresh + DUP_THRESHOLD as usize * self.mss;
            out.extend(self.resend(self.snd_una, self.mss));
        }
        out
    }

    /// Keep out-of-order data, inside the window and apart from what is
    /// already kept.
    fn keep(&mut self, seq: u32, data: &[u8]) {
        let rel = |seq: u32, base: u32| seq.wrapping_sub(base) as usize;
        let base = self.rcv_nxt;
        let start = rel(seq, base);
        let end = start + data.len();
        let mut pieces = Vec::new();
        let mut at = start;
        let mut reported = false;
        for (block, kept) in &self.out_of_order {
            let (block_start, block_end) = (rel(*block, base), rel(*block, base) + kept.len());
            if block_end <= at {
                continue;
            }
            if block_start >= end {
                break;
            }
            if !reported {
                // The first part already held is reported as a duplicate
                // (Linux's `tcp_data_queue_ofo`).
                reported = true;
                let from = block_start.max(start);
                let to = block_end.min(end);
                self.dsack = Some((base.wrapping_add(from as u32), base.wrapping_add(to as u32)));
            }
            if block_start > at {
                pieces.push((at, block_start));
            }
            at = at.max(block_end);
        }
        if at < end {
            pieces.push((at, end));
        }
        for (from, to) in pieces {
            let seq = base.wrapping_add(from as u32);
            let mut piece = Bytes::new();
            piece.extend(&data[from - start..to - start]);
            let at = self
                .out_of_order
                .iter()
                .position(|(block, _)| rel(*block, base) > from)
                .unwrap_or(self.out_of_order.len());
            self.out_of_order.insert(at, (seq, piece));
        }
        // Blocks that now touch become one.
        let mut merged: Vec<(u32, Bytes)> = Vec::with_capacity(self.out_of_order.len());
        for (block, kept) in core::mem::take(&mut self.out_of_order) {
            match merged.last_mut() {
                Some((last, data)) if last.wrapping_add(data.len() as u32) == block => {
                    kept.from(0).for_each(|piece| data.extend(piece))
                }
                _ => merged.push((block, kept)),
            }
        }
        self.out_of_order = merged;
        self.latest_block = Some(seq);
    }

    /// Data now in order joins the buffer, and kept blocks it reaches
    /// follow it.
    fn take_in_order(&mut self, data: &[u8]) {
        let from = self.rcv_nxt;
        self.take_in_order_from(data);
        self.stats.bytes_received += u64::from(self.rcv_nxt.wrapping_sub(from));
    }

    fn take_in_order_from(&mut self, data: &[u8]) {
        self.recv.extend(data);
        self.rcv_nxt = self.rcv_nxt.wrapping_add(data.len() as u32);
        while let Some((block, _)) = self.out_of_order.first() {
            if before(self.rcv_nxt, *block) {
                break;
            }
            let (block, kept) = self.out_of_order.remove(0);
            let skip = self.rcv_nxt.wrapping_sub(block) as usize;
            if skip < kept.len() {
                kept.from(skip).for_each(|piece| self.recv.extend(piece));
                self.rcv_nxt = self.rcv_nxt.wrapping_add((kept.len() - skip) as u32);
            }
        }
    }

    /// The peer's `FIN` is next in order.
    fn take_fin(&mut self, now: Duration) {
        if self.fin_received {
            return;
        }
        self.rcv_nxt = self.rcv_nxt.wrapping_add(1);
        self.fin_received = true;
        self.out_of_order_fin = None;
        match self.state {
            State::Established => self.state = State::CloseWait,
            State::FinWait1 => self.state = State::Closing,
            State::FinWait2 => self.enter_time_wait(now),
            _ => {}
        }
    }

    /// The data and `FIN` of a segment: whether to acknowledge at once.
    fn receive(&mut self, segment: &Segment, now: Duration) -> bool {
        let fin = segment.has(FIN);
        let payload = &segment.payload[..];
        if payload.is_empty() && !fin {
            // A keepalive probe sits just before the window: answer it.
            return segment.seq == self.rcv_nxt.wrapping_sub(1);
        }
        let open = matches!(
            self.state,
            State::Established | State::FinWait1 | State::FinWait2
        );
        if !open {
            // The peer has closed: anything more is a copy of the past.
            return true;
        }
        let edge = self
            .rcv_nxt
            .wrapping_add(self.free().max(self.advertised()) as u32);
        let end = segment.seq.wrapping_add(payload.len() as u32);
        if at_or_before(segment.seq, self.rcv_nxt) {
            let skip = (self.rcv_nxt.wrapping_sub(segment.seq) as usize).min(payload.len());
            if skip > 0 {
                // Some of it came before (Linux's `tcp_dsack_set`).
                self.dsack = Some((segment.seq, segment.seq.wrapping_add(skip as u32)));
            }
            let room = edge.wrapping_sub(self.rcv_nxt) as usize;
            let new = &payload[skip..];
            let take = new.len().min(room);
            let filled = !self.out_of_order.is_empty();
            if take > 0 {
                if self
                    .last_data
                    .is_none_or(|last| now.saturating_sub(last) > self.rto)
                {
                    // Data after a quiet spell: acknowledge quickly again.
                    self.quick_acks = QUICK_ACKS;
                }
                self.last_data = Some(now);
                self.rcv_mss = self.rcv_mss.max(take);
                self.take_in_order(&new[..take]);
            }
            let mut now_ack = take < new.len() || take == 0 || filled;
            if fin && take == new.len() {
                self.take_fin(now);
                now_ack = true;
            }
            if self.out_of_order_fin == Some(self.rcv_nxt) {
                self.take_fin(now);
                now_ack = true;
            }
            if now_ack {
                return true;
            }
            self.unacked += take;
            if self.quick_acks > 0 {
                self.quick_acks -= 1;
                return true;
            }
            if self.unacked > self.rcv_mss {
                return true;
            }
            self.ack_at.get_or_insert(now + DELAYED_ACK);
            false
        } else {
            // Out of order: keep what fits, and say what we hold at once.
            self.stats.rcv_ooopack = self.stats.rcv_ooopack.wrapping_add(1);
            if before(segment.seq, edge) {
                let fits = (edge.wrapping_sub(segment.seq) as usize).min(payload.len());
                self.keep(segment.seq, &payload[..fits]);
                if fin && fits == payload.len() {
                    self.out_of_order_fin = Some(end);
                }
            }
            true
        }
    }

    /// A segment for this connection arrived.
    pub fn input(&mut self, segment: &Segment, now: Duration) -> Vec<Segment> {
        self.clock = latest_time(self.clock, now);
        self.count_in(segment, now);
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
                    self.rcv_adv = self.rcv_nxt.wrapping_add(self.advertised_in_syn());
                    self.snd_una = segment.ack;
                    self.peer_options(segment);
                    // Agreed with ECE alone; both is a peer that only
                    // reflects the flags (RFC 3168 6.1.1).
                    self.ecn_ok &= segment.has(ECE) && !segment.has(CWR);
                    if let Some((end, sent)) = self.timing.take()
                        && end == segment.ack
                        && self.retries == 0
                    {
                        self.sample_rtt(now.saturating_sub(sent));
                    }
                    self.rto = self.computed_rto();
                    self.state = State::Established;
                    self.rto_at = None;
                    self.retries = 0;
                    self.retrans_stamp = None;
                    self.last_heard = now;
                    out.push(self.ack());
                    out.extend(self.output(now));
                }
                return out;
            }
            _ => {}
        }
        if self.paws_rejects(segment) {
            // An old duplicate: dropped, and acknowledged so that a peer
            // whose acknowledgement went missing learns where we are.
            out.push(self.ack());
            return out;
        }
        if segment.has(RST) {
            // Only a reset inside the window counts; anything else could be
            // forged or stale.
            let window = (self.advertised() as u32).max(1);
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
                self.timing = None;
                out.push(self.syn(self.rcv_shift != 0, self.sack_ok));
            } else {
                out.push(self.ack());
            }
            return out;
        }
        if !segment.has(ACK) {
            return out;
        }
        self.take_timestamp(segment);
        self.last_heard = now;
        self.probes = 0;
        let ack = segment.ack;
        if before(self.snd_max, ack) {
            // It acknowledges what was never sent.
            out.push(self.ack());
            return out;
        }
        let window = u32::from(segment.window) << self.snd_shift;
        let duplicate = ack == self.snd_una
            && segment.payload.is_empty()
            && !segment.has(FIN)
            && window == self.snd_wnd
            && self.snd_una != self.snd_max
            && self.state != State::SynReceived;
        let sacked_before = self.sacked(self.snd_una, self.snd_max);
        let fack = self.scoreboard.last().map(|&(_, end)| end);
        // A first block below the acknowledgement, or inside the second,
        // reports a duplicate (RFC 2883 4).
        if self.sack_ok
            && let Some(&(start, end)) = segment.sack.first()
            && (at_or_before(end, ack)
                || segment
                    .sack
                    .get(1)
                    .is_some_and(|&(s, e)| at_or_before(s, start) && at_or_before(end, e)))
        {
            self.take_dsack(start, end);
        }
        if self.sack_ok && !segment.sack.is_empty() {
            self.take_sack(&segment.sack);
        }
        let sack_news = self.sacked(self.snd_una, self.snd_max) > sacked_before;
        if self.sack_ok && (sack_news || before(self.snd_una, ack)) {
            self.rack_update(ack, fack, now);
        }
        if before(self.snd_una, ack) {
            let echo = self.peer_timestamp(segment).map(|(_, echo)| echo);
            out.extend(self.acknowledge(ack, echo, now));
            self.expand_send_buffer();
        } else if ack == self.snd_una && self.snd_una == self.snd_max {
            // The peer answers our probes of its closed window: it is
            // alive, so probing goes on for as long as it takes.
            self.retries = 0;
        }
        if at_or_before(self.snd_una, ack)
            && (before(self.snd_wl1, segment.seq)
                || (self.snd_wl1 == segment.seq && at_or_before(self.snd_wl2, ack)))
        {
            if self.snd_wnd == 0 && window != 0 && self.snd_una == self.snd_max {
                // The window opened: probing is over, and its backoff with it.
                self.retries = 0;
                self.probe_stamp = None;
                self.rto = self.computed_rto();
                self.rto_at = None;
            }
            self.snd_wnd = window;
            self.max_wnd = self.max_wnd.max(window);
            self.snd_wl1 = segment.seq;
            self.snd_wl2 = ack;
        }
        self.tlp_answered(ack, duplicate && !sack_news);
        if self.ecn_ok && segment.has(ECE) && !segment.has(SYN) {
            self.congestion_echoed();
        }
        if duplicate || (sack_news && ack == self.snd_una) {
            out.extend(self.duplicate_ack());
        }
        if self.sack_ok && self.rack_detect(now) && self.recovery.is_none() {
            out.extend(self.enter_recovery());
        }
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
        if self.ecn_ok && !segment.payload.is_empty() {
            // The peer cut its window: the echo stops, unless this segment
            // too met congestion (Linux's `tcp_ecn_accept_cwr` and
            // `tcp_ecn_check_ce`), which is answered at once.
            if segment.has(CWR) {
                self.ece_pending = false;
            }
            if segment.ecn == CE && !self.ece_pending {
                self.ece_pending = true;
                self.quick_acks = self.quick_acks.max(2);
            }
        }
        let answer = self.receive(segment, now);
        if !segment.payload.is_empty() {
            self.measure_rcv_rtt(segment, now);
        }
        out.extend(self.output(now));
        if answer && !out.iter().any(|segment| segment.has(ACK)) {
            out.push(self.ack());
        }
        out
    }

    /// The window our `SYN` offered.
    fn advertised_in_syn(&self) -> u32 {
        self.free().min(usize::from(u16::MAX)) as u32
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
        self.clock = latest_time(self.clock, now);
        if let Some(error) = self.error {
            return Err(error);
        }
        match self.state {
            State::SynSent | State::SynReceived => return Err(Errno::EAGAIN),
            State::Established | State::CloseWait if !self.fin_queued => {}
            _ => return Err(Errno::EPIPE),
        }
        let take = self
            .options
            .snd_buf
            .saturating_sub(self.send.len())
            .min(data.len());
        if take == 0 && !data.is_empty() {
            return Err(Errno::EAGAIN);
        }
        self.send.extend(&data[..take]);
        Ok((take, self.output_holding(now, more)))
    }

    /// The application reads: how much, and a window update to send if
    /// the window has opened far enough to matter. With `peek`
    /// (`MSG_PEEK`), the data stays. `EAGAIN` while more may come; 0 once
    /// the peer has closed.
    pub fn recv(&mut self, buffer: &mut [u8], peek: bool) -> Result<(usize, Vec<Segment>)> {
        if !self.recv.is_empty() {
            let len = self.recv.peek(buffer);
            if peek {
                return Ok((len, Vec::new()));
            }
            self.recv.consume(len);
            self.copied += len as u64;
            self.rcv_space_adjust();
            // Linux's rule (tcp_cleanup_rbuf): tell the peer when the
            // window has at least doubled from half the buffer or less.
            let open = self.advertised();
            let (field, _) = self.window();
            let window = usize::from(field) << self.rcv_shift;
            let update = 2 * open <= self.options.rcv_buf
                && window >= 2 * open
                && window > open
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
        self.clock = latest_time(self.clock, now);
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
        let seq = self.snd_nxt;
        let reset = self.segment(seq, RST, Vec::new());
        self.reset(Errno::ECONNRESET);
        self.error = None;
        if synchronized {
            alloc::vec![reset]
        } else {
            Vec::new()
        }
    }

    /// When the next keepalive probe is due: with keepalive on, nothing
    /// in flight and nothing to send.
    fn keepalive_at(&self) -> Option<Duration> {
        let idle = self.options.keepalive
            && matches!(self.state, State::Established | State::CloseWait)
            && self.snd_una == self.snd_max
            && self.send.is_empty();
        idle.then(|| {
            self.last_heard + self.options.keep_idle + self.options.keep_interval * self.probes
        })
    }

    /// When [`timer`](Tcb::timer) wants to run next.
    pub fn deadline(&self) -> Option<Duration> {
        [
            self.rto_at,
            self.time_wait_until,
            self.ack_at,
            self.keepalive_at(),
            self.rack_at,
            self.pto_at,
            self.push_at,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Time passed: retransmit, probe, acknowledge, or end `TIME_WAIT`.
    pub fn timer(&mut self, now: Duration) -> Vec<Segment> {
        self.clock = latest_time(self.clock, now);
        if self.time_wait_until.is_some_and(|until| now >= until) {
            self.state = State::Closed;
            self.time_wait_until = None;
            return Vec::new();
        }
        let mut out = Vec::new();
        if self.ack_at.is_some_and(|at| now >= at) {
            out.push(self.ack());
        }
        if self.keepalive_at().is_some_and(|at| now >= at) {
            // With `TCP_USER_TIMEOUT`, silence that long ends it, once a
            // probe has gone; without, the count of probes.
            let given_up = if self.options.user_timeout.is_zero() {
                self.probes >= self.options.keep_count
            } else {
                self.probes > 0 && self.user_timed_out(Some(self.last_heard), now)
            };
            if given_up {
                let seq = self.snd_nxt;
                let reset = self.segment(seq, RST, Vec::new());
                self.reset(Errno::ETIMEDOUT);
                return alloc::vec![reset];
            }
            // An acknowledgement of nothing new, from just before the
            // window: the peer has to answer it.
            self.probes += 1;
            let seq = self.snd_una.wrapping_sub(1);
            out.push(self.segment(seq, ACK, Vec::new()));
        }
        if self.rack_at.is_some_and(|at| now >= at) && self.rack_detect(now) {
            out.extend(self.enter_recovery());
            out.extend(self.output(now));
        }
        if self.pto_at.is_some_and(|at| now >= at) {
            out.extend(self.probe(now));
        }
        if self.push_at.is_some_and(|at| now >= at) {
            out.extend(self.output(now));
            self.push_at = None;
        }
        let Some(at) = self.rto_at else {
            return out;
        };
        if now < at {
            return out;
        }
        self.retries += 1;
        let handshake = matches!(self.state, State::SynSent | State::SynReceived);
        if !handshake && self.snd_una == self.snd_max && self.snd_wnd == 0 {
            // The persist timer: probe the closed window as Linux does,
            // with a segment from just before it that takes no sequence
            // number, so that nothing the window has no room for is sent.
            // Probing goes on while the peer answers (each answer sets
            // `retries` back), backing off as retransmission does.
            // `TCP_USER_TIMEOUT` counts from the first probe, however
            // the peer answers (Linux's `tcp_probe_timer`).
            if self.probe_stamp.is_none() {
                self.probe_stamp = Some(now);
            }
            let timed_out = if self.options.user_timeout.is_zero() {
                self.retries > MAX_RETRIES
            } else {
                self.user_timed_out(self.probe_stamp, now)
            };
            if timed_out {
                let seq = self.snd_nxt;
                let reset = self.segment(seq, RST, Vec::new());
                self.reset(Errno::ETIMEDOUT);
                return alloc::vec![reset];
            }
            self.rto = (self.rto * 2).min(MAX_RTO);
            self.rto_at = Some(self.clamped(self.rto, self.probe_stamp, MIN_PROBE, now));
            let seq = self.snd_una.wrapping_sub(1);
            out.push(self.segment(seq, ACK, Vec::new()));
            return out;
        }
        // With `TCP_USER_TIMEOUT`, the time since the oldest data first
        // went, once it has gone again; without, the count of retries
        // (Linux's `retransmits_timed_out`).
        let limit = if handshake { SYN_RETRIES } else { MAX_RETRIES };
        let timed_out = if self.options.user_timeout.is_zero() {
            self.retries > limit
        } else {
            self.retries > 1 && self.user_timed_out(self.retrans_stamp, now)
        };
        if timed_out {
            let seq = self.snd_nxt;
            let reset = self.segment(seq, RST, Vec::new());
            self.reset(Errno::ETIMEDOUT);
            return alloc::vec![reset];
        }
        self.stamp_retransmission();
        self.timeouts += 1;
        if self.stats.rto_since.is_none() {
            self.stats.rto_since = Some(now);
            self.stats.rto_recoveries = self.stats.rto_recoveries.wrapping_add(1);
        }
        self.rto = (self.rto * 2).min(MAX_RTO);
        self.rto_at =
            Some(self.clamped(self.rto, self.retrans_stamp, Duration::from_millis(1), now));
        // Karn: nothing sent again is timed. Recovery starts over from a
        // window of one segment, and SACK news is forgotten, since the
        // peer may have dropped what it held (RFC 2018 8).
        self.timing = None;
        if self.undo.is_none() {
            self.start_undo();
        }
        let in_flight = self.snd_max.wrapping_sub(self.snd_una) as usize;
        self.ssthresh = (in_flight / 2).max(2 * self.mss);
        self.cwnd = self.mss;
        self.queue_cwr();
        self.cwr_high = None;
        self.recovery = None;
        self.recover = self.snd_max;
        self.dupacks = 0;
        self.scoreboard.clear();
        self.high_rxt = self.snd_una;
        // Everything goes again from here, untimed by RACK; no probe.
        self.xmits.clear();
        self.rack = None;
        self.rack_lost = self.snd_una;
        self.rack_at = None;
        self.pto_at = None;
        self.tlp_high = None;
        match self.state {
            State::SynSent => out.push(self.syn(true, true)),
            State::SynReceived => out.push(self.syn(self.rcv_shift != 0, self.sack_ok)),
            _ => {
                // Go back to the first unacknowledged byte.
                self.snd_nxt = self.snd_una;
                out.extend(self.output(now));
            }
        }
        out
    }

    /// What `TCP_INFO` says of this connection now; the path MTU is the
    /// caller's, which knows the route.
    pub fn info(&self, now: Duration) -> Info {
        let micros = |time: Duration| time.as_micros().min(u128::from(u32::MAX)) as u32;
        let millis = |since: Duration| {
            now.saturating_sub(since)
                .as_millis()
                .min(u128::from(u32::MAX)) as u32
        };
        let mss = self.mss.max(1);
        let segments = |bytes: usize| bytes.div_ceil(mss) as u32;
        let stats = &self.stats;
        let in_flight = self.snd_max.wrapping_sub(self.snd_una) as usize;
        let sacked: usize = self
            .scoreboard
            .iter()
            .map(|&(start, end)| end.wrapping_sub(start) as usize)
            .sum();
        let lost = if stats.rto_since.is_some() {
            in_flight.saturating_sub(sacked)
        } else if before(self.snd_una, self.rack_lost) {
            (self.rack_lost.wrapping_sub(self.snd_una) as usize).saturating_sub(sacked)
        } else {
            0
        };
        let ca_state = if stats.rto_since.is_some() {
            4
        } else if self.recovery.is_some() {
            3
        } else if self.cwr_high.is_some() {
            2
        } else if self.dupacks > 0 || !self.scoreboard.is_empty() {
            1
        } else {
            0
        };
        let mut options = 0;
        if self.ts_ok {
            options |= 1;
        }
        if self.sack_ok {
            options |= 2;
        }
        if self.rcv_shift != 0 {
            options |= 4;
        }
        // Asked for and not yet answered, ECN is pending, not on.
        let asking = self.ecn_ok && self.state == State::SynSent;
        if self.ecn_ok && !asking {
            options |= 8;
        }
        if stats.ect_seen {
            options |= 16;
        }
        let ssthresh = if self.ssthresh >= usize::MAX / 2 {
            INFINITE_SSTHRESH
        } else {
            segments(self.ssthresh).min(INFINITE_SSTHRESH)
        };
        // Linux paces at twice the window a round trip in slow start and
        // at 1.2 times after (`tcp_update_pacing_rate`); nothing paces
        // here, but the figure says the same.
        let pacing_rate = self
            .srtt
            .filter(|srtt| !srtt.is_zero())
            .map_or(u64::MAX, |srtt| {
                let percent = if self.cwnd < self.ssthresh / 2 {
                    200
                } else {
                    120
                };
                let per_second = self.cwnd as u128 * percent * 10_000 / srtt.as_micros().max(1);
                per_second.min(u128::from(u64::MAX)) as u64
            });
        let data_out = (self.snd_nxt.wrapping_sub(self.snd_una) as usize).min(self.send.len());
        let advmss = if self.ts_ok {
            stats.advmss.saturating_sub(TIMESTAMP_ROOM as u32)
        } else {
            stats.advmss
        };
        let rto_time = stats.rto_time
            + stats
                .rto_since
                .map_or(Duration::ZERO, |since| now.saturating_sub(since));
        Info {
            state: match self.state {
                State::Established => 1,
                State::SynSent => 2,
                State::SynReceived => 3,
                State::FinWait1 => 4,
                State::FinWait2 => 5,
                State::TimeWait => 6,
                State::Closed => 7,
                State::CloseWait => 8,
                State::LastAck => 9,
                State::Closing => 11,
            },
            ca_state,
            retransmits: self.retries.min(255) as u8,
            probes: self.probes.min(255) as u8,
            backoff: self.retries.min(255) as u8,
            options,
            snd_wscale: if self.rcv_shift != 0 {
                self.snd_shift
            } else {
                0
            },
            rcv_wscale: self.rcv_shift,
            rto: micros(self.rto),
            ato: if self.state == State::Established {
                micros(DELAYED_ACK)
            } else {
                0
            },
            snd_mss: self.mss as u32,
            rcv_mss: self.rcv_mss as u32,
            unacked: segments(in_flight),
            sacked: segments(sacked),
            lost: segments(lost),
            retrans: self.xmits.iter().filter(|xmit| xmit.again).count() as u32,
            last_data_sent: millis(stats.last_data_sent),
            last_data_recv: millis(stats.last_data_recv),
            last_ack_recv: millis(stats.last_ack_recv),
            pmtu: 0,
            rcv_ssthresh: self.free().min(u32::MAX as usize) as u32,
            rtt: self.srtt.map_or(0, micros),
            rttvar: self.srtt.map_or(0, |_| micros(self.rttvar)),
            snd_ssthresh: ssthresh,
            snd_cwnd: segments(self.cwnd),
            advmss,
            reordering: DUP_THRESHOLD + u32::from(self.reordering_seen),
            rcv_rtt: self.rcv_rtt.map_or(0, micros),
            rcv_space: self.rcv_space as u32,
            total_retrans: self.retransmitted.min(u64::from(u32::MAX)) as u32,
            pacing_rate,
            max_pacing_rate: u64::MAX,
            bytes_acked: stats.bytes_acked,
            bytes_received: stats.bytes_received,
            segs_out: stats.segs_out,
            segs_in: stats.segs_in,
            notsent_bytes: (self.send.len() - data_out).min(u32::MAX as usize) as u32,
            min_rtt: self.min_rtt.map_or(NO_RTT, micros),
            data_segs_in: stats.data_segs_in,
            data_segs_out: stats.data_segs_out,
            delivered: stats.delivered,
            delivered_ce: stats.delivered_ce,
            bytes_sent: stats.bytes_sent,
            bytes_retrans: stats.bytes_retrans,
            dsack_dups: stats.dsack_dups,
            reord_seen: stats.reord_seen,
            rcv_ooopack: stats.rcv_ooopack,
            snd_wnd: self.snd_wnd,
            rcv_wnd: self.rcv_adv.wrapping_sub(self.rcv_nxt),
            total_rto: self.timeouts.min(u64::from(u16::MAX)) as u16,
            total_rto_recoveries: stats.rto_recoveries,
            total_rto_time: rto_time.as_millis().min(u128::from(u32::MAX)) as u32,
            received_ce: stats.received_ce,
            ecn_mode: if asking {
                3
            } else if self.ecn_ok {
                1
            } else {
                0
            },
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
        (open && self.send.len() < self.options.snd_buf)
            || self.error.is_some()
            || self.state == State::Closed
    }

    /// Nothing more will happen on this connection: it can go.
    pub fn finished(&self) -> bool {
        self.state == State::Closed
    }

    /// Our `FIN` is out and not yet acknowledged: what a lingering
    /// `close` waits for (Linux's `sk_stream_wait_close`).
    pub fn closing(&self) -> bool {
        matches!(
            self.state,
            State::FinWait1 | State::Closing | State::LastAck
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    /// Two connections and the link between them. Every `loss`-th segment
    /// is lost (0: none), and A's data segments holding the sequence
    /// numbers in `drop` are lost once. Each way takes `delay`. With
    /// `reorder`, segments sent together arrive in pairs swapped (only A's
    /// with `reorder_one_way`); with `strip_sack`, the link takes out
    /// SACK, as from a peer without it.
    struct Link {
        a: Tcb,
        b: Tcb,
        now: Duration,
        loss: usize,
        sent: usize,
        lost: usize,
        drop: Vec<u32>,
        delay: Duration,
        reorder: bool,
        reorder_one_way: bool,
        strip_sack: bool,
        /// A's ECN-capable data segments holding these sequence numbers
        /// meet congestion once: a router marks them CE.
        mark: Vec<u32>,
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
                self.now += self.delay;
                for segment in self.carry(core::mem::take(&mut to_b), true) {
                    to_a.extend(self.b.input(&segment, self.now));
                }
                for segment in self.carry(core::mem::take(&mut to_a), false) {
                    to_b.extend(self.a.input(&segment, self.now));
                }
            }
            panic!("the link never went quiet");
        }

        /// What of `segments` arrives, in the order it arrives.
        fn carry(&mut self, segments: Vec<Segment>, from_a: bool) -> Vec<Segment> {
            let mut arrive = Vec::new();
            for mut segment in segments {
                self.sent += 1;
                let mut lose = self.loss != 0 && self.sent.is_multiple_of(self.loss);
                if from_a && !segment.payload.is_empty() {
                    let end = segment.seq.wrapping_add(segment.payload.len() as u32);
                    if let Some(at) = self
                        .drop
                        .iter()
                        .position(|&seq| at_or_before(segment.seq, seq) && before(seq, end))
                    {
                        self.drop.remove(at);
                        lose = true;
                    }
                    if segment.ecn == ECT0
                        && let Some(at) = self
                            .mark
                            .iter()
                            .position(|&seq| at_or_before(segment.seq, seq) && before(seq, end))
                    {
                        self.mark.remove(at);
                        segment.ecn = CE;
                    }
                }
                self.lost += usize::from(lose);
                if self.strip_sack {
                    segment.sack_permitted = false;
                    segment.sack.clear();
                }
                if !lose {
                    arrive.push(segment);
                }
            }
            if self.reorder && (from_a || !self.reorder_one_way) {
                for pair in arrive.chunks_mut(2) {
                    pair.reverse();
                }
            }
            arrive
        }
    }

    fn link(a: Tcb, b: Tcb, now: Duration) -> Link {
        Link {
            a,
            b,
            now,
            loss: 0,
            sent: 0,
            lost: 0,
            drop: Vec::new(),
            delay: Duration::ZERO,
            reorder: false,
            reorder_one_way: false,
            strip_sack: false,
            mark: Vec::new(),
        }
    }

    fn connected(loss: usize) -> Link {
        connected_with(loss, &Options::default(), &Options::default(), |_| {})
    }

    /// A connection between A and B with these options, the link set up by
    /// `setup` before the handshake.
    fn connected_with(
        loss: usize,
        a_options: &Options,
        b_options: &Options,
        setup: impl FnOnce(&mut Link),
    ) -> Link {
        let now = Duration::ZERO;
        let (a, mut syn) = Tcb::connect(40000, 80, 1000, 1460, a_options, now);
        let (placeholder, _) = Tcb::connect(1, 1, 0, 1460, b_options, now);
        let mut link = link(a, placeholder, now);
        link.loss = loss;
        setup(&mut link);
        if link.strip_sack {
            syn.sack_permitted = false;
        }
        let (b, syn_ack) = Tcb::accept(80, &syn, 0xffff_ff00, 1460, b_options, now);
        link.b = b;
        link.a.set_time_wait(Duration::from_secs(1));
        link.b.set_time_wait(Duration::from_secs(1));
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
            while let Ok((len, update)) = receiver.recv(&mut buffer, false) {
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
        let (a, syn) = Tcb::connect(40000, 80, 77, 1000, &Options::default(), now);
        let (b, syn_ack) = Tcb::accept(80, &syn, 5, 1000, &Options::default(), now);
        let mut link = link(a, b, now);
        link.loss = 7;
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
        assert_eq!(link.b.recv(&mut buffer, false).unwrap().0, 0);
        let (_, out) = link.b.send(b"last", false, link.now).unwrap();
        link.run(Vec::new(), out);
        assert_eq!(link.a.recv(&mut buffer, false).unwrap().0, 4);
        let fin = link.b.shutdown(link.now);
        assert_eq!(link.b.state, State::LastAck);
        link.run(Vec::new(), fin);
        // TIME_WAIT ends on its timer.
        assert!(link.a.finished() && link.b.finished());
        assert_eq!(link.a.send(b"x", false, link.now).err(), Some(Errno::EPIPE));
    }

    #[test]
    fn a_connection_in_time_wait_gives_way_as_tw_reuse_says() {
        let mut link = connected(0);
        link.a.set_time_wait(TIME_WAIT);
        let now = link.now;
        let fin = link.a.shutdown(now);
        link.run(fin, Vec::new());
        let fin = link.b.shutdown(link.now);
        link.run(Vec::new(), fin);
        assert_eq!(link.a.state, State::TimeWait);
        let entered = link.a.time_wait_until.unwrap() - TIME_WAIT;
        let after = entered + TW_REUSE_DELAY + Duration::from_millis(1);
        // Past all it sent and a window more.
        let next = Some(link.a.snd_nxt.wrapping_add(65537));
        let at = |tw_reuse, loopback, bound, now| {
            link.a.time_wait_successor(tw_reuse, loopback, bound, now)
        };
        assert_eq!(at(2, true, false, after), next);
        assert_eq!(at(1, false, false, after), next);
        assert_eq!(at(2, false, false, after), None);
        assert_eq!(at(0, true, false, after), None);
        assert_eq!(at(1, true, false, entered + TW_REUSE_DELAY), None);
        assert_eq!(at(0, false, true, entered), next);
        // Without timestamps, never; nor from any other state.
        link.a.ts_ok = false;
        assert_eq!(link.a.time_wait_successor(1, true, true, after), None);
        assert_eq!(link.b.time_wait_successor(1, true, true, after), None);
    }

    #[test]
    fn resets_and_refusals() {
        let now = Duration::ZERO;
        let (mut a, syn) = Tcb::connect(40000, 81, 1, 1460, &Options::default(), now);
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
        assert_eq!(
            link.a.recv(&mut buffer, false).err(),
            Some(Errno::ECONNRESET)
        );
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
        let data = pattern(3 * DEFAULT_BUFFER);
        let mut offset = 0;
        while let Ok((taken, out)) = link.a.send(&data[offset..], false, link.now) {
            offset += taken;
            link.run(out, Vec::new());
        }
        assert!(offset > DEFAULT_BUFFER && offset < data.len());
        assert!(!link.a.writable());
        // Reading makes room, the window opens, and the rest flows.
        let mut received = Vec::new();
        let mut buffer = alloc::vec![0u8; 8192];
        for _ in 0..10_000 {
            while let Ok((len, update)) = link.b.recv(&mut buffer, false) {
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

    #[test]
    fn windows_scale_when_both_ends_offer_it() {
        let big = Options {
            rcv_buf: 1 << 20,
            snd_buf: 1 << 20,
            ..Options::default()
        };
        let mut link = connected_with(0, &big, &big, |_| {});
        assert_eq!(
            (link.a.snd_shift, link.a.rcv_shift),
            (WINDOW_SHIFT, WINDOW_SHIFT)
        );
        // B's buffer is open, more than 16 bits say.
        let data = pattern(3 << 20);
        let mut offset = 0;
        let mut most = 0;
        while offset < data.len() {
            let (taken, out) = link.a.send(&data[offset..], false, link.now).unwrap();
            offset += taken;
            link.run(out, Vec::new());
            let mut buffer = alloc::vec![0u8; 1 << 20];
            let mut updates = Vec::new();
            while let Ok((len, update)) = link.b.recv(&mut buffer, false) {
                if len == 0 {
                    break;
                }
                updates.extend(update);
            }
            link.run(Vec::new(), updates);
            most = most.max(link.a.snd_wnd);
        }
        assert!(most > 900 * 1024, "{most}");

        // A peer that offers no shift gets none, and none is used.
        let (a, mut syn) = Tcb::connect(40000, 80, 1, 1460, &big, Duration::ZERO);
        syn.window_scale = None;
        let (b, syn_ack) = Tcb::accept(80, &syn, 9, 1460, &big, Duration::ZERO);
        assert_eq!(
            (syn_ack.window_scale, b.rcv_shift, b.snd_shift),
            (None, 0, 0)
        );
        let mut plain = super::tests::link(a, b, Duration::ZERO);
        plain.run(Vec::new(), alloc::vec![syn_ack]);
        assert_eq!((plain.a.rcv_shift, plain.a.snd_shift), (0, 0));
        assert_eq!(plain.a.snd_wnd, 65535);
    }

    #[test]
    fn the_round_trip_time_sets_the_timeout() {
        let mut link = connected_with(0, &Options::default(), &Options::default(), |link| {
            link.delay = Duration::from_millis(50);
        });
        // The handshake was timed (here the SYN reached B at once, so its
        // round trip is the SYN-ACK's way back).
        let (srtt, _) = link.a.rtt().unwrap();
        assert_eq!(srtt, Duration::from_millis(50));
        let data = pattern(200_000);
        assert!(transfer(&mut link, &data, true) == data);
        let (srtt, rttvar) = link.a.rtt().unwrap();
        // A round trip is one delay on this link, more when the
        // acknowledgement was delayed.
        assert!(
            srtt >= Duration::from_millis(50) && srtt <= Duration::from_millis(90),
            "{srtt:?}"
        );
        assert_eq!(link.a.rto, srtt + (rttvar * 4).max(MIN_RTO));
        // On a link with no delay, the timeout is Linux's floor, a little
        // more for the acknowledgements that were delayed.
        let mut fast = connected(0);
        let data = pattern(50_000);
        assert!(transfer(&mut fast, &data, true) == data);
        let rto = fast.a.rto;
        assert!(rto >= MIN_RTO && rto < MIN_RTO + 2 * DELAYED_ACK, "{rto:?}");
        assert_eq!(fast.a.retransmissions(), (0, 0));
    }

    /// Lose A's segments at these offsets into the data once, and send
    /// it all: the sender's retransmissions and timeouts.
    fn recover_from(offsets: &[usize], strip_sack: bool) -> (u64, u64) {
        recover_from_bytes(offsets, &[], strip_sack)
    }

    /// As [`recover_from`], losing too the segments that hold these bytes
    /// of the data.
    fn recover_from_bytes(offsets: &[usize], bytes: &[usize], strip_sack: bool) -> (u64, u64) {
        let mut link = connected_with(0, &Options::default(), &Options::default(), |link| {
            link.strip_sack = strip_sack;
        });
        assert_eq!(link.a.sack_ok, !strip_sack);
        let (base, mss) = (link.a.snd_nxt, link.a.mss());
        link.drop = offsets
            .iter()
            .map(|&offset| offset * mss)
            .chain(bytes.iter().copied())
            .map(|byte| base.wrapping_add(byte as u32))
            .collect();
        let data = pattern(300 * mss);
        assert!(transfer(&mut link, &data, true) == data);
        assert!(link.drop.is_empty());
        link.a.retransmissions()
    }

    #[test]
    fn one_loss_is_repaired_without_waiting_for_the_timer() {
        // Fast retransmit, with or without SACK: one segment goes again.
        assert_eq!(recover_from(&[40], false), (1, 0));
        assert_eq!(recover_from(&[40], true), (1, 0));
    }

    #[test]
    fn several_losses_in_a_window_are_repaired_in_one_recovery() {
        // With SACK, every hole is known and goes again; NewReno finds
        // them one round trip at a time. Neither waits for the timer.
        let (sent, timeouts) = recover_from(&[20, 24, 27], false);
        assert_eq!((sent, timeouts), (3, 0));
        let (sent, timeouts) = recover_from(&[20, 24, 27], true);
        assert_eq!((sent, timeouts), (3, 0));
    }

    #[test]
    fn reordering_is_put_right_without_retransmission() {
        let mut link = connected_with(0, &Options::default(), &Options::default(), |link| {
            link.reorder = true;
        });
        let data = pattern(500_000);
        assert!(transfer(&mut link, &data, true) == data);
        assert!(transfer(&mut link, &data[..100_000], false) == data[..100_000]);
        assert_eq!(link.a.retransmissions(), (0, 0));
        assert_eq!(link.b.retransmissions(), (0, 0));

        // The sender sees the swap; with a round trip, RACK's window
        // waits it out.
        let mut link = connected_with(0, &Options::default(), &Options::default(), |link| {
            link.reorder = true;
            link.reorder_one_way = true;
            link.delay = Duration::from_millis(10);
        });
        assert!(transfer(&mut link, &data, true) == data);
        assert_eq!(link.a.retransmissions(), (0, 0));
    }

    #[test]
    fn a_probe_that_repaired_a_loss_cuts_the_window_once() {
        let mut link = connected_with(0, &Options::default(), &Options::default(), |link| {
            link.delay = Duration::from_millis(20);
        });
        let mss = link.a.mss();
        let warm = pattern(20 * mss);
        assert!(transfer(&mut link, &warm, true) == warm);
        let ssthresh = link.a.ssthresh;
        link.drop = alloc::vec![link.a.snd_nxt.wrapping_add(2 * mss as u32)];
        let data = pattern(3 * mss);
        assert!(transfer(&mut link, &data, true) == data);
        assert_eq!(link.a.retransmissions(), (1, 0));
        // The probe went again and is answered to its end: the loss is
        // known once data beyond it is acknowledged (Linux's
        // `tcp_process_tlp_ack`).
        assert!(link.a.tlp_high.is_some_and(|(_, again)| again));
        assert_eq!(link.a.ssthresh, ssthresh);
        let cwnd = link.a.cwnd;
        assert!(transfer(&mut link, &data, true) == data);
        assert!(link.a.tlp_high.is_none());
        assert!(link.a.ssthresh < cwnd, "{} {cwnd}", link.a.ssthresh);
    }

    #[test]
    fn ecn_is_agreed_only_when_asked_for_and_answered() {
        let asking = Options {
            ecn: 1,
            ..Options::default()
        };
        let never = Options {
            ecn: 0,
            ..Options::default()
        };
        let now = Duration::ZERO;
        // (ours, theirs): whether it is agreed. Linux's default only
        // agrees.
        for (ours, theirs, agreed) in [
            (&asking, &Options::default(), true),
            (&asking, &asking, true),
            (&Options::default(), &asking, false),
            (&Options::default(), &Options::default(), false),
            (&asking, &never, false),
        ] {
            let (mut a, syn) = Tcb::connect(40000, 80, 1000, 1460, ours, now);
            assert_eq!(syn.has(ECE) && syn.has(CWR), ours.ecn == 1);
            let (b, syn_ack) = Tcb::accept(80, &syn, 9000, 1460, theirs, now);
            assert!(!syn_ack.has(CWR));
            a.input(&syn_ack, now);
            assert_eq!(
                (a.ecn_ok, b.ecn_ok),
                (agreed, agreed),
                "{ours:?} {theirs:?}"
            );
            // New data says so; acknowledgements do not.
            let (_, out) = a.send(b"data", false, now).unwrap();
            assert_eq!(out[0].ecn == ECT0, agreed);
            assert_eq!(a.ack().ecn, crate::wire::NOT_ECT);
            // A probe's new data does too (Nagle holds it back till then);
            // what goes again does not.
            let (_, held) = a.send(b"more", false, now).unwrap();
            assert!(held.is_empty());
            let probe = a.probe(now);
            assert_eq!((probe.len(), probe[0].ecn == ECT0), (1, agreed));
            let again = a.timer(a.rto_at.unwrap());
            assert!(!again.is_empty());
            assert!(
                again
                    .iter()
                    .all(|segment| segment.ecn == crate::wire::NOT_ECT)
            );
            let una = a.snd_una;
            assert_eq!(a.resend(una, 4).unwrap().ecn, crate::wire::NOT_ECT);
        }
        // A SYN sent again does not ask, and a peer that only reflects
        // the flags is no ECN peer.
        let (mut a, _) = Tcb::connect(40000, 80, 1000, 1460, &asking, now);
        let again = a.timer(a.deadline().unwrap());
        assert!(again[0].has(SYN) && !again[0].has(ECE) && !again[0].has(CWR));
        let (mut a, syn) = Tcb::connect(40000, 80, 1000, 1460, &asking, now);
        let (_, mut syn_ack) = Tcb::accept(80, &syn, 9000, 1460, &asking, now);
        syn_ack.flags |= CWR;
        a.input(&syn_ack, now);
        assert!(!a.ecn_ok);
    }

    /// A connection that asks for ECN, on a link with a 20 ms round trip;
    /// after enough data to open the window, `segments` more, those at
    /// these indexes marked CE once: the link after.
    fn marked(segments: usize, marks: &[usize]) -> Link {
        let asking = Options {
            ecn: 1,
            ..Options::default()
        };
        let mut link = connected_with(0, &asking, &Options::default(), |link| {
            link.delay = Duration::from_millis(20);
        });
        assert!(link.a.ecn_ok && link.b.ecn_ok);
        let mss = link.a.mss();
        let warm = pattern(100 * mss);
        assert!(transfer(&mut link, &warm, true) == warm);
        let base = link.a.snd_nxt;
        link.mark = marks
            .iter()
            .map(|&index| base.wrapping_add((index * mss) as u32))
            .collect();
        let data = pattern(segments * mss);
        assert!(transfer(&mut link, &data, true) == data);
        assert!(link.mark.is_empty());
        link
    }

    #[test]
    fn congestion_marks_cut_the_window_once_a_window_and_lose_nothing() {
        let unmarked = marked(100, &[]);
        assert_eq!(unmarked.a.ssthresh, usize::MAX);
        let once = marked(100, &[10]);
        assert!(once.a.ssthresh < usize::MAX);
        // Nothing went again, and the echo stopped at the peer's CWR.
        assert_eq!(once.a.retransmissions(), (0, 0));
        assert!(!once.b.ece_pending && !once.a.cwr_pending);
        // Marks a few segments apart are one congestion event: one cut.
        let near = marked(100, &[10, 11, 13]);
        assert_eq!(near.a.ssthresh, once.a.ssthresh);
        assert_eq!(near.a.retransmissions(), (0, 0));
        // Marks a window apart are two.
        let far = marked(200, &[10, 150]);
        assert!(
            far.a.ssthresh < once.a.ssthresh,
            "{} {}",
            far.a.ssthresh,
            once.a.ssthresh
        );
    }

    #[test]
    fn the_info_counts_what_went_and_came() {
        let mut link = connected_with(0, &Options::default(), &Options::default(), |link| {
            link.delay = Duration::from_millis(10);
        });
        let mss = link.a.mss();
        link.drop = alloc::vec![link.a.snd_nxt.wrapping_add(5 * mss as u32)];
        let data = pattern(100 * mss);
        assert!(transfer(&mut link, &data, true) == data);
        let a = link.a.info(link.now);
        assert_eq!((a.state, a.ca_state, a.options), (1, 0, 1 | 2 | 4));
        assert_eq!((a.snd_mss, a.unacked, a.notsent_bytes), (mss as u32, 0, 0));
        assert_eq!(a.bytes_acked, data.len() as u64);
        assert!(
            a.bytes_retrans >= mss as u64 && a.total_retrans >= 1,
            "{a:?}"
        );
        assert_eq!(a.bytes_sent, data.len() as u64 + a.bytes_retrans);
        assert!(
            a.data_segs_out >= 100 + a.total_retrans && a.segs_in > 0,
            "{a:?}"
        );
        assert!(a.delivered >= 100, "{a:?}");
        // A 10 ms round trip, in microseconds.
        assert!((10_000..20_000).contains(&a.rtt), "{a:?}");
        assert_eq!(a.min_rtt, 10_000);
        assert_eq!(a.snd_cwnd, link.a.cwnd.div_ceil(mss) as u32);
        assert_eq!(a.snd_ssthresh, link.a.ssthresh.div_ceil(mss) as u32);
        assert_eq!(a.advmss, 1460 - TIMESTAMP_ROOM as u32);
        let b = link.b.info(link.now);
        assert_eq!(b.bytes_received, data.len() as u64);
        assert!(b.data_segs_in >= 100 && b.rcv_ooopack >= 1, "{b:?}");
        assert_eq!((b.received_ce, b.options & 16, b.ecn_mode), (0, 0, 0));
        assert!(b.rcv_wnd > 0 && b.rcv_space > 0, "{b:?}");
        // Quiet since the last of it.
        let later = link.now + Duration::from_millis(250);
        let a = link.a.info(later);
        assert!(a.last_data_sent >= 250 && a.last_ack_recv >= 250, "{a:?}");
        assert!(link.b.info(later).last_data_recv >= a.last_ack_recv);
    }

    #[test]
    fn the_info_tells_congestion_marks_and_timeouts() {
        let link = marked(100, &[10]);
        let (a, b) = (link.a.info(link.now), link.b.info(link.now));
        assert_eq!((a.ecn_mode, a.options & 8), (1, 8));
        assert!(a.delivered_ce > 0, "{a:?}");
        assert_eq!((b.received_ce, b.options & (8 | 16)), (1, 8 | 16));
        // A timeout: everything out is lost until the link comes back.
        let mut link = connected(0);
        let now = link.now;
        let (_, out) = link.a.send(&pattern(4000), false, now).unwrap();
        link.loss = 1;
        link.run(out, Vec::new());
        let a = link.a.info(link.now);
        assert_eq!((a.ca_state, a.total_rto_recoveries), (4, 1));
        assert!(
            a.total_rto >= 2 && a.backoff >= 2 && a.retransmits == a.backoff,
            "{a:?}"
        );
        assert_eq!(a.lost, a.unacked);
        assert!(a.total_rto_time >= 1000, "{a:?}");
        link.loss = 0;
        let (lost, at) = (a.total_rto_time, link.now);
        let deadline = link.a.deadline().unwrap();
        link.now = deadline;
        let out = link.a.timer(deadline);
        link.run(out, Vec::new());
        let a = link.a.info(link.now);
        assert_eq!(
            (a.ca_state, a.lost, a.unacked, a.total_rto_recoveries),
            (0, 0, 0, 1)
        );
        let spent = (deadline - at).as_millis() as u32;
        assert!(a.total_rto_time >= lost + spent, "{a:?}");
        assert_eq!(a.bytes_acked, 4000);
    }

    #[test]
    fn the_info_of_a_socket_without_a_connection_is_linuxs() {
        let fresh = Info::unconnected(None);
        assert_eq!((fresh.state, fresh.rto, fresh.snd_mss), (7, 1_000_000, 536));
        assert_eq!(
            (fresh.snd_cwnd, fresh.snd_ssthresh),
            (10, INFINITE_SSTHRESH)
        );
        assert_eq!((fresh.reordering, fresh.min_rtt), (3, u32::MAX));
        let listening = Info::unconnected(Some((2, 128)));
        assert_eq!(
            (listening.state, listening.unacked, listening.sacked),
            (10, 2, 128)
        );
        // Asked for, ECN is pending until the SYN-ACK answers.
        let asking = Options {
            ecn: 1,
            ..Options::default()
        };
        let (a, _) = Tcb::connect(40000, 80, 1000, 1460, &asking, Duration::ZERO);
        let info = a.info(Duration::ZERO);
        assert_eq!((info.state, info.ecn_mode, info.options & 8), (2, 3, 0));
    }

    /// Send 16 MiB over a link with a 10 ms round trip, B reading all it
    /// has whenever the link is quiet: both sides' buffers after.
    fn grown(a_options: &Options, b_options: &Options) -> (usize, usize) {
        let mut link = connected_with(0, a_options, b_options, |link| {
            link.delay = Duration::from_millis(10);
        });
        let data = pattern(16 << 20);
        assert!(transfer(&mut link, &data, true) == data);
        (link.a.options().snd_buf, link.b.options().rcv_buf)
    }

    #[test]
    fn buffers_grow_with_the_flow_unless_set() {
        // Both grow past where they start, and stop at the limits.
        let (snd, rcv) = grown(&Options::default(), &Options::default());
        assert!(snd > DEFAULT_BUFFER && snd <= SNDBUF_LIMIT, "{snd}");
        assert!(rcv > DEFAULT_BUFFER && rcv <= RCVBUF_LIMIT, "{rcv}");
        let small = Options {
            rcv_buf_limit: 512 * 1024,
            snd_buf_limit: 300 * 1024,
            ..Options::default()
        };
        assert_eq!(grown(&small, &small), (300 * 1024, 512 * 1024));
        // Set by `SO_SNDBUF` and `SO_RCVBUF`, or with the receive side's
        // tuning off, they stay.
        let locked = Options {
            rcv_locked: true,
            snd_locked: true,
            ..Options::default()
        };
        assert_eq!(grown(&locked, &locked), (DEFAULT_BUFFER, DEFAULT_BUFFER));
        let fixed = Options {
            moderate_rcvbuf: false,
            ..Options::default()
        };
        assert_eq!(grown(&fixed, &fixed).1, DEFAULT_BUFFER);
    }

    #[test]
    fn the_receiver_measures_the_round_trip() {
        // From the timestamps' echo, or from how long a window takes.
        for timestamps in [true, false] {
            let options = Options {
                timestamps,
                ..Options::default()
            };
            let mut link = connected_with(0, &options, &options, |link| {
                link.delay = Duration::from_millis(10);
            });
            let data = pattern(2 << 20);
            assert!(transfer(&mut link, &data, true) == data);
            // A round trip is one delay on this link.
            let rtt = link.b.rcv_rtt.unwrap();
            assert!(
                rtt >= Duration::from_millis(10) && rtt <= Duration::from_millis(30),
                "{timestamps} {rtt:?}"
            );
        }
    }

    #[test]
    fn a_resend_times_only_what_the_peer_lacks() {
        let mut link = connected(0);
        let now = link.now;
        let mss = link.a.mss();
        let (_, out) = link.a.send(&pattern(2 * mss), false, now).unwrap();
        assert_eq!((out.len(), link.a.xmits.len()), (2, 2));
        let (first, second) = (link.a.xmits[0], link.a.xmits[1]);
        link.a.scoreboard.push((second.start, second.end));
        // A resend reaching into the second segment, which the peer holds.
        assert!(link.a.resend(first.start, mss + 10).is_some());
        let (first_after, second_after) = (link.a.xmits[0], link.a.xmits[1]);
        assert!(first_after.again && first_after.order > second.order);
        assert!(!second_after.again && second_after.order == second.order);
    }

    /// On a link with a 20 ms round trip, after enough data to measure the
    /// round trip, send `segments` full segments and lose those at these
    /// indexes once: the retransmissions and timeouts that took.
    fn short_burst(segments: usize, lost: &[usize]) -> (u64, u64) {
        let mut link = connected_with(0, &Options::default(), &Options::default(), |link| {
            link.delay = Duration::from_millis(20);
        });
        let mss = link.a.mss();
        let warm = pattern(20 * mss);
        assert!(transfer(&mut link, &warm, true) == warm);
        let (sent, timeouts) = link.a.retransmissions();
        let base = link.a.snd_nxt;
        link.drop = lost
            .iter()
            .map(|&index| base.wrapping_add((index * mss) as u32))
            .collect();
        let data = pattern(segments * mss);
        assert!(transfer(&mut link, &data, true) == data);
        assert!(link.drop.is_empty());
        let (sent_after, timeouts_after) = link.a.retransmissions();
        (sent_after - sent, timeouts_after - timeouts)
    }

    #[test]
    fn rack_finds_a_loss_too_few_duplicates_show() {
        // Two duplicate acknowledgements are one short of fast retransmit;
        // the later segments' arrival says the first is lost.
        assert_eq!(short_burst(3, &[0]), (1, 0));
        assert_eq!(short_burst(4, &[1]), (1, 0));
    }

    #[test]
    fn a_lost_tail_is_probed_for_before_the_timer() {
        // Nothing after the lost segment arrives to tell of it: the probe
        // sends it again, in place of the retransmission timer.
        assert_eq!(short_burst(3, &[2]), (1, 0));
        assert_eq!(short_burst(1, &[0]), (1, 0));
        assert_eq!(short_burst(6, &[4, 5]), (2, 0));
    }

    #[test]
    fn data_that_reaches_into_a_kept_block_is_taken_once() {
        let mut link = connected(0);
        let start = link.b.rcv_nxt;
        let data = pattern(200);
        for range in [50..200, 0..80] {
            let segment = Segment {
                source_port: 40000,
                destination_port: 80,
                seq: start.wrapping_add(range.start as u32),
                ack: link.a.rcv_nxt,
                flags: ACK,
                window: 1000,
                payload: data[range].to_vec(),
                ..Segment::default()
            };
            link.b.input(&segment, link.now);
        }
        assert_eq!(link.b.rcv_nxt, start.wrapping_add(200));
        let mut buffer = [0u8; 300];
        assert_eq!(link.b.recv(&mut buffer, false).unwrap().0, 200);
        assert_eq!(buffer[..200], data);
    }

    #[test]
    fn segments_out_of_order_are_kept_and_acknowledged_selectively() {
        let mut link = connected(0);
        let now = link.now;
        link.b.quick_acks = 0;
        let start = link.b.rcv_nxt;
        let piece = |seq: u32, len: usize| Segment {
            source_port: 40000,
            destination_port: 80,
            seq,
            ack: link.a.rcv_nxt,
            flags: ACK,
            window: 1000,
            payload: pattern(len),
            ..Segment::default()
        };
        // 100..200 and 300..400 arrive before 0..100: both are kept, and
        // every one is acknowledged at once with what B holds, the latest
        // block first.
        let out = link.b.input(&piece(start.wrapping_add(100), 100), now);
        assert_eq!(out.len(), 1);
        assert_eq!(
            (out[0].ack, out[0].sack.clone()),
            (start, alloc::vec![(start + 100, start + 200)])
        );
        let out = link.b.input(&piece(start.wrapping_add(300), 100), now);
        assert_eq!(
            out[0].sack,
            alloc::vec![(start + 300, start + 400), (start + 100, start + 200)]
        );
        // A piece across a kept block adds only what is new, and the
        // first part B already held is reported as a duplicate first, as
        // Linux reports it.
        let out = link.b.input(&piece(start.wrapping_add(150), 200), now);
        assert_eq!(
            out[0].sack,
            alloc::vec![(start + 150, start + 200), (start + 100, start + 400)]
        );
        // The hole fills: everything is in order, and acknowledged at once.
        let out = link.b.input(&piece(start, 100), now);
        assert_eq!((out[0].ack, out[0].sack.len()), (start + 400, 0));
        let mut buffer = [0u8; 1024];
        let (len, _) = link.b.recv(&mut buffer, false).unwrap();
        assert_eq!(len, 400);
        // What came first stays: of the piece across, only 200..300 is new.
        assert_eq!(&buffer[..100], &pattern(100)[..]);
        assert_eq!(&buffer[100..200], &pattern(100)[..]);
        assert_eq!(&buffer[200..300], &pattern(200)[50..150]);
        assert_eq!(&buffer[300..400], &pattern(100)[..]);
        // A FIN out of order is held until the data before it arrives.
        let mut last = piece(start.wrapping_add(500), 10);
        last.flags |= FIN;
        link.b.input(&last, now);
        assert_eq!(link.b.state, State::Established);
        link.b.input(&piece(start.wrapping_add(400), 100), now);
        assert_eq!(
            (link.b.state, link.b.rcv_nxt),
            (State::CloseWait, start + 511)
        );
    }

    #[test]
    fn acknowledgements_are_delayed_once_data_flows() {
        let mut link = connected(0);
        let now = link.now;
        let start = link.b.rcv_nxt;
        let piece = |seq: u32, len: usize| Segment {
            source_port: 40000,
            destination_port: 80,
            seq,
            ack: link.a.rcv_nxt,
            flags: ACK | PSH,
            window: 1000,
            payload: alloc::vec![7; len],
            ..Segment::default()
        };
        // The first segments are acknowledged at once.
        let mut seq = start;
        for _ in 0..QUICK_ACKS {
            assert_eq!(link.b.input(&piece(seq, 10), now).len(), 1);
            seq = seq.wrapping_add(10);
        }
        // Then a small one waits 40 ms...
        assert!(link.b.input(&piece(seq, 10), now).is_empty());
        seq = seq.wrapping_add(10);
        assert_eq!(link.b.deadline(), Some(now + DELAYED_ACK));
        let out = link.b.timer(now + DELAYED_ACK);
        assert_eq!((out.len(), out[0].ack), (1, seq));
        assert_eq!(link.b.deadline(), None);
        // ...and two full ones are acknowledged together, at once.
        let full = link.b.rcv_mss;
        assert!(link.b.input(&piece(seq, full), now).is_empty());
        seq = seq.wrapping_add(full as u32);
        let out = link.b.input(&piece(seq, full), now);
        assert_eq!(out.len(), 1);
        // More than one full segment's worth is enough (Linux's "more
        // than one full frame received"): a full one and a small one.
        seq = seq.wrapping_add(full as u32);
        assert!(link.b.input(&piece(seq, full), now).is_empty());
        seq = seq.wrapping_add(full as u32);
        assert_eq!(link.b.input(&piece(seq, 56), now).len(), 1);
        seq = seq.wrapping_add(56);
        // Data going the other way carries the acknowledgement.
        assert!(link.b.input(&piece(seq, 10), now).is_empty());
        let (_, out) = link.b.send(b"reply", false, now).unwrap();
        assert_eq!((out.len(), out[0].ack), (1, seq.wrapping_add(10)));
        assert_eq!(
            link.b.deadline().filter(|&at| at <= now + DELAYED_ACK),
            None
        );
        // After a quiet spell, quick acknowledgements again.
        let later = now + Duration::from_secs(5);
        seq = seq.wrapping_add(10);
        assert_eq!(link.b.input(&piece(seq, 10), later).len(), 1);
    }

    #[test]
    fn nagle_and_the_cork_hold_back_small_segments() {
        let mut link = connected(0);
        let now = link.now;
        // The first small write goes; the next waits for its
        // acknowledgement, and goes with it.
        let (_, first) = link.a.send(b"a", false, now).unwrap();
        assert_eq!(first.len(), 1);
        let (_, second) = link.a.send(b"b", false, now).unwrap();
        assert!(second.is_empty());
        let acks = link.b.input(&first[0], now);
        let out = link.a.input(&acks[0], now);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].payload, b"b");
        link.run(out, Vec::new());
        // Without Nagle, both go at once.
        let mut options = link.a.options();
        options.nodelay = true;
        assert!(link.a.set_options(options, now).is_empty());
        let (_, first) = link.a.send(b"c", false, now).unwrap();
        let (_, second) = link.a.send(b"d", false, now).unwrap();
        assert_eq!((first.len(), second.len()), (1, 1));
        link.run([first, second].concat(), Vec::new());
        // A cork holds even the first, until it comes off.
        options.cork = true;
        link.a.set_options(options, now);
        let (_, held) = link.a.send(b"efg", false, now).unwrap();
        assert!(held.is_empty());
        // At most until the timer, with nothing in flight: the cork's
        // 200 ms ceiling.
        let ceiling = link.a.deadline().unwrap();
        assert_eq!(ceiling, now + link.a.rto);
        assert!(link.a.rto >= MIN_RTO);
        let out = link.a.timer(ceiling);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].payload, b"efg");
        link.run(out, Vec::new());
        assert_eq!(link.a.push_at, None);
        let (_, held) = link.a.send(b"efg", false, link.now).unwrap();
        assert!(held.is_empty());
        // A full segment is not held; taking the cork off sends the rest.
        let (_, full) = link.a.send(&pattern(1460), false, now).unwrap();
        assert_eq!(full.len(), 1);
        options.cork = false;
        let out = link.a.set_options(options, now);
        assert_eq!(out.len(), 1);
        link.run([full, out].concat(), Vec::new());
        let mut buffer = [0u8; 4096];
        let (len, _) = link.b.recv(&mut buffer, false).unwrap();
        assert_eq!(len, 4 + 3 + 1460 + 3);
    }

    #[test]
    fn keepalive_probes_find_a_dead_peer() {
        let options = Options {
            keepalive: true,
            keep_idle: Duration::from_secs(10),
            keep_interval: Duration::from_secs(2),
            keep_count: 3,
            ..Options::default()
        };
        let mut link = connected_with(0, &options, &Options::default(), |_| {});
        let start = link.now;
        assert_eq!(link.a.deadline(), Some(start + Duration::from_secs(10)));
        // A live peer answers each probe, and the connection stays.
        let probe = link.a.timer(start + Duration::from_secs(10));
        assert_eq!(probe.len(), 1);
        assert_eq!(probe[0].seq, link.a.snd_una.wrapping_sub(1));
        let answer = link.b.input(&probe[0], start + Duration::from_secs(10));
        assert_eq!(answer.len(), 1);
        link.a.input(&answer[0], start + Duration::from_secs(10));
        assert_eq!(link.a.deadline(), Some(start + Duration::from_secs(20)));
        // A dead one does not: three probes two seconds apart, then the end.
        let mut now = start + Duration::from_secs(20);
        let mut probes = 0;
        while link.a.error.is_none() {
            let out = link.a.timer(now);
            probes += usize::from(out.iter().all(|segment| segment.has(ACK)));
            now = link.a.deadline().unwrap_or(now);
        }
        assert_eq!((probes, link.a.error), (3, Some(Errno::ETIMEDOUT)));
        assert_eq!(now, start + Duration::from_secs(26));
    }

    /// Run A's timer alone, B dead, until A gives up: when, from `start`.
    fn gives_up(link: &mut Link, start: Duration) -> Duration {
        let mut now = link.now;
        while link.a.error.is_none() {
            link.a.timer(now);
            now = link.a.deadline().unwrap_or(now);
        }
        assert_eq!(link.a.error, Some(Errno::ETIMEDOUT));
        now - start
    }

    #[test]
    fn the_user_timeout_bounds_unanswered_data_and_handshakes() {
        let options = Options {
            user_timeout: Duration::from_secs(3),
            ..Options::default()
        };
        // Data B never acknowledges: three seconds from its sending, not
        // fifteen retries.
        let mut link = connected_with(0, &options, &Options::default(), |_| {});
        let start = link.now;
        link.a.send(b"lost", false, start).unwrap();
        assert_eq!(gives_up(&mut link, start), Duration::from_secs(3));
        // A long silence before the loss does not count.
        let mut link = connected_with(0, &options, &Options::default(), |_| {});
        let start = link.now + Duration::from_secs(60);
        link.now = start;
        link.a.send(b"lost", false, start).unwrap();
        assert_eq!(gives_up(&mut link, start), Duration::from_secs(3));
        // Nor does a loss repaired before: the clock starts again.
        let mut link = connected_with(0, &options, &Options::default(), |_| {});
        link.drop.push(link.a.snd_nxt);
        let data = pattern(100);
        assert!(transfer(&mut link, &data, true) == data);
        assert_eq!(link.a.retransmissions(), (1, 0));
        let start = link.now + Duration::from_secs(60);
        link.now = start;
        link.a.send(b"lost", false, start).unwrap();
        assert_eq!(gives_up(&mut link, start), Duration::from_secs(3));
        // Shorter than the timer: the tail probe and one timeout send it
        // again, as on Linux, and the end comes a moment after that.
        let brief = Options {
            user_timeout: Duration::from_millis(100),
            ..Options::default()
        };
        let mut link = connected_with(0, &brief, &Options::default(), |_| {});
        let start = link.now;
        link.a.send(b"lost", false, start).unwrap();
        let rto = link.a.rto;
        assert!(gives_up(&mut link, start) <= 2 * rto + Duration::from_millis(5));
        assert_eq!(link.a.retransmissions(), (2, 1));
        // Without it, the retries.
        let mut link = connected(0);
        let start = link.now;
        link.a.send(b"lost", false, start).unwrap();
        assert!(gives_up(&mut link, start) > Duration::from_secs(600));
        // A SYN unanswered: three seconds, not six retries.
        let (a, _) = Tcb::connect(40000, 80, 1, 1460, &options, Duration::ZERO);
        let (placeholder, _) = Tcb::connect(1, 1, 0, 1460, &options, Duration::ZERO);
        let mut link = super::tests::link(a, placeholder, Duration::ZERO);
        assert_eq!(gives_up(&mut link, Duration::ZERO), Duration::from_secs(3));
    }

    #[test]
    fn the_user_timeout_ends_probing_a_window_that_stays_shut() {
        let options = Options {
            user_timeout: Duration::from_secs(20),
            ..Options::default()
        };
        let small = Options {
            rcv_buf: 16 * 1024,
            ..Options::default()
        };
        let mut link = connected_with(0, &options, &small, |_| {});
        let data = pattern(64 * 1024);
        let mut offset = 0;
        while !out_is_stuck(&link) {
            let (taken, out) = link.a.send(&data[offset..], false, link.now).unwrap();
            offset += taken;
            link.run(out, Vec::new());
        }
        // B answers every probe and reads nothing: twenty seconds from
        // the first probe (the link runs the probes as time passes).
        for _ in 0..10 {
            if link.a.error.is_some() {
                break;
            }
            link.run(Vec::new(), Vec::new());
        }
        assert_eq!(link.a.error, Some(Errno::ETIMEDOUT));
        let first = link.a.probe_stamp.unwrap();
        assert_eq!(link.now - first, Duration::from_secs(20));
    }

    #[test]
    fn the_user_timeout_ends_keepalive_by_silence() {
        let options = Options {
            keepalive: true,
            keep_idle: Duration::from_secs(10),
            keep_interval: Duration::from_secs(2),
            keep_count: 9,
            user_timeout: Duration::from_secs(15),
            ..Options::default()
        };
        // Probes at 10, 12, 14 and 16 seconds of silence: the last finds
        // fifteen passed, before nine probes.
        let mut link = connected_with(0, &options, &Options::default(), |_| {});
        let start = link.now;
        assert_eq!(gives_up(&mut link, start), Duration::from_secs(16));
        assert_eq!(link.a.probes, 3);
    }

    #[test]
    fn closing_lasts_until_our_fin_is_acknowledged() {
        let mut link = connected(0);
        let now = link.now;
        assert!(!link.a.closing());
        // The FIN is lost once: FIN_WAIT_1 until it goes again and is
        // acknowledged.
        link.loss = 1;
        let fin = link.a.shutdown(now);
        assert!(link.a.closing());
        link.run(fin, Vec::new());
        link.loss = 0;
        assert!(link.a.closing());
        link.run(Vec::new(), Vec::new());
        assert_eq!(link.a.state, State::FinWait2);
        assert!(!link.a.closing());
        // A peer that closes first leaves us closing in LAST_ACK.
        let mut link = connected(0);
        let fin = link.b.shutdown(link.now);
        link.run(Vec::new(), fin);
        link.loss = 1;
        let fin = link.a.shutdown(link.now);
        assert_eq!(link.a.state, State::LastAck);
        assert!(link.a.closing());
        drop(fin);
    }

    #[test]
    fn peeking_leaves_the_data() {
        let mut link = connected(0);
        let (_, out) = link.a.send(b"look", false, link.now).unwrap();
        link.run(out, Vec::new());
        let mut buffer = [0u8; 8];
        assert_eq!(link.b.recv(&mut buffer, true).unwrap().0, 4);
        assert_eq!(link.b.recv(&mut buffer[..2], true).unwrap().0, 2);
        assert_eq!(link.b.recv(&mut buffer, false).unwrap().0, 4);
        assert_eq!(&buffer[..4], b"look");
        assert_eq!(link.b.recv(&mut buffer, true).err(), Some(Errno::EAGAIN));
    }

    #[test]
    fn a_small_read_from_a_full_buffer_opens_no_window() {
        let small = Options {
            rcv_buf: 16 * 1024,
            ..Options::default()
        };
        let mut link = connected_with(0, &Options::default(), &small, |_| {});
        let data = pattern(64 * 1024);
        let mut offset = 0;
        while let Ok((taken, out)) = link.a.send(&data[offset..], false, link.now) {
            offset += taken;
            link.run(out, Vec::new());
            if out_is_stuck(&link) {
                break;
            }
        }
        // Full, or a little over: a scaled window is rounded up rather than
        // shrunk, as Linux rounds it.
        let held = link.b.recv.len();
        assert!((16 * 1024..16 * 1024 + 1600).contains(&held), "{held}");
        // Room for less than a segment: not worth an update...
        let mut buffer = alloc::vec![0u8; held - 16 * 1024 + 1000];
        let (len, update) = link.b.recv(&mut buffer, false).unwrap();
        assert_eq!((len, update.len()), (buffer.len(), 0));
        assert_eq!(link.b.free(), 1000);
        // ...nor worth offering when B answers A's probe.
        let probe = link.a.timer(link.a.deadline().unwrap());
        let answer = link.b.input(&probe[0], link.now);
        assert_eq!(answer[0].window, 0);
        // Half the buffer read: now the window is worth telling.
        let mut buffer = alloc::vec![0u8; 8 * 1024];
        let (_, update) = link.b.recv(&mut buffer, false).unwrap();
        assert_eq!(update.len(), 1);
        assert!(usize::from(update[0].window) << link.b.rcv_shift >= 6 * 1024);
    }

    /// A has data it cannot send: B's window is closed.
    fn out_is_stuck(link: &Link) -> bool {
        link.a.snd_wnd == 0
    }

    #[test]
    fn a_window_that_opens_after_long_probing_is_used_at_once() {
        let small = Options {
            rcv_buf: 16 * 1024,
            ..Options::default()
        };
        let mut link = connected_with(0, &Options::default(), &small, |_| {});
        let data = pattern(64 * 1024);
        let mut offset = 0;
        while !out_is_stuck(&link) {
            let (taken, out) = link.a.send(&data[offset..], false, link.now).unwrap();
            offset += taken;
            link.run(out, Vec::new());
        }
        // B reads nothing for two minutes: A probes, backing off.
        let quiet = link.now + Duration::from_secs(120);
        while let Some(at) = link.a.deadline().filter(|&at| at < quiet) {
            link.now = at;
            let probe = link.a.timer(at);
            let answers: Vec<Segment> = probe.iter().flat_map(|p| link.b.input(p, at)).collect();
            for answer in answers {
                link.a.input(&answer, at);
            }
        }
        assert!(link.a.rto >= Duration::from_secs(30));
        assert_eq!(link.a.error, None);
        // B reads; A's next segment is lost. It goes again after one
        // ordinary timeout, not after the probes' backoff.
        link.now = quiet;
        let mut received = Vec::new();
        let mut buffer = alloc::vec![0u8; 64 * 1024];
        let (len, update) = link.b.recv(&mut buffer, false).unwrap();
        received.extend_from_slice(&buffer[..len]);
        link.drop.push(link.a.snd_nxt);
        let out: Vec<Segment> = update
            .iter()
            .flat_map(|u| link.a.input(u, link.now))
            .collect();
        assert!(!out.is_empty());
        assert!(link.a.rto_at.unwrap() <= quiet + Duration::from_secs(1));
        let before = link.a.retransmissions();
        link.run(out, Vec::new());
        assert!(link.drop.is_empty());
        // Repaired by one fast retransmission, without a timeout.
        let after = link.a.retransmissions();
        assert_eq!((after.0 - before.0, after.1 - before.1), (1, 0));
    }

    #[test]
    fn an_older_segment_does_not_change_the_window() {
        let mut link = connected(0);
        let now = link.now;
        let (_, out) = link.b.send(&pattern(2 * link.b.mss()), false, now).unwrap();
        assert_eq!(out.len(), 2);
        let (mut first, mut second) = (out[0].clone(), out[1].clone());
        first.window = 100;
        second.window = 200;
        // The later segment comes first; the earlier one's window is old.
        link.a.input(&second, now);
        link.a.input(&first, now);
        assert_eq!(link.a.snd_wnd, 200 << link.a.snd_shift);
    }

    #[test]
    fn timestamps_are_agreed_echoed_and_old_duplicates_dropped() {
        let mut link = connected(0);
        assert!(link.a.ts_ok && link.b.ts_ok);
        // Room for the option comes out of every segment's data.
        assert_eq!(link.a.mss(), 1460 - TIMESTAMP_ROOM);
        let start = link.now;
        let (_, old) = link.a.send(b"first", false, start).unwrap();
        let (value, _) = old[0].timestamp.unwrap();
        assert_eq!(value, link.a.ts_value());
        let answer = link.b.input(&old[0], start);
        // B echoes what A sent.
        assert_eq!(answer[0].timestamp.unwrap().1, value);
        link.run(Vec::new(), answer);
        // Later data moves B's latest timestamp on.
        link.now += Duration::from_secs(3);
        let now = link.now;
        let (_, later) = link.a.send(b"second", false, now).unwrap();
        let acks = link.b.input(&later[0], now);
        link.run(Vec::new(), acks);
        assert_eq!(link.b.ts_recent, later[0].timestamp.unwrap().0);
        // A segment with an older timestamp is an old duplicate even
        // where its sequence numbers fit (they may have wrapped): its data
        // is dropped, and B says where it is.
        let mut stale = old[0].clone();
        stale.seq = link.b.rcv_nxt;
        stale.ack = link.a.rcv_nxt;
        let expected = link.b.rcv_nxt;
        let answer = link.b.input(&stale, now);
        assert_eq!(link.b.rcv_nxt, expected);
        assert_eq!((answer.len(), answer[0].ack), (1, expected));
        // A reset is taken whatever its timestamp.
        let mut reset = stale.clone();
        reset.flags = RST;
        reset.payload.clear();
        link.b.input(&reset, now);
        assert_eq!(link.b.state, State::Closed);

        // A peer that offers none gets none, and its segments have room.
        let options = Options {
            timestamps: false,
            ..Options::default()
        };
        let plain = connected_with(0, &Options::default(), &options, |_| {});
        assert!(!plain.a.ts_ok && !plain.b.ts_ok);
        assert_eq!(plain.a.mss(), 1460);
    }

    #[test]
    fn a_lost_tail_is_rescued_in_recovery() {
        // One loss in the window and the very last segment: the first is
        // repaired by fast retransmit, the last by the rescue, and no
        // timer runs out.
        let last = 300 * (1460 - TIMESTAMP_ROOM) - 1;
        assert_eq!(recover_from_bytes(&[290], &[last], false), (2, 0));
    }

    #[test]
    fn duplicates_are_reported_and_a_needless_cut_undone() {
        let mut link = connected(0);
        let now = link.now;
        let mss = link.a.mss();
        let (_, out) = link.a.send(&pattern(6 * mss), false, now).unwrap();
        assert_eq!(out.len(), 6);
        let window = link.a.cwnd;
        // The first is late, not lost: B reports the rest, and A takes it
        // for lost and sends it again, cutting its window.
        let mut acks = Vec::new();
        for segment in &out[1..] {
            acks.extend(link.b.input(segment, now));
        }
        // Only B's last acknowledgement reaches A, with all B holds: the
        // first segment alone is missing.
        let again = link.a.input(acks.last().unwrap(), now);
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].seq, out[0].seq);
        assert!(link.a.cwnd < window);
        // The original arrives, then the copy: B reports the copy as a
        // duplicate, below its acknowledgement, first.
        let late = link.b.input(&out[0], now);
        let copy = link.b.input(&again[0], now);
        let end = out[0].seq.wrapping_add(mss as u32);
        assert_eq!(copy[0].sack[0], (out[0].seq, end));
        assert!(at_or_before(end, copy[0].ack));
        // A learns that its one retransmission was needless: the cut is
        // undone.
        for ack in late.iter().chain(&copy) {
            link.a.input(ack, now);
        }
        assert_eq!(link.a.undone(), 1);
        assert!(link.a.cwnd >= window);
        // The next acknowledgement reports no duplicate.
        let (_, more) = link.a.send(b"more", false, now).unwrap();
        let ack = link.b.input(&more[0], now + DELAYED_ACK);
        link.run(Vec::new(), ack);
        assert!(
            link.b
                .timer(link.now + DELAYED_ACK)
                .iter()
                .all(|s| s.sack.is_empty())
        );
    }

    #[test]
    fn nagle_holds_one_short_segment_at_a_time() {
        let mut link = connected(0);
        let now = link.now;
        let mss = link.a.mss();
        // Full segments in flight hold no short one back (Minshall), so the
        // tail of a write goes with it.
        let (_, first) = link.a.send(&pattern(2 * mss + 10), false, now).unwrap();
        assert_eq!(first.len(), 3);
        // The next short piece waits for the short one in flight, and
        // goes when it is acknowledged, before any timer.
        let (_, out) = link.a.send(b"tail", false, now).unwrap();
        assert!(out.is_empty());
        link.run(first, Vec::new());
        assert_eq!(link.b.recv.len(), 2 * mss + 10 + 4);
        assert_eq!(link.a.retransmissions(), (0, 0));
        assert!(link.now < now + MIN_RTO);
    }

    #[test]
    fn windows_do_not_cut_segments() {
        // A window that is not a multiple of the segments, as a peer
        // without window scaling has it.
        let big = Options {
            rcv_buf: 1 << 20,
            snd_buf: 1 << 20,
            ..Options::default()
        };
        let (a, mut syn) = Tcb::connect(40000, 80, 1, 1460, &big, Duration::ZERO);
        syn.window_scale = None;
        let (b, syn_ack) = Tcb::accept(80, &syn, 9, 1460, &big, Duration::ZERO);
        let mut link = super::tests::link(a, b, Duration::ZERO);
        link.run(Vec::new(), alloc::vec![syn_ack]);
        assert_ne!(link.a.snd_wnd as usize % link.a.mss(), 0);

        let data = pattern(3 << 20);
        let (mut offset, mut received, mut short) = (0, Vec::new(), 0);
        let mut wire = alloc::collections::VecDeque::new();
        let mut buffer = alloc::vec![0u8; 1 << 16];
        while received.len() < data.len() {
            if let Ok((taken, out)) = link.a.send(&data[offset..], false, link.now) {
                offset += taken;
                wire.extend(out);
            }
            // One segment at a time: every acknowledgement moves the window
            // by what it was for.
            let answers = match wire.pop_front() {
                Some(segment) => {
                    short += usize::from(segment.payload.len() < link.a.mss());
                    link.now += Duration::from_micros(50);
                    link.b.input(&segment, link.now)
                }
                None => {
                    link.now = link
                        .a
                        .deadline()
                        .into_iter()
                        .chain(link.b.deadline())
                        .min()
                        .unwrap();
                    wire.extend(link.a.timer(link.now));
                    link.b.timer(link.now)
                }
            };
            for answer in answers {
                wire.extend(link.a.input(&answer, link.now));
            }
            while let Ok((len @ 1.., _)) = link.b.recv(&mut buffer, false) {
                received.extend_from_slice(&buffer[..len]);
            }
        }
        assert!(received == data);
        // The ends of what the application wrote at once.
        assert!(short <= 4, "{short} short segments");
        assert_eq!(link.a.retransmissions(), (0, 0));

        link.run(wire.into(), Vec::new());

        // Nor does it wait for ever for a peer with little room.
        link.a.snd_wnd = 300;
        link.a.max_wnd = 500;
        link.a.mss = 1000;
        let (_, out) = link.a.send(&pattern(2000), false, link.now).unwrap();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].payload.len(), 300);
    }

    #[test]
    fn nothing_sent_again_is_timed_and_a_timeout_forgets_sack() {
        // Without timestamps nothing tells which time an acknowledgement
        // is for (Karn); with them the echo times the retransmission.
        assert_eq!(timed_late(false), None);
        assert_eq!(timed_late(true), Some(Duration::from_secs(5)));
    }

    /// Lose a segment, let the timer send it again and its acknowledgement
    /// come 5 s later: the round trip measured from that, if any.
    fn timed_late(timestamps: bool) -> Option<Duration> {
        let options = Options {
            timestamps,
            ..Options::default()
        };
        let mut link = connected_with(0, &options, &options, |_| {});
        assert_eq!((link.a.ts_ok, link.b.ts_ok), (timestamps, timestamps));
        let handshake = link.a.rtt();
        let now = link.now;
        let (_, out) = link.a.send(&pattern(3 * link.a.mss()), false, now).unwrap();
        assert_eq!(out.len(), 3);
        // B holds the last two; the first is lost.
        let acks: Vec<Segment> = out[1..].iter().flat_map(|s| link.b.input(s, now)).collect();
        for ack in &acks {
            link.a.input(ack, now);
        }
        assert_eq!(link.a.scoreboard.len(), 1);
        // The timer runs out; the scoreboard goes, and the first segment
        // goes again.
        let at = link.a.deadline().unwrap();
        let again = link.a.timer(at);
        assert!(link.a.scoreboard.is_empty());
        assert_eq!(again[0].seq, out[0].seq);
        // And RACK's record: what goes again now is not timed by it.
        assert!(link.a.xmits.is_empty() && link.a.rack.is_none());
        assert_eq!(link.a.lost_below(), link.a.snd_una);
        // Its acknowledgement, much later, says nothing of the round trip.
        let late = at + Duration::from_secs(5);
        let acks: Vec<Segment> = again.iter().flat_map(|s| link.b.input(s, late)).collect();
        for ack in &acks {
            link.a.input(ack, late);
        }
        assert_eq!(link.a.snd_una, link.a.snd_max);
        if link.a.rtt() == handshake {
            None
        } else {
            // The only sample after the handshake's, of nothing.
            Some(link.a.srtt.unwrap() * 8 - handshake.unwrap().0 * 7)
        }
    }
}
