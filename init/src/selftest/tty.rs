// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for the console as a terminal. They need somebody to type:
//! `cargo xtask test` does (it puts `typist` on the command line and
//! answers every `KESTREL-TYPE` line); without that they say so and pass.

use alloc::string::String;
use alloc::sync::Arc;
use core::time::Duration;

use kestrel_linux::console;
use kestrel_linux::file::{Capture, Console, Files};
use kestrel_linux::process::{Exit, Process, Program};

use crate::rootfs;

/// Whether somebody types on the console, after making sure that what is
/// typed reaches its terminal. Input starts here, after the scheduling
/// policy, rather than at boot: a task queued before the policy exists
/// makes the core move the self-test to another CPU.
pub(super) fn typist() -> bool {
    console::start_input();
    kestrel_core::boot::cmdline()
        .split_whitespace()
        .any(|word| word == "typist")
}

/// Ask for the next line of typing, and read it as a program would.
fn ask_and_read() -> Result<Option<String>, String> {
    if !typist() {
        kestrel_core::kprintln!("        (nobody types on this console; not exercised)");
        return Ok(None);
    }
    kestrel_core::kprintln!("KESTREL-TYPE");
    let mut line = [0u8; 128];
    let read = console::console()
        .read_timeout(&mut line, Duration::from_secs(20))
        .ok_or("nothing was typed within 20 s")?;
    Ok(Some(String::from_utf8_lossy(&line[..read]).into_owned()))
}

pub fn typed_lines_are_read() -> Result<(), String> {
    let Some(line) = ask_and_read()? else {
        return Ok(());
    };
    check!(line == "hello, kestrel\n", "read {:?}", line);
    Ok(())
}

pub fn lines_can_be_edited() -> Result<(), String> {
    // "abc", two erases, "x", return.
    let Some(line) = ask_and_read()? else {
        return Ok(());
    };
    check!(line == "ax\n", "read {:?}", line);
    Ok(())
}

pub fn a_program_reads_the_terminal() -> Result<(), String> {
    if !typist() {
        kestrel_core::kprintln!("        (nobody types on this console; not exercised)");
        return Ok(());
    }
    let vfs = rootfs::root();
    if vfs.stat(&vfs.root(), "/usr/test/linux", true).is_err() {
        kestrel_core::kprintln!("        (no /usr/test/linux in the initramfs; not exercised)");
        return Ok(());
    }
    let output = Arc::new(Capture::default());
    let mut files = Files::default();
    let error = |error: kestrel_vfs::Errno| alloc::format!("{error:?}");
    files.add(Arc::new(Console), false).map_err(error)?;
    files.add(output.clone(), false).map_err(error)?;
    files.add(output.clone(), false).map_err(error)?;
    let arguments: [&[u8]; 2] = [b"linux", b"read"];
    let program = Program {
        path: "/usr/test/linux",
        arguments: &arguments,
        environment: &[],
        files,
    };
    let mut process = Process::start(vfs, vfs.root(), program).map_err(error)?;
    kestrel_core::kprintln!("KESTREL-TYPE");
    let exit = process.run();
    let text = String::from_utf8_lossy(&output.contents()).into_owned();
    check!(
        exit == Exit::Code(0) && text == "got: from the keyboard\n",
        "the program ended with {:?} after {:?}",
        exit,
        text
    );
    Ok(())
}
