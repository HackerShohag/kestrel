// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The last bytes of a stream of text, for whoever comes late to it.

/// Text of which the last `N` bytes are kept.
pub struct LogRing<const N: usize> {
    bytes: [u8; N],
    /// How many bytes were ever written; the next goes to this modulo `N`.
    written: usize,
}

impl<const N: usize> LogRing<N> {
    pub const fn new() -> Self {
        LogRing {
            bytes: [0; N],
            written: 0,
        }
    }

    /// Add `text`, over the oldest there is if it does not fit.
    pub fn push(&mut self, text: &str) {
        let all = text.as_bytes();
        // Of a text longer than the ring only the end would stay.
        let skipped = all.len().saturating_sub(N);
        let at = (self.written + skipped) % N;
        let text = &all[skipped..];
        let first = text.len().min(N - at);
        self.bytes[at..at + first].copy_from_slice(&text[..first]);
        self.bytes[..text.len() - first].copy_from_slice(&text[first..]);
        self.written += all.len();
    }

    /// Hand what is kept to `each`, the oldest first, in a few pieces. A
    /// character that lost its beginning, or lies across the end of the
    /// memory, is left out.
    pub fn replay(&self, mut each: impl FnMut(&str)) {
        let (old, new) = if self.written <= N {
            (&self.bytes[..self.written], &[][..])
        } else {
            let at = self.written % N;
            (&self.bytes[at..], &self.bytes[..at])
        };
        for part in [old, new] {
            for chunk in part.utf8_chunks() {
                if !chunk.valid().is_empty() {
                    each(chunk.valid());
                }
            }
        }
    }
}

impl<const N: usize> Default for LogRing<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::String;

    fn kept<const N: usize>(ring: &LogRing<N>) -> String {
        let mut all = String::new();
        ring.replay(|text| all.push_str(text));
        all
    }

    #[test]
    fn everything_is_kept_while_it_fits() {
        let mut ring = LogRing::<8>::new();
        assert_eq!(kept(&ring), "");
        ring.push("abc");
        ring.push("");
        ring.push("defgh");
        assert_eq!(kept(&ring), "abcdefgh");
    }

    #[test]
    fn the_oldest_goes_first() {
        let mut ring = LogRing::<8>::new();
        for n in 0..100u32 {
            ring.push(core::str::from_utf8(&[b'a' + (n % 26) as u8]).unwrap());
            assert_eq!(kept(&ring).len(), (n as usize + 1).min(8));
        }
        // 99 % 26 is 21, a v.
        assert_eq!(kept(&ring), "opqrstuv");
        ring.push("0123456789ABCDEF");
        assert_eq!(kept(&ring), "89ABCDEF");
        ring.push("xyz");
        assert_eq!(kept(&ring), "BCDEFxyz");
    }

    #[test]
    fn a_cut_character_is_left_out() {
        let mut ring = LogRing::<8>::new();
        // The euro sign has three bytes; one or two of them are lost.
        ring.push("€abcdefg");
        assert_eq!(kept(&ring), "abcdefg");
        // One across the end of the memory: written at 7, 8 and 9.
        let mut ring = LogRing::<8>::new();
        ring.push("abcdefg€hi");
        assert_eq!(kept(&ring), "efghi");
    }
}
