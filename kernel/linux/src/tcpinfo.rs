// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `TCP_INFO`: Linux's `struct tcp_info` (`include/uapi/linux/tcp.h`) as
//! Linux 7.3.5 lays it out, 280 bytes, from what the stack says of a
//! connection. A program built against an older header asks for fewer
//! bytes and gets the start; one built against a newer gets these 280 and
//! the length says so, as on Linux.
//!
//! Left at zero, as Linux leaves them when it does not keep them: the
//! fast-open bits, `fackets`, `last_ack_sent`, the delivery rate and its
//! busy, window-limited and buffer-limited times, the rehash count, and
//! the accurate-ECN counters (Kestrel speaks RFC 3168 ECN only).

use kestrel_net::tcp::Info;

/// The size of the structure.
pub const SIZE: usize = 280;

/// The structure, in the machine's byte order (little-endian on both of
/// Kestrel's architectures).
pub fn encode(info: &Info) -> [u8; SIZE] {
    let mut out = [0u8; SIZE];
    out[..8].copy_from_slice(&[
        info.state,
        info.ca_state,
        info.retransmits,
        info.probes,
        info.backoff,
        info.options,
        // `tcpi_snd_wscale : 4, tcpi_rcv_wscale : 4`
        (info.snd_wscale & 0xf) | (info.rcv_wscale << 4),
        // `tcpi_delivery_rate_app_limited`, `tcpi_fastopen_client_fail`
        0,
    ]);
    let words = [
        info.rto,
        info.ato,
        info.snd_mss,
        info.rcv_mss,
        info.unacked,
        info.sacked,
        info.lost,
        info.retrans,
        0, // fackets
        info.last_data_sent,
        0, // last_ack_sent
        info.last_data_recv,
        info.last_ack_recv,
        info.pmtu,
        info.rcv_ssthresh,
        info.rtt,
        info.rttvar,
        info.snd_ssthresh,
        info.snd_cwnd,
        info.advmss,
        info.reordering,
        info.rcv_rtt,
        info.rcv_space,
        info.total_retrans,
    ];
    put32(&mut out, 8, &words);
    put64(
        &mut out,
        104,
        &[
            info.pacing_rate,
            info.max_pacing_rate,
            info.bytes_acked,
            info.bytes_received,
        ],
    );
    put32(
        &mut out,
        136,
        &[
            info.segs_out,
            info.segs_in,
            info.notsent_bytes,
            info.min_rtt,
            info.data_segs_in,
            info.data_segs_out,
        ],
    );
    // delivery_rate, busy_time, rwnd_limited, sndbuf_limited stay zero.
    put32(&mut out, 192, &[info.delivered, info.delivered_ce]);
    put64(&mut out, 200, &[info.bytes_sent, info.bytes_retrans]);
    put32(
        &mut out,
        216,
        &[
            info.dsack_dups,
            info.reord_seen,
            info.rcv_ooopack,
            info.snd_wnd,
            info.rcv_wnd,
            0, // rehash
        ],
    );
    out[240..242].copy_from_slice(&info.total_rto.to_le_bytes());
    out[242..244].copy_from_slice(&info.total_rto_recoveries.to_le_bytes());
    put32(&mut out, 244, &[info.total_rto_time, info.received_ce]);
    // The accurate-ECN byte counts, 252 to 276, stay zero. Then
    // `tcpi_ecn_mode : 2, tcpi_accecn_opt_seen : 2,
    // tcpi_accecn_fail_mode : 4, tcpi_options2 : 24`.
    put32(&mut out, 276, &[u32::from(info.ecn_mode & 3)]);
    out
}

fn put32(out: &mut [u8], at: usize, values: &[u32]) {
    for (index, value) in values.iter().enumerate() {
        out[at + 4 * index..at + 4 * index + 4].copy_from_slice(&value.to_le_bytes());
    }
}

fn put64(out: &mut [u8], at: usize, values: &[u64]) {
    for (index, value) in values.iter().enumerate() {
        out[at + 8 * index..at + 8 * index + 8].copy_from_slice(&value.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u32_at(out: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(out[at..at + 4].try_into().unwrap())
    }

    fn u64_at(out: &[u8], at: usize) -> u64 {
        u64::from_le_bytes(out[at..at + 8].try_into().unwrap())
    }

    /// Every field lands at its offset in Linux 7.3.5's structure: each
    /// gets a value of its own, and each offset is read back.
    #[test]
    fn fields_sit_where_linux_has_them() {
        let info = Info {
            state: 1,
            ca_state: 3,
            retransmits: 4,
            probes: 5,
            backoff: 6,
            options: 7,
            snd_wscale: 9,
            rcv_wscale: 7,
            rto: 101,
            ato: 102,
            snd_mss: 103,
            rcv_mss: 104,
            unacked: 105,
            sacked: 106,
            lost: 107,
            retrans: 108,
            last_data_sent: 110,
            last_data_recv: 112,
            last_ack_recv: 113,
            pmtu: 114,
            rcv_ssthresh: 115,
            rtt: 116,
            rttvar: 117,
            snd_ssthresh: 118,
            snd_cwnd: 119,
            advmss: 120,
            reordering: 121,
            rcv_rtt: 122,
            rcv_space: 123,
            total_retrans: 124,
            pacing_rate: 201,
            max_pacing_rate: 202,
            bytes_acked: 203,
            bytes_received: 204,
            segs_out: 301,
            segs_in: 302,
            notsent_bytes: 303,
            min_rtt: 304,
            data_segs_in: 305,
            data_segs_out: 306,
            delivered: 401,
            delivered_ce: 402,
            bytes_sent: 403,
            bytes_retrans: 404,
            dsack_dups: 501,
            reord_seen: 502,
            rcv_ooopack: 503,
            snd_wnd: 504,
            rcv_wnd: 505,
            total_rto: 601,
            total_rto_recoveries: 602,
            total_rto_time: 603,
            received_ce: 604,
            ecn_mode: 1,
        };
        let out = encode(&info);
        assert_eq!(&out[..8], &[1, 3, 4, 5, 6, 7, 9 | 7 << 4, 0]);
        let words: [u32; 24] = core::array::from_fn(|index| u32_at(&out, 8 + 4 * index));
        assert_eq!(
            words,
            [
                101, 102, 103, 104, 105, 106, 107, 108, 0, 110, 0, 112, 113, 114, 115, 116, 117,
                118, 119, 120, 121, 122, 123, 124
            ]
        );
        assert_eq!(
            [104, 112, 120, 128].map(|at| u64_at(&out, at)),
            [201, 202, 203, 204]
        );
        assert_eq!(
            [136, 140, 144, 148, 152, 156].map(|at| u32_at(&out, at)),
            [301, 302, 303, 304, 305, 306]
        );
        assert_eq!([160, 168, 176, 184].map(|at| u64_at(&out, at)), [0; 4]);
        assert_eq!([192, 196].map(|at| u32_at(&out, at)), [401, 402]);
        assert_eq!([200, 208].map(|at| u64_at(&out, at)), [403, 404]);
        assert_eq!(
            [216, 220, 224, 228, 232, 236].map(|at| u32_at(&out, at)),
            [501, 502, 503, 504, 505, 0]
        );
        assert_eq!(u16::from_le_bytes([out[240], out[241]]), 601);
        assert_eq!(u16::from_le_bytes([out[242], out[243]]), 602);
        assert_eq!([244, 248].map(|at| u32_at(&out, at)), [603, 604]);
        assert!(out[252..276].iter().all(|&byte| byte == 0));
        assert_eq!(u32_at(&out, 276), 1);
    }
}
