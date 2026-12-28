// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Errors as Linux numbers them.
//!
//! An [`Error`] holds a negative Linux error number, as Linux's does, so
//! that a driver's error reaches a program unchanged through
//! `kestrel-linux`.

use core::num::NonZeroI32;

use crate::alloc::AllocError;

/// Linux's largest error number; anything below `-MAX_ERRNO` is not one.
const MAX_ERRNO: i32 = 4095;

/// A Linux error, such as `EINVAL`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Error(NonZeroI32);

/// What a `#[vtable]` trait's default methods say when called: they are
/// there to be overridden, and callers look at the `HAS_*` constants.
pub const VTABLE_DEFAULT_ERROR: &str =
    "This function must not be called, see the #[vtable] documentation.";

/// The result of something that can fail with an [`Error`].
pub type Result<T = (), E = Error> = core::result::Result<T, E>;

macro_rules! declare_errors {
    ($($name:ident = $number:literal, $text:literal;)*) => {
        /// The error numbers.
        pub mod code {
            use super::Error;
            $(
                #[doc = $text]
                pub const $name: Error = Error::from_errno_const(-$number);
            )*
        }

        fn name_of(errno: i32) -> Option<&'static str> {
            match -errno {
                $($number => Some(stringify!($name)),)*
                _ => None,
            }
        }
    };
}

declare_errors! {
    EPERM = 1, "Operation not permitted.";
    ENOENT = 2, "No such file or directory.";
    ESRCH = 3, "No such process.";
    EINTR = 4, "Interrupted system call.";
    EIO = 5, "I/O error.";
    ENXIO = 6, "No such device or address.";
    E2BIG = 7, "Argument list too long.";
    ENOEXEC = 8, "Exec format error.";
    EBADF = 9, "Bad file number.";
    ECHILD = 10, "No child processes.";
    EAGAIN = 11, "Try again.";
    ENOMEM = 12, "Out of memory.";
    EACCES = 13, "Permission denied.";
    EFAULT = 14, "Bad address.";
    ENOTBLK = 15, "Block device required.";
    EBUSY = 16, "Device or resource busy.";
    EEXIST = 17, "File exists.";
    EXDEV = 18, "Cross-device link.";
    ENODEV = 19, "No such device.";
    ENOTDIR = 20, "Not a directory.";
    EISDIR = 21, "Is a directory.";
    EINVAL = 22, "Invalid argument.";
    ENFILE = 23, "File table overflow.";
    EMFILE = 24, "Too many open files.";
    ENOTTY = 25, "Not a typewriter.";
    ETXTBSY = 26, "Text file busy.";
    EFBIG = 27, "File too large.";
    ENOSPC = 28, "No space left on device.";
    ESPIPE = 29, "Illegal seek.";
    EROFS = 30, "Read-only file system.";
    EMLINK = 31, "Too many links.";
    EPIPE = 32, "Broken pipe.";
    EDOM = 33, "Math argument out of domain of func.";
    ERANGE = 34, "Math result not representable.";
    EDEADLK = 35, "Resource deadlock would occur.";
    ENAMETOOLONG = 36, "File name too long.";
    ENOSYS = 38, "Invalid system call number.";
    ENOTEMPTY = 39, "Directory not empty.";
    ELOOP = 40, "Too many symbolic links encountered.";
    ENOMSG = 42, "No message of desired type.";
    ENODATA = 61, "No data available.";
    ETIME = 62, "Timer expired.";
    ENOSR = 63, "Out of streams resources.";
    ENOLINK = 67, "Link has been severed.";
    EPROTO = 71, "Protocol error.";
    EBADMSG = 74, "Not a data message.";
    EOVERFLOW = 75, "Value too large for defined data type.";
    EILSEQ = 84, "Illegal byte sequence.";
    EMSGSIZE = 90, "Message too long.";
    EOPNOTSUPP = 95, "Operation not supported on transport endpoint.";
    EADDRINUSE = 98, "Address already in use.";
    EADDRNOTAVAIL = 99, "Cannot assign requested address.";
    ENETDOWN = 100, "Network is down.";
    ENETUNREACH = 101, "Network is unreachable.";
    ECONNRESET = 104, "Connection reset by peer.";
    ENOBUFS = 105, "No buffer space available.";
    ENOTCONN = 107, "Transport endpoint is not connected.";
    ESHUTDOWN = 108, "Cannot send after transport endpoint shutdown.";
    ETIMEDOUT = 110, "Connection timed out.";
    EHOSTDOWN = 112, "Host is down.";
    EHOSTUNREACH = 113, "No route to host.";
    EALREADY = 114, "Operation already in progress.";
    EINPROGRESS = 115, "Operation now in progress.";
    EUCLEAN = 117, "Structure needs cleaning.";
    EREMOTEIO = 121, "Remote I/O error.";
    ENOMEDIUM = 123, "No medium found.";
    ECANCELED = 125, "Operation Canceled.";
    ENOKEY = 126, "Required key not available.";
    ENOTRECOVERABLE = 131, "State not recoverable.";
    ERESTARTSYS = 512, "Restart the system call.";
    ERESTARTNOINTR = 513, "System call was interrupted by a signal and will be restarted.";
    ERESTARTNOHAND = 514, "Restart if no handler.";
    ENOIOCTLCMD = 515, "No ioctl command.";
    EPROBE_DEFER = 517, "Driver requests probe retry.";
    ENOTSUPP = 524, "Operation is not supported.";
    ETOOSMALL = 525, "Buffer or request is too small.";
}

pub use code::*;

impl Error {
    const fn from_errno_const(errno: i32) -> Error {
        match NonZeroI32::new(errno) {
            Some(errno) if errno.get() < 0 && errno.get() >= -MAX_ERRNO => Error(errno),
            _ => panic!("not a Linux error number"),
        }
    }

    /// The error with number `errno`, which is negative as Linux passes it
    /// around. Anything else is a bug in the caller and becomes `EINVAL`,
    /// as in Linux.
    pub fn from_errno(errno: i32) -> Error {
        if (-MAX_ERRNO..0).contains(&errno) {
            Error::from_errno_const(errno)
        } else {
            crate::pr_warn!(
                "attempted to create an error from a bad number: {}\n",
                errno
            );
            code::EINVAL
        }
    }

    /// The negative error number.
    pub fn to_errno(self) -> i32 {
        self.0.get()
    }

    /// The name of the error, `EINVAL` for example, if it has one here.
    pub fn name(&self) -> Option<&'static str> {
        name_of(self.0.get())
    }
}

impl core::fmt::Debug for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self.name() {
            Some(name) => f.write_str(name),
            None => f.debug_tuple("Error").field(&self.0.get()).finish(),
        }
    }
}

impl crate::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        core::fmt::Debug::fmt(self, f)
    }
}

impl From<AllocError> for Error {
    fn from(_: AllocError) -> Error {
        code::ENOMEM
    }
}

impl From<core::num::TryFromIntError> for Error {
    fn from(_: core::num::TryFromIntError) -> Error {
        code::EINVAL
    }
}

impl From<core::str::Utf8Error> for Error {
    fn from(_: core::str::Utf8Error) -> Error {
        code::EINVAL
    }
}

impl From<core::fmt::Error> for Error {
    fn from(_: core::fmt::Error) -> Error {
        code::EINVAL
    }
}

impl From<core::alloc::LayoutError> for Error {
    fn from(_: core::alloc::LayoutError) -> Error {
        code::ENOMEM
    }
}

impl From<core::convert::Infallible> for Error {
    fn from(never: core::convert::Infallible) -> Error {
        match never {}
    }
}

/// `Ok(())` for a non-negative return value, the error otherwise, the way
/// Linux functions report failure.
pub fn to_result(value: i32) -> Result {
    if value < 0 {
        Err(Error::from_errno(value))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_keep_their_linux_numbers() {
        assert_eq!(EINVAL.to_errno(), -22);
        assert_eq!(EPROBE_DEFER.to_errno(), -517);
        assert_eq!(Error::from_errno(-2), ENOENT);
        assert_eq!(Error::from_errno(5), EINVAL);
        assert_eq!(Error::from_errno(-5000), EINVAL);
        assert_eq!(format!("{:?}", ENODEV), "ENODEV");
        assert_eq!(format!("{:?}", Error::from_errno(-4000)), "Error(-4000)");
        assert_eq!(to_result(0), Ok(()));
        assert_eq!(to_result(-16), Err(EBUSY));
    }
}
