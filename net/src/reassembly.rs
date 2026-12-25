// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! IPv4 reassembly (RFC 791, RFC 815), with Linux's rules: the pieces of
//! a packet have 30 seconds from the first one to arrive, a piece that
//! lies wholly inside one already held is a duplicate and is ignored,
//! and any other overlap drops the whole packet (overlapping fragments
//! are an attack, never a network's doing). Pieces held together take at
//! most 4 MiB; beyond that, pieces of new packets are dropped.
//!
//! IPv6 fragments are not reassembled: IPv6 runs only on loopback, which
//! never fragments.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::time::Duration;

use crate::wire::{Fragment, checksum};

/// How long the pieces of a packet wait for the rest (Linux's
/// `IP_FRAG_TIME`).
pub const TIMEOUT: Duration = Duration::from_secs(30);
/// What all pieces held may take (Linux's `ipfrag_high_thresh`).
pub const LIMIT: usize = 4 * 1024 * 1024;
/// What a piece costs besides its payload, so that a flood of tiny ones
/// cannot hold much more than the limit.
const OVERHEAD: usize = 64;

type Key = ([u8; 4], [u8; 4], u8, u16);

struct Partial {
    /// The first piece's header, once it has come.
    header: Option<Vec<u8>>,
    /// Pieces by offset; they never overlap.
    pieces: BTreeMap<usize, Vec<u8>>,
    /// The payload's length, once the last piece has come.
    total: Option<usize>,
    /// The end of the farthest piece so far.
    end: usize,
    cost: usize,
    deadline: Duration,
    /// A piece came with congestion experienced, which the whole packet
    /// then carries (RFC 3168 5.3).
    congested: bool,
}

/// Packets being put together.
#[derive(Default)]
pub struct Reassembly {
    partials: BTreeMap<Key, Partial>,
    cost: usize,
}

impl Reassembly {
    pub fn new() -> Reassembly {
        Reassembly::default()
    }

    fn drop_partial(&mut self, key: &Key) {
        if let Some(partial) = self.partials.remove(key) {
            self.cost -= partial.cost;
        }
    }

    /// A piece arrived: the whole packet, if it is now complete.
    pub fn insert(&mut self, fragment: Fragment, now: Duration) -> Option<Vec<u8>> {
        let key = fragment.key;
        let offset = fragment.offset;
        let mut end = offset + fragment.payload.len();
        if fragment.more {
            // Every piece but the last is whole 8-byte blocks; Linux cuts
            // off what is over.
            end &= !7;
            if end <= offset {
                return None;
            }
        }
        if fragment.header.len() + end > usize::from(u16::MAX) {
            // Larger than any IPv4 packet: the old "ping of death".
            self.drop_partial(&key);
            return None;
        }
        let cost = end - offset + OVERHEAD;
        if !self.partials.contains_key(&key) {
            if self.cost + cost > LIMIT {
                return None;
            }
            self.partials.insert(
                key,
                Partial {
                    header: None,
                    pieces: BTreeMap::new(),
                    total: None,
                    end: 0,
                    cost: 0,
                    deadline: now + TIMEOUT,
                    congested: false,
                },
            );
        }
        let partial = self.partials.get_mut(&key).expect("just made");
        let inconsistent = if fragment.more {
            partial.total.is_some_and(|total| end > total)
        } else {
            partial.total.is_some_and(|total| total != end) || end < partial.end
        };
        let before = partial.pieces.range(..=offset).next_back();
        let after = partial.pieces.range(offset + 1..end).next();
        let inside = before.is_some_and(|(&at, piece)| at + piece.len() >= end);
        let overlaps =
            before.is_some_and(|(&at, piece)| at + piece.len() > offset) || after.is_some();
        if inside && !inconsistent {
            return None;
        }
        if overlaps || inconsistent {
            self.drop_partial(&key);
            return None;
        }
        if self.cost + cost > LIMIT {
            return None;
        }
        let mut payload = fragment.payload;
        payload.truncate(end - offset);
        partial.pieces.insert(offset, payload);
        partial.congested |= fragment.header[1] & 3 == crate::wire::CE;
        partial.cost += cost;
        self.cost += cost;
        partial.end = partial.end.max(end);
        if !fragment.more {
            partial.total = Some(end);
        }
        if offset == 0 {
            partial.header = Some(fragment.header);
        }
        let (Some(total), Some(_)) = (partial.total, &partial.header) else {
            return None;
        };
        let mut reached = 0;
        for (&at, piece) in &partial.pieces {
            if at != reached {
                return None;
            }
            reached += piece.len();
        }
        if reached != total {
            return None;
        }
        let partial = self.partials.remove(&key).expect("found above");
        self.cost -= partial.cost;
        let mut packet = partial.header.expect("checked above");
        let header_len = packet.len();
        if partial.congested {
            packet[1] |= crate::wire::CE;
        }
        for piece in partial.pieces.into_values() {
            packet.extend_from_slice(&piece);
        }
        let len = packet.len() as u16;
        packet[2..4].copy_from_slice(&len.to_be_bytes());
        // Keep "don't fragment"; the offset and more-fragments go.
        packet[6] &= 0x40;
        packet[7] = 0;
        packet[10..12].copy_from_slice(&[0, 0]);
        let sum = checksum(&[&packet[..header_len]]);
        packet[10..12].copy_from_slice(&sum.to_be_bytes());
        Some(packet)
    }

    /// Drop the packets whose time ran out. Returns, of those whose first
    /// piece had come, that piece's header and first 8 bytes, which the
    /// ICMP "fragment reassembly time exceeded" error quotes.
    pub fn expire(&mut self, now: Duration) -> Vec<Vec<u8>> {
        let expired: Vec<Key> = self
            .partials
            .iter()
            .filter(|(_, partial)| partial.deadline <= now)
            .map(|(&key, _)| key)
            .collect();
        let mut quoted = Vec::new();
        for key in expired {
            let partial = self.partials.remove(&key).expect("listed above");
            self.cost -= partial.cost;
            if let (Some(mut header), Some(first)) = (partial.header, partial.pieces.get(&0)) {
                header.extend_from_slice(&first[..first.len().min(8)]);
                quoted.push(header);
            }
        }
        quoted
    }

    /// When [`expire`](Reassembly::expire) next has work.
    pub fn deadline(&self) -> Option<Duration> {
        self.partials.values().map(|partial| partial.deadline).min()
    }

    /// What the pieces held cost, for tests.
    pub fn cost(&self) -> usize {
        self.cost
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::{Packet, mapped};

    const A: [u8; 4] = [10, 0, 2, 2];
    const B: [u8; 4] = [10, 0, 2, 15];

    fn packet(len: usize) -> Vec<u8> {
        Packet {
            source: mapped(A),
            destination: mapped(B),
            protocol: 17,
            ecn: crate::wire::NOT_ECT,
            payload: (0..len).map(|i| (i * 7 + i / 251) as u8).collect(),
        }
        .encode(0x4242)
    }

    /// `packet` cut as a sender with a link of `mtu` cuts it.
    fn cut(packet: &[u8], mtu: usize) -> Vec<Fragment> {
        let step = (mtu - 20) & !7;
        let payload = &packet[20..];
        let mut pieces = Vec::new();
        let mut offset = 0;
        while offset < payload.len() {
            let end = (offset + step).min(payload.len());
            let mut piece = packet[..20].to_vec();
            piece.extend_from_slice(&payload[offset..end]);
            let len = piece.len() as u16;
            piece[2..4].copy_from_slice(&len.to_be_bytes());
            let more = if end < payload.len() { 0x2000 } else { 0 };
            piece[6..8].copy_from_slice(&(more | (offset / 8) as u16).to_be_bytes());
            piece[10..12].copy_from_slice(&[0, 0]);
            let sum = checksum(&[&piece[..20]]);
            piece[10..12].copy_from_slice(&sum.to_be_bytes());
            pieces.push(Fragment::decode(&piece).expect("a fragment"));
            offset = end;
        }
        pieces
    }

    /// The packet as reassembly gives it back: "don't fragment" cleared,
    /// as the pieces had it.
    fn whole(packet: &[u8]) -> Vec<u8> {
        let mut packet = packet.to_vec();
        packet[6] = 0;
        packet[10..12].copy_from_slice(&[0, 0]);
        let sum = checksum(&[&packet[..20]]);
        packet[10..12].copy_from_slice(&sum.to_be_bytes());
        packet
    }

    #[test]
    fn congestion_on_any_piece_marks_the_packet() {
        let original = packet(4000);
        let now = Duration::from_secs(1);
        for marked in [None, Some(0), Some(2)] {
            let mut pieces = cut(&original, 1500);
            if let Some(index) = marked {
                pieces[index].header[1] |= crate::wire::CE;
            }
            let mut reassembly = Reassembly::new();
            let done = pieces
                .into_iter()
                .find_map(|piece| reassembly.insert(piece, now))
                .unwrap();
            let ecn = Packet::decode(&done).unwrap().ecn;
            let expected = if marked.is_some() {
                crate::wire::CE
            } else {
                crate::wire::NOT_ECT
            };
            assert_eq!(ecn, expected, "{marked:?}");
        }
    }

    #[test]
    fn pieces_in_any_order_make_the_packet() {
        let original = packet(4000);
        let pieces = cut(&original, 1500);
        assert_eq!(pieces.len(), 3);
        let now = Duration::from_secs(1);
        for order in [[0, 1, 2], [2, 1, 0], [1, 2, 0], [2, 0, 1]] {
            let mut reassembly = Reassembly::new();
            let mut done = None;
            for (step, &index) in order.iter().enumerate() {
                let result = reassembly.insert(pieces[index].clone(), now);
                assert_eq!(result.is_some(), step == 2, "order {order:?}");
                done = done.or(result);
            }
            let done = done.unwrap();
            assert_eq!(done, whole(&original));
            assert_eq!(Packet::decode(&done).unwrap().payload, original[20..]);
            assert_eq!((reassembly.cost(), reassembly.deadline()), (0, None));
        }
    }

    #[test]
    fn duplicates_are_ignored_and_overlaps_drop_the_packet() {
        let original = packet(4000);
        let pieces = cut(&original, 1500);
        let now = Duration::ZERO;
        let mut reassembly = Reassembly::new();
        assert_eq!(reassembly.insert(pieces[0].clone(), now), None);
        // The same piece again, or a piece of it: nothing changes.
        assert_eq!(reassembly.insert(pieces[0].clone(), now), None);
        let mut part = pieces[0].clone();
        part.offset = 8;
        part.payload = part.payload[8..16].to_vec();
        assert_eq!(reassembly.insert(part, now), None);
        assert_eq!(reassembly.insert(pieces[1].clone(), now), None);
        assert_eq!(
            reassembly.insert(pieces[2].clone(), now),
            Some(whole(&original))
        );

        // A piece that reaches into another drops what was held.
        let mut reassembly = Reassembly::new();
        reassembly.insert(pieces[0].clone(), now);
        let mut overlapping = pieces[1].clone();
        overlapping.offset -= 8;
        assert_eq!(reassembly.insert(overlapping, now), None);
        assert_eq!(reassembly.cost(), 0);
        reassembly.insert(pieces[1].clone(), now);
        assert_eq!(reassembly.insert(pieces[2].clone(), now), None);
        // Overlapping from below, too.
        let mut reassembly = Reassembly::new();
        reassembly.insert(pieces[1].clone(), now);
        let mut longer = pieces[0].clone();
        longer.payload.extend_from_slice(&[0; 8]);
        assert_eq!(reassembly.insert(longer, now), None);
        assert_eq!(reassembly.cost(), 0);

        // Two different ends, or data past the end: dropped as well.
        let mut reassembly = Reassembly::new();
        reassembly.insert(pieces[2].clone(), now);
        let mut early_end = pieces[1].clone();
        early_end.more = false;
        assert_eq!(reassembly.insert(early_end, now), None);
        assert_eq!(reassembly.cost(), 0);
    }

    #[test]
    fn too_large_and_too_much_are_refused() {
        let now = Duration::ZERO;
        let mut reassembly = Reassembly::new();
        // A last piece that would end past 65535 bytes.
        let mut piece = cut(&packet(4000), 1500)[2].clone();
        piece.offset = 65528;
        assert_eq!(reassembly.insert(piece, now), None);
        assert_eq!(reassembly.cost(), 0);
        // Pieces of many packets fill the limit; then new ones are
        // refused until time runs out.
        let first = cut(&packet(4000), 1500)[0].clone();
        let mut held = 0;
        for id in 0..u16::MAX {
            let mut piece = first.clone();
            piece.key.3 = id;
            reassembly.insert(piece, now);
            if reassembly.cost() == held {
                break;
            }
            held = reassembly.cost();
        }
        assert!(held <= LIMIT && held > LIMIT - 2000, "{held}");
        // Expiry quotes the first pieces' headers and first 8 bytes.
        let quoted = reassembly.expire(now + TIMEOUT);
        assert_eq!(quoted.len(), held / (1480 + OVERHEAD));
        assert_eq!(quoted[0].len(), 28);
        assert_eq!(&quoted[0][20..], &first.payload[..8]);
        assert_eq!((reassembly.cost(), reassembly.deadline()), (0, None));
    }

    #[test]
    fn time_runs_out_from_the_first_piece() {
        let pieces = cut(&packet(4000), 1500);
        let mut reassembly = Reassembly::new();
        let start = Duration::from_secs(5);
        // The first piece to come is not the packet's first: nothing to
        // quote when time runs out.
        reassembly.insert(pieces[1].clone(), start);
        assert_eq!(reassembly.deadline(), Some(start + TIMEOUT));
        reassembly.insert(pieces[2].clone(), start + Duration::from_secs(20));
        assert_eq!(reassembly.deadline(), Some(start + TIMEOUT));
        assert!(
            reassembly
                .expire(start + TIMEOUT - Duration::from_millis(1))
                .is_empty()
        );
        assert_eq!(reassembly.expire(start + TIMEOUT), Vec::<Vec<u8>>::new());
        assert_eq!(reassembly.cost(), 0);
        // The rest coming later starts afresh.
        assert_eq!(reassembly.insert(pieces[0].clone(), start + TIMEOUT), None);
    }
}
