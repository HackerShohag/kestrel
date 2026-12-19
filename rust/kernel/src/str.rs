// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! C strings: `CStr` (Rust's own, written `c"..."`) and an owned
//! `CString`.

use core::fmt::{self, Write};
use core::ops::Deref;

pub use core::ffi::CStr;

use crate::alloc::{AllocError, GFP_KERNEL, KVec};
use crate::error::{EINVAL, Error, Result};

impl crate::fmt::Display for CStr {
    /// Printable ASCII as it is, everything else as `\xNN`, as Linux
    /// prints a C string.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for &byte in self.to_bytes() {
            if (0x20..0x7f).contains(&byte) {
                f.write_char(byte as char)?;
            } else {
                write!(f, "\\x{byte:02x}")?;
            }
        }
        Ok(())
    }
}

/// What Linux adds to `CStr`.
pub trait CStrExt {
    /// A copy that owns its bytes.
    fn to_cstring(&self) -> core::result::Result<CString, AllocError>;
}

impl CStrExt for CStr {
    fn to_cstring(&self) -> core::result::Result<CString, AllocError> {
        let mut bytes = KVec::new();
        bytes.extend_from_slice(self.to_bytes_with_nul(), GFP_KERNEL)?;
        Ok(CString { bytes })
    }
}

/// An owned C string: bytes without a NUL inside, then a NUL.
#[derive(Clone, PartialEq)]
pub struct CString {
    bytes: KVec<u8>,
}

impl CString {
    /// Format `args` into a new C string. Fails with `EINVAL` if the
    /// result contains a NUL.
    pub fn try_from_fmt(args: fmt::Arguments<'_>) -> Result<CString> {
        struct Bytes(KVec<u8>, bool);
        impl Write for Bytes {
            fn write_str(&mut self, text: &str) -> fmt::Result {
                if text.contains('\0') {
                    self.1 = true;
                }
                self.0
                    .extend_from_slice(text.as_bytes(), GFP_KERNEL)
                    .map_err(|_| fmt::Error)
            }
        }
        let mut out = Bytes(KVec::new(), false);
        out.write_fmt(args).map_err(|_| Error::from(AllocError))?;
        if out.1 {
            return Err(EINVAL);
        }
        out.0.push(0, GFP_KERNEL)?;
        Ok(CString { bytes: out.0 })
    }

    /// A C string of `text`. Fails with `EINVAL` if it contains a NUL.
    pub fn try_from_str(text: &str) -> Result<CString> {
        CString::try_from_fmt(format_args!("{text}"))
    }
}

impl Deref for CString {
    type Target = CStr;
    fn deref(&self) -> &CStr {
        // Built with exactly one NUL, at the end.
        CStr::from_bytes_with_nul(&self.bytes).expect("a CString ends in its only NUL")
    }
}

impl fmt::Debug for CString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

impl crate::fmt::Display for CString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        crate::fmt::Display::fmt(&**self, f)
    }
}

impl<'a> TryFrom<&'a CStr> for CString {
    type Error = AllocError;

    fn try_from(text: &'a CStr) -> core::result::Result<CString, AllocError> {
        text.to_cstring()
    }
}

/// Formats into a byte buffer, as Linux's `kernel::str::Formatter`: a
/// write that does not fit fails with `fmt::Error`, and what fit stays.
pub struct Formatter<'a> {
    buffer: &'a mut [u8],
    written: usize,
}

impl<'a> Formatter<'a> {
    /// A formatter that writes into `buffer` from its start.
    pub fn new(buffer: &'a mut [u8]) -> Formatter<'a> {
        Formatter { buffer, written: 0 }
    }

    /// How many bytes were written.
    pub fn bytes_written(&self) -> usize {
        self.written
    }
}

impl Write for Formatter<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let room = self.buffer.len() - self.written;
        let len = text.len().min(room);
        self.buffer[self.written..self.written + len].copy_from_slice(&text.as_bytes()[..len]);
        self.written += len;
        if len < text.len() {
            Err(fmt::Error)
        } else {
            Ok(())
        }
    }
}

/// Linux's `kstrtobool`: `y`, `t`, `1`, `e` (enabled) and `on` are true,
/// `n`, `f`, `0`, `d` (disabled) and `off` false, in either case; only
/// the first two bytes count. Anything else is `EINVAL`.
pub fn kstrtobool(text: &CStr) -> Result<bool> {
    kstrtobool_bytes(text.to_bytes())
}

/// [`kstrtobool`] of bytes (what a sysfs or configfs file was given).
pub fn kstrtobool_bytes(bytes: &[u8]) -> Result<bool> {
    let first = bytes.first().copied().unwrap_or(0);
    let second = bytes.get(1).copied().unwrap_or(0);
    match first.to_ascii_lowercase() {
        b'e' | b'y' | b't' | b'1' => Ok(true),
        b'd' | b'n' | b'f' | b'0' => Ok(false),
        b'o' => match second.to_ascii_lowercase() {
            b'n' => Ok(true),
            b'f' => Ok(false),
            _ => Err(EINVAL),
        },
        _ => Err(EINVAL),
    }
}

/// Linux's `c_str!("text")`: a `&'static CStr`. New code writes
/// `c"text"`.
#[macro_export]
macro_rules! c_str {
    ($text:expr) => {{
        const C: &::core::ffi::CStr =
            match ::core::ffi::CStr::from_bytes_with_nul(concat!($text, "\0").as_bytes()) {
                Ok(c) => c,
                Err(_) => panic!("c_str! with a NUL inside"),
            };
        C
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kstrtobool_reads_what_linux_reads() {
        for yes in [&b"1"[..], b"y\n", b"Yes", b"true", b"on", b"ON", b"enable"] {
            assert_eq!(kstrtobool_bytes(yes), Ok(true), "{yes:?}");
        }
        for no in [
            &b"0"[..],
            b"n",
            b"No",
            b"false",
            b"off",
            b"OFF\n",
            b"disable",
        ] {
            assert_eq!(kstrtobool_bytes(no), Ok(false), "{no:?}");
        }
        for neither in [&b""[..], b"2", b"o", b"ox", b"\n", b"maybe"] {
            assert_eq!(kstrtobool_bytes(neither), Err(EINVAL), "{neither:?}");
        }
        assert_eq!(kstrtobool(c"y"), Ok(true));
    }

    #[test]
    fn a_formatter_fails_when_full_and_keeps_what_fit() {
        let mut page = [0u8; 8];
        let mut writer = Formatter::new(&mut page);
        assert!(write!(writer, "{}\n", 4096).is_ok());
        assert_eq!(writer.bytes_written(), 5);
        assert!(writer.write_str("long").is_err());
        assert_eq!(writer.bytes_written(), 8);
        assert_eq!(&page, b"4096\nlon");
    }

    #[test]
    fn a_cstring_from_a_cstr() {
        let owned: CString = c"rnull".try_into().unwrap();
        assert_eq!(owned.to_bytes(), b"rnull");
    }
    use crate::fmt::Adapter;

    #[test]
    fn c_strings_print_like_linux() {
        let text = format!("{}", Adapter(&c"a\tb"));
        assert_eq!(text, "a\\x09b");
        let owned = CString::try_from_fmt(format_args!("{}-{}", "x", 5)).unwrap();
        assert_eq!(owned.to_bytes(), b"x-5");
        assert_eq!(format!("{owned:?}"), "\"x-5\"");
        assert_eq!(CString::try_from_str("a\0b"), Err(EINVAL));
        assert_eq!(crate::c_str!("hi"), c"hi");
        assert_eq!(c"abc".to_cstring().unwrap().to_bytes(), b"abc");
    }
}
