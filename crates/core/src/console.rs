// SPDX-License-Identifier: GPL-2.0-only
// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Kernel console and logging macros.

use core::fmt::{self, Write};

use crate::arch::serial::Serial;
use crate::sync::SpinLock;

static CONSOLE: SpinLock<Serial> = SpinLock::new(Serial);

pub(crate) fn init() {
    CONSOLE.lock().init();
}

#[doc(hidden)]
pub fn _print(args: fmt::Arguments) {
    let _ = CONSOLE.lock().write_fmt(args);
}

/// Print without taking the console lock. Only for the panic path, where the
/// lock may be held by the code that panicked.
pub(crate) fn emergency_print(args: fmt::Arguments) {
    let _ = Serial.write_fmt(args);
}

/// Print to the kernel console.
#[macro_export]
macro_rules! kprint {
    ($($arg:tt)*) => {
        $crate::console::_print(format_args!($($arg)*))
    };
}

/// Print a line to the kernel console.
#[macro_export]
macro_rules! kprintln {
    () => {
        $crate::kprint!("\n")
    };
    ($($arg:tt)*) => {
        $crate::console::_print(format_args!("{}\n", format_args!($($arg)*)))
    };
}

/// Log an informational message.
#[macro_export]
macro_rules! info {
    ($($arg:tt)*) => {
        $crate::console::_print(format_args!("[info] {}\n", format_args!($($arg)*)))
    };
}

/// Log a warning.
#[macro_export]
macro_rules! warn {
    ($($arg:tt)*) => {
        $crate::console::_print(format_args!("[warn] {}\n", format_args!($($arg)*)))
    };
}

/// Log an error.
#[macro_export]
macro_rules! error {
    ($($arg:tt)*) => {
        $crate::console::_print(format_args!("[error] {}\n", format_args!($($arg)*)))
    };
}
