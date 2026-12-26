// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Error numbers, with Linux's values: they are what the Linux ABI hands
//! back to programs, and the same on every architecture Kestrel runs on.

use core::fmt;

/// An error number.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Errno(pub u16);

macro_rules! errnos {
    ($($name:ident = $value:literal: $text:literal,)*) => {
        impl Errno {
            $(#[doc = $text] pub const $name: Errno = Errno($value);)*

            /// The symbolic name, as in `ENOENT`.
            pub fn name(self) -> &'static str {
                match self.0 {
                    $($value => stringify!($name),)*
                    _ => "E?",
                }
            }
        }
    };
}

errnos! {
    EPERM = 1: "Operation not permitted",
    ENOENT = 2: "No such file or directory",
    ESRCH = 3: "No such process",
    EINTR = 4: "Interrupted system call",
    EIO = 5: "Input/output error",
    ENXIO = 6: "No such device or address",
    E2BIG = 7: "Argument list too long",
    ENOEXEC = 8: "Exec format error",
    EBADF = 9: "Bad file descriptor",
    ECHILD = 10: "No child processes",
    EAGAIN = 11: "Resource temporarily unavailable",
    ENOMEM = 12: "Cannot allocate memory",
    EACCES = 13: "Permission denied",
    EFAULT = 14: "Bad address",
    ENOTBLK = 15: "Block device required",
    EBUSY = 16: "Device or resource busy",
    EEXIST = 17: "File exists",
    EXDEV = 18: "Invalid cross-device link",
    ENODEV = 19: "No such device",
    ENOTDIR = 20: "Not a directory",
    EISDIR = 21: "Is a directory",
    EINVAL = 22: "Invalid argument",
    ENFILE = 23: "Too many open files in system",
    EMFILE = 24: "Too many open files",
    ENOTTY = 25: "Inappropriate ioctl for device",
    ETXTBSY = 26: "Text file busy",
    EFBIG = 27: "File too large",
    ENOSPC = 28: "No space left on device",
    ESPIPE = 29: "Illegal seek",
    EROFS = 30: "Read-only file system",
    EMLINK = 31: "Too many links",
    EPIPE = 32: "Broken pipe",
    ERANGE = 34: "Numerical result out of range",
    EDEADLK = 35: "Resource deadlock avoided",
    ENAMETOOLONG = 36: "File name too long",
    ENOSYS = 38: "Function not implemented",
    ENOTEMPTY = 39: "Directory not empty",
    ELOOP = 40: "Too many levels of symbolic links",
    ENOMSG = 42: "No message of desired type",
    EIDRM = 43: "Identifier removed",
    ETIME = 62: "Timer expired",
    EOVERFLOW = 75: "Value too large for defined data type",
    ELIBBAD = 80: "Accessing a corrupted shared library",
    ENOTSOCK = 88: "Socket operation on non-socket",
    EDESTADDRREQ = 89: "Destination address required",
    EMSGSIZE = 90: "Message too long",
    EPROTOTYPE = 91: "Protocol wrong type for socket",
    ENOPROTOOPT = 92: "Protocol not available",
    EPROTONOSUPPORT = 93: "Protocol not supported",
    ESOCKTNOSUPPORT = 94: "Socket type not supported",
    EOPNOTSUPP = 95: "Operation not supported",
    EAFNOSUPPORT = 97: "Address family not supported by protocol",
    EADDRINUSE = 98: "Address already in use",
    EADDRNOTAVAIL = 99: "Cannot assign requested address",
    ENETDOWN = 100: "Network is down",
    ENETUNREACH = 101: "Network is unreachable",
    ECONNRESET = 104: "Connection reset by peer",
    ENOBUFS = 105: "No buffer space available",
    EISCONN = 106: "Transport endpoint is already connected",
    ENOTCONN = 107: "Transport endpoint is not connected",
    ETIMEDOUT = 110: "Connection timed out",
    ECONNREFUSED = 111: "Connection refused",
    EALREADY = 114: "Operation already in progress",
    EINPROGRESS = 115: "Operation now in progress",
    ESTALE = 116: "Stale file handle",
}

impl fmt::Debug for Errno {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.name())
    }
}

/// A result whose error is an error number.
pub type Result<T> = core::result::Result<T, Errno>;
