// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `pr_info!` and the other printing macros.
//!
//! Messages go to Kestrel's kernel console, prefixed with the name of the
//! module that printed them, as Linux prefixes them. Linux's messages end
//! in a newline; the console adds its own, so one trailing newline is
//! dropped. `pr_debug!` prints nothing (Linux prints it only when the
//! file is built with `DEBUG`), but its arguments are still checked.
//!
//! In host tests the messages are kept instead, for [`take_log`].

use core::fmt::{self, Write};

use rust_alloc::string::String;

/// How important a message is, Linux's log levels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Emerg,
    Alert,
    Crit,
    Err,
    Warning,
    Notice,
    Info,
    Debug,
}

impl Level {
    fn tag(self) -> &'static str {
        match self {
            Level::Emerg | Level::Alert | Level::Crit | Level::Err => "error",
            Level::Warning => "warn",
            Level::Notice | Level::Info => "info",
            Level::Debug => "debug",
        }
    }
}

/// The last part of a module path: `rtc_pl031` for
/// `kestrel_rtc::rtc_pl031`.
pub fn module_name(path: &str) -> &str {
    path.rsplit("::").next().unwrap_or(path)
}

/// Print a message at `level`, after `prefix` and a colon if there is a
/// prefix. Used by the macros.
pub fn print(level: Level, prefix: &str, args: fmt::Arguments<'_>) {
    let mut text = String::new();
    // Formatting into a string fails only if a `Display` does.
    let _ = text.write_fmt(args);
    let text = text.strip_suffix('\n').unwrap_or(&text);
    let line = if prefix.is_empty() {
        alloc_line(format_args!("{text}"))
    } else {
        alloc_line(format_args!("{prefix}: {text}"))
    };
    emit(level, &line);
}

/// Continue the previous message (`pr_cont!`): printed as a line of its
/// own here.
pub fn print_continued(args: fmt::Arguments<'_>) {
    let mut text = String::new();
    let _ = text.write_fmt(args);
    emit(Level::Info, text.strip_suffix('\n').unwrap_or(&text));
}

fn alloc_line(args: fmt::Arguments<'_>) -> String {
    let mut line = String::new();
    let _ = line.write_fmt(args);
    line
}

#[cfg(target_os = "none")]
fn emit(level: Level, line: &str) {
    kestrel_core::console::_print(format_args!("[{}] {line}\n", level.tag()));
}

#[cfg(not(target_os = "none"))]
static LOG: kestrel_core::sync::SpinLock<rust_alloc::vec::Vec<String>> =
    kestrel_core::sync::SpinLock::new(rust_alloc::vec::Vec::new());

#[cfg(not(target_os = "none"))]
fn emit(level: Level, line: &str) {
    LOG.lock()
        .push(alloc_line(format_args!("[{}] {line}", level.tag())));
}

/// The messages printed so far, taken out of the log (host tests only).
#[cfg(not(target_os = "none"))]
pub fn take_log() -> rust_alloc::vec::Vec<String> {
    core::mem::take(&mut *LOG.lock())
}

#[doc(hidden)]
#[macro_export]
macro_rules! print_macro {
    ($level:ident, $($arg:tt)+) => {
        $crate::print::print(
            $crate::print::Level::$level,
            $crate::print::module_name(::core::module_path!()),
            $crate::prelude::fmt!($($arg)+),
        )
    };
}

/// Print an emergency message.
#[macro_export]
macro_rules! pr_emerg { ($($arg:tt)*) => { $crate::print_macro!(Emerg, $($arg)*) }; }
/// Print an alert.
#[macro_export]
macro_rules! pr_alert { ($($arg:tt)*) => { $crate::print_macro!(Alert, $($arg)*) }; }
/// Print a critical message.
#[macro_export]
macro_rules! pr_crit { ($($arg:tt)*) => { $crate::print_macro!(Crit, $($arg)*) }; }
/// Print an error.
#[macro_export]
macro_rules! pr_err { ($($arg:tt)*) => { $crate::print_macro!(Err, $($arg)*) }; }
/// Print a warning.
#[macro_export]
macro_rules! pr_warn { ($($arg:tt)*) => { $crate::print_macro!(Warning, $($arg)*) }; }
/// Print a notice.
#[macro_export]
macro_rules! pr_notice { ($($arg:tt)*) => { $crate::print_macro!(Notice, $($arg)*) }; }
/// Print an informational message.
#[macro_export]
macro_rules! pr_info { ($($arg:tt)*) => { $crate::print_macro!(Info, $($arg)*) }; }

/// A debug message: checked, not printed.
#[macro_export]
macro_rules! pr_debug {
    ($($arg:tt)*) => {
        if false {
            $crate::print_macro!(Debug, $($arg)*)
        }
    };
}

/// Continue the previous message.
#[macro_export]
macro_rules! pr_cont {
    ($($arg:tt)*) => {
        $crate::print::print_continued($crate::prelude::fmt!($($arg)*))
    };
}

#[doc(hidden)]
#[macro_export]
macro_rules! dev_printk {
    ($method:ident, $dev:expr, $($arg:tt)+) => {
        $crate::device::Device::$method(($dev).as_ref(), $crate::prelude::fmt!($($arg)+))
    };
}

/// Print an emergency message about a device.
#[macro_export]
macro_rules! dev_emerg { ($dev:expr, $($arg:tt)+) => { $crate::dev_printk!(pr_emerg, $dev, $($arg)+) }; }
/// Print an alert about a device.
#[macro_export]
macro_rules! dev_alert { ($dev:expr, $($arg:tt)+) => { $crate::dev_printk!(pr_alert, $dev, $($arg)+) }; }
/// Print a critical message about a device.
#[macro_export]
macro_rules! dev_crit { ($dev:expr, $($arg:tt)+) => { $crate::dev_printk!(pr_crit, $dev, $($arg)+) }; }
/// Print an error about a device.
#[macro_export]
macro_rules! dev_err { ($dev:expr, $($arg:tt)+) => { $crate::dev_printk!(pr_err, $dev, $($arg)+) }; }
/// Print a warning about a device.
#[macro_export]
macro_rules! dev_warn { ($dev:expr, $($arg:tt)+) => { $crate::dev_printk!(pr_warn, $dev, $($arg)+) }; }
/// Print a notice about a device.
#[macro_export]
macro_rules! dev_notice { ($dev:expr, $($arg:tt)+) => { $crate::dev_printk!(pr_notice, $dev, $($arg)+) }; }
/// Print an informational message about a device.
#[macro_export]
macro_rules! dev_info { ($dev:expr, $($arg:tt)+) => { $crate::dev_printk!(pr_info, $dev, $($arg)+) }; }
/// A debug message about a device: checked, not printed.
#[macro_export]
macro_rules! dev_dbg { ($dev:expr, $($arg:tt)+) => { $crate::dev_printk!(pr_dbg, $dev, $($arg)+) }; }
