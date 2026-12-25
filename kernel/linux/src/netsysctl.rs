// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `/proc/sys/net/ipv4`: the TCP settings a new socket starts with, as
//! Linux's `net.ipv4.tcp_*` sysctls set them. The values are Kestrel's
//! own defaults (its buffers start larger than Linux's); writing one
//! changes the sockets made after, as on Linux.
//!
//! `tcp_ecn` takes Linux's six values; Kestrel has no accurate ECN, so 3
//! and 4 (AccECN asked for) ask for RFC 3168 ECN, which is what Linux
//! falls back to with a peer that lacks it, and 5 only agrees.

use kestrel_net::tcp::Options;

/// The files and what they hold before anything is written.
pub const DEFAULTS: [(&str, &str); 6] = [
    ("tcp_ecn", "2\n"),
    ("tcp_moderate_rcvbuf", "1\n"),
    ("tcp_rmem", "4096\t262144\t6291456\n"),
    ("tcp_timestamps", "1\n"),
    ("tcp_tw_reuse", "2\n"),
    ("tcp_wmem", "4096\t262144\t4194304\n"),
];

/// The values Linux takes for a file holding one number.
pub fn range(name: &str) -> Option<(i64, i64)> {
    Some(match name {
        "tcp_ecn" => (0, 5),
        "tcp_moderate_rcvbuf" => (0, 1),
        "tcp_timestamps" => (0, 2),
        "tcp_tw_reuse" => (0, 2),
        _ => return None,
    })
}

/// Whether `text` may be written to `name`: in range, and for the buffer
/// triples three positive sizes.
pub fn valid(name: &str, text: &str) -> bool {
    let numbers: Option<alloc::vec::Vec<i64>> = text
        .split_whitespace()
        .map(|word| word.parse().ok())
        .collect();
    let Some(numbers) = numbers else {
        return false;
    };
    match (range(name), numbers.as_slice()) {
        (Some((low, high)), [value]) => (low..=high).contains(value),
        (Some(_), _) => false,
        (None, [min, default, max]) => *min > 0 && *default > 0 && *max > 0,
        (None, _) => false,
    }
}

/// The options of a new TCP socket, each setting read through `read`
/// (`None`: its default).
pub fn tcp_options(read: impl Fn(&str) -> Option<alloc::string::String>) -> Options {
    let value = |name: &str| -> alloc::vec::Vec<u64> {
        let fallback = DEFAULTS
            .iter()
            .find(|&&(file, _)| file == name)
            .map_or("", |&(_, text)| text);
        let text = read(name).unwrap_or_else(|| alloc::string::String::from(fallback));
        text.split_whitespace()
            .filter_map(|word| word.parse().ok())
            .collect()
    };
    let one = |name: &str| value(name).first().copied().unwrap_or(0);
    let triple = |name: &str| match value(name).as_slice() {
        &[_, default, max] => Some((default as usize, max as usize)),
        _ => None,
    };
    let mut options = Options {
        timestamps: one("tcp_timestamps") != 0,
        ecn: match one("tcp_ecn") {
            0 => 0,
            1 | 3 | 4 => 1,
            _ => 2,
        },
        tw_reuse: one("tcp_tw_reuse").min(2) as u8,
        moderate_rcvbuf: one("tcp_moderate_rcvbuf") != 0,
        ..Options::default()
    };
    if let Some((default, max)) = triple("tcp_rmem") {
        options.rcv_buf = default.min(max);
        options.rcv_buf_limit = max;
    }
    if let Some((default, max)) = triple("tcp_wmem") {
        options.snd_buf = default.min(max);
        options.snd_buf_limit = max;
    }
    options
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::String;

    #[test]
    fn the_defaults_are_the_stacks() {
        assert_eq!(tcp_options(|_| None), Options::default());
    }

    #[test]
    fn written_settings_reach_new_sockets() {
        let written = |name: &str| {
            Some(String::from(match name {
                "tcp_ecn" => "3",
                "tcp_timestamps" => "0",
                "tcp_tw_reuse" => "1",
                "tcp_moderate_rcvbuf" => "0",
                "tcp_rmem" => "4096 87380 1000000",
                _ => "4096\t16384\t2000000\n",
            }))
        };
        let options = tcp_options(written);
        assert_eq!(
            (options.ecn, options.timestamps, options.tw_reuse),
            (1, false, 1)
        );
        assert!(!options.moderate_rcvbuf);
        assert_eq!((options.rcv_buf, options.rcv_buf_limit), (87380, 1_000_000));
        assert_eq!((options.snd_buf, options.snd_buf_limit), (16384, 2_000_000));
        let ecn = |value: &'static str| {
            tcp_options(|name| (name == "tcp_ecn").then(|| String::from(value))).ecn
        };
        assert_eq!(
            [ecn("0"), ecn("1"), ecn("2"), ecn("4"), ecn("5")],
            [0, 1, 2, 1, 2]
        );
    }

    #[test]
    fn writes_are_checked_as_linux_checks_them() {
        assert!(valid("tcp_ecn", "5\n") && !valid("tcp_ecn", "6") && !valid("tcp_ecn", "-1"));
        assert!(valid("tcp_tw_reuse", "0") && !valid("tcp_tw_reuse", "3"));
        assert!(!valid("tcp_timestamps", "1 1") && !valid("tcp_timestamps", "on"));
        assert!(valid("tcp_rmem", "4096 131072 6291456"));
        assert!(!valid("tcp_rmem", "4096 131072") && !valid("tcp_wmem", "0 1 2"));
    }
}
