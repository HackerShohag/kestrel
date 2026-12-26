// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Terminals: the line discipline between what is typed and what a
//! program reads, and its settings (`struct termios`).
//!
//! In canonical mode (the default) input is collected into lines that can
//! be edited (erase, kill, word erase) before a newline or end-of-file
//! hands them to readers; otherwise bytes go to readers as they come.
//! Typed characters are echoed, carriage returns become newlines, and the
//! interrupt, quit and suspend characters are reported as signals.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

/// Input flags.
pub const ICRNL: u32 = 0o400;
pub const IXON: u32 = 0o2000;
/// Output flags.
pub const OPOST: u32 = 0o1;
pub const ONLCR: u32 = 0o4;
/// Local flags.
pub const ISIG: u32 = 0o1;
pub const ICANON: u32 = 0o2;
pub const ECHO: u32 = 0o10;
pub const ECHOE: u32 = 0o20;
pub const ECHOK: u32 = 0o40;
pub const ECHOCTL: u32 = 0o1000;
pub const ECHOKE: u32 = 0o4000;
pub const IEXTEN: u32 = 0o100000;

/// Positions of the special characters.
pub const VINTR: usize = 0;
pub const VQUIT: usize = 1;
pub const VERASE: usize = 2;
pub const VKILL: usize = 3;
pub const VEOF: usize = 4;
pub const VTIME: usize = 5;
pub const VMIN: usize = 6;
pub const VSUSP: usize = 10;
pub const VEOL: usize = 11;
pub const VWERASE: usize = 14;

/// Signals the special characters send.
pub const SIGINT: u8 = 2;
pub const SIGQUIT: u8 = 3;
pub const SIGTSTP: u8 = 20;

/// The longest line canonical mode collects.
const LINE_MAX: usize = 4096;

/// A terminal's settings, laid out as the kernel's `struct termios`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Termios {
    pub input: u32,
    pub output: u32,
    pub control: u32,
    pub local: u32,
    pub line: u8,
    pub characters: [u8; 19],
}

impl Default for Termios {
    /// What Linux gives a new terminal.
    fn default() -> Termios {
        let mut characters = [0; 19];
        characters[VINTR] = 0x03;
        characters[VQUIT] = 0x1C;
        characters[VERASE] = 0x7F;
        characters[VKILL] = 0x15;
        characters[VEOF] = 0x04;
        characters[VMIN] = 1;
        characters[8] = 0x11;
        characters[9] = 0x13;
        characters[VSUSP] = 0x1A;
        characters[12] = 0x12;
        characters[13] = 0x0F;
        characters[VWERASE] = 0x17;
        characters[15] = 0x16;
        Termios {
            input: ICRNL | IXON,
            output: OPOST | ONLCR,
            // 38400 baud, eight bits, receiver on, hang up on close.
            control: 0o277,
            local: ISIG | ICANON | ECHO | ECHOE | ECHOK | ECHOCTL | ECHOKE | IEXTEN,
            line: 0,
            characters,
        }
    }
}

impl Termios {
    pub const SIZE: usize = 36;

    pub fn to_bytes(&self) -> [u8; Self::SIZE] {
        let mut out = [0; Self::SIZE];
        for (index, word) in [self.input, self.output, self.control, self.local]
            .iter()
            .enumerate()
        {
            out[4 * index..4 * index + 4].copy_from_slice(&word.to_le_bytes());
        }
        out[16] = self.line;
        out[17..].copy_from_slice(&self.characters);
        out
    }

    pub fn from_bytes(bytes: &[u8; Self::SIZE]) -> Termios {
        let word = |index: usize| {
            u32::from_le_bytes(bytes[4 * index..4 * index + 4].try_into().expect("4 bytes"))
        };
        let mut characters = [0; 19];
        characters.copy_from_slice(&bytes[17..]);
        Termios {
            input: word(0),
            output: word(1),
            control: word(2),
            local: word(3),
            line: bytes[16],
            characters,
        }
    }

    fn canonical(&self) -> bool {
        self.local & ICANON != 0
    }

    /// Whether `byte` is the special character at `index` (0 disables).
    fn is(&self, byte: u8, index: usize) -> bool {
        let special = self.characters[index];
        special != 0 && byte == special
    }
}

/// What typing one byte does besides queueing it.
#[derive(Default, PartialEq, Eq, Debug)]
pub struct Effect {
    /// To be shown on the terminal.
    pub echo: Vec<u8>,
    /// To be sent to the terminal's foreground process group.
    pub signal: Option<u8>,
}

/// The line discipline of one terminal.
#[derive(Default)]
pub struct LineDiscipline {
    pub termios: Termios,
    /// The line being edited (canonical mode).
    editing: Vec<u8>,
    /// What readers get: in canonical mode whole lines, one per entry (an
    /// empty one is end-of-file); otherwise one entry of bytes.
    ready: VecDeque<Vec<u8>>,
}

impl LineDiscipline {
    /// Process one typed byte.
    pub fn input(&mut self, byte: u8) -> Effect {
        let mut effect = Effect::default();
        let termios = self.termios;
        let byte = if byte == b'\r' && termios.input & ICRNL != 0 {
            b'\n'
        } else {
            byte
        };
        let echo = termios.local & ECHO != 0;
        if termios.local & ISIG != 0 {
            let signal = if termios.is(byte, VINTR) {
                Some(SIGINT)
            } else if termios.is(byte, VQUIT) {
                Some(SIGQUIT)
            } else if termios.is(byte, VSUSP) {
                Some(SIGTSTP)
            } else {
                None
            };
            if let Some(signal) = signal {
                // The pending input is thrown away, as Linux does.
                self.editing.clear();
                self.ready.clear();
                if echo {
                    effect.echo.extend_from_slice(&[b'^', byte + b'@', b'\n']);
                }
                effect.signal = Some(signal);
                return effect;
            }
        }
        if !termios.canonical() {
            match self.ready.back_mut() {
                Some(bytes) => bytes.push(byte),
                None => self.ready.push_back(alloc::vec![byte]),
            }
            if echo {
                Self::echo_byte(byte, termios, &mut effect.echo);
            }
            return effect;
        }
        if termios.is(byte, VERASE) {
            if self.editing.pop().is_some() && echo && termios.local & ECHOE != 0 {
                effect.echo.extend_from_slice(b"\x08 \x08");
            }
        } else if termios.is(byte, VWERASE) && termios.local & IEXTEN != 0 {
            while self.editing.last() == Some(&b' ') {
                self.editing.pop();
                effect.echo.extend_from_slice(b"\x08 \x08");
            }
            while self.editing.last().is_some_and(|&last| last != b' ') {
                self.editing.pop();
                effect.echo.extend_from_slice(b"\x08 \x08");
            }
            if !echo {
                effect.echo.clear();
            }
        } else if termios.is(byte, VKILL) {
            if echo && termios.local & ECHOK != 0 {
                for _ in 0..self.editing.len() {
                    effect.echo.extend_from_slice(b"\x08 \x08");
                }
            }
            self.editing.clear();
        } else if termios.is(byte, VEOF) {
            // End of file: the line so far goes to readers as it is; on an
            // empty line, a read returns 0.
            self.ready.push_back(core::mem::take(&mut self.editing));
        } else if byte == b'\n' || termios.is(byte, VEOL) {
            self.editing.push(byte);
            self.ready.push_back(core::mem::take(&mut self.editing));
            if echo {
                effect.echo.push(b'\n');
            }
        } else if self.editing.len() < LINE_MAX {
            self.editing.push(byte);
            if echo {
                Self::echo_byte(byte, termios, &mut effect.echo);
            }
        }
        effect
    }

    fn echo_byte(byte: u8, termios: Termios, echo: &mut Vec<u8>) {
        if byte < 0x20 && byte != b'\n' && byte != b'\t' && termios.local & ECHOCTL != 0 {
            echo.extend_from_slice(&[b'^', byte + b'@']);
        } else {
            echo.push(byte);
        }
    }

    /// Whether a read would return without waiting.
    pub fn readable(&self) -> bool {
        !self.ready.is_empty()
    }

    /// How many bytes readers could have.
    pub fn pending(&self) -> usize {
        self.ready.iter().map(Vec::len).sum()
    }

    /// Read into `buffer`: `None` if there is nothing yet (the reader
    /// waits), otherwise how many bytes (0 is end-of-file). Canonical
    /// mode returns at most one line.
    pub fn read(&mut self, buffer: &mut [u8]) -> Option<usize> {
        let front = self.ready.front_mut()?;
        let len = front.len().min(buffer.len());
        buffer[..len].copy_from_slice(&front[..len]);
        front.drain(..len);
        if front.is_empty() {
            self.ready.pop_front();
        }
        Some(len)
    }

    /// New settings. Leaving canonical mode hands the line being edited to
    /// readers.
    pub fn set(&mut self, termios: Termios) {
        if self.termios.canonical() && !termios.canonical() && !self.editing.is_empty() {
            self.ready.push_back(core::mem::take(&mut self.editing));
        }
        self.termios = termios;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(discipline: &mut LineDiscipline, text: &[u8]) -> Vec<u8> {
        let mut echo = Vec::new();
        for &byte in text {
            echo.extend(discipline.input(byte).echo);
        }
        echo
    }

    fn read_all(discipline: &mut LineDiscipline) -> Vec<Vec<u8>> {
        let mut reads = Vec::new();
        let mut buffer = [0; 64];
        while let Some(len) = discipline.read(&mut buffer) {
            reads.push(buffer[..len].to_vec());
        }
        reads
    }

    #[test]
    fn lines_are_edited_and_handed_over_whole() {
        let mut discipline = LineDiscipline::default();
        let echo = typed(&mut discipline, b"helo\x7flo\r");
        assert_eq!(echo, b"helo\x08 \x08lo\n");
        assert!(discipline.readable());
        assert_eq!(read_all(&mut discipline), [b"hello\n".to_vec()]);
        // Nothing until a line is complete.
        typed(&mut discipline, b"partial");
        assert!(!discipline.readable());
        assert_eq!(discipline.pending(), 0);
        typed(&mut discipline, b"\x15again\n");
        assert_eq!(read_all(&mut discipline), [b"again\n".to_vec()]);
        typed(&mut discipline, b"two words\x17x\n");
        assert_eq!(read_all(&mut discipline), [b"two x\n".to_vec()]);
    }

    #[test]
    fn end_of_file_and_signals() {
        let mut discipline = LineDiscipline::default();
        typed(&mut discipline, b"abc\x04\x04");
        // The line without a newline, then end-of-file.
        assert_eq!(read_all(&mut discipline), [b"abc".to_vec(), Vec::new()]);
        typed(&mut discipline, b"thrown away");
        let effect = discipline.input(0x03);
        assert_eq!(effect.signal, Some(SIGINT));
        assert_eq!(effect.echo, b"^C\n");
        typed(&mut discipline, b"\n");
        assert_eq!(read_all(&mut discipline), [b"\n".to_vec()]);
        // A short buffer takes a line in pieces.
        typed(&mut discipline, b"0123456789\n");
        assert_eq!(discipline.pending(), 11);
        let mut small = [0; 4];
        assert_eq!(discipline.read(&mut small), Some(4));
        assert_eq!(&small, b"0123");
        assert_eq!(discipline.pending(), 7);
        assert_eq!(read_all(&mut discipline), [b"456789\n".to_vec()]);
    }

    #[test]
    fn raw_mode_passes_bytes_on() {
        let mut discipline = LineDiscipline::default();
        typed(&mut discipline, b"half");
        let mut raw = discipline.termios;
        raw.local &= !(ICANON | ECHO | ISIG);
        raw.input &= !ICRNL;
        discipline.set(raw);
        // The line being edited goes to readers.
        assert_eq!(read_all(&mut discipline), [b"half".to_vec()]);
        let echo = typed(&mut discipline, b"x\r\x03\x7f");
        assert!(echo.is_empty());
        assert_eq!(read_all(&mut discipline), [b"x\r\x03\x7f".to_vec()]);
    }

    #[test]
    fn termios_is_laid_out_as_linux_does() {
        let termios = Termios::default();
        let bytes = termios.to_bytes();
        assert_eq!(&bytes[..4], &ICRNL.wrapping_add(IXON).to_le_bytes());
        assert_eq!(&bytes[12..16], &0o105073u32.to_le_bytes());
        assert_eq!(bytes[17 + VINTR], 3);
        assert_eq!(bytes[17 + VMIN], 1);
        assert_eq!(Termios::from_bytes(&bytes), termios);
    }
}
