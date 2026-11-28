// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for the Linux ABI: a static Linux program from the
//! initramfs (`usr/linux-test`) runs, and reports on its system calls.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use kestrel_linux::file::{Capture, Files, MemoryDevice};
use kestrel_linux::process::{Exit, Process, Program, SIGSEGV};

use crate::rootfs;

const PATH: &str = "/usr/test/linux";

/// Run the test program with `arguments`; its exit and its output.
fn run(arguments: &[&[u8]]) -> Result<Option<(Exit, Vec<u8>)>, String> {
    let vfs = rootfs::root();
    if vfs.stat(&vfs.root(), PATH, true).is_err() {
        kestrel_core::kprintln!("        (no {PATH} in the initramfs; not exercised)");
        return Ok(None);
    }
    let output = Arc::new(Capture::default());
    let mut files = Files::default();
    files
        .add(Arc::new(MemoryDevice::null()), false)
        .map_err(|e| alloc::format!("{e:?}"))?;
    files
        .add(output.clone(), false)
        .map_err(|e| alloc::format!("{e:?}"))?;
    files
        .add(output.clone(), false)
        .map_err(|e| alloc::format!("{e:?}"))?;
    let environment: [&[u8]; 2] = [b"HOME=/", b"TERM=linux"];
    let program = Program {
        path: PATH,
        arguments,
        environment: &environment,
        files,
    };
    let process = Process::start(vfs, vfs.root(), program)
        .map_err(|error| alloc::format!("starting {PATH}: {error:?}"))?;
    let exit = process.run_as_task();
    Ok(Some((exit, output.contents())))
}

pub fn a_static_program_runs() -> Result<(), String> {
    let Some((exit, output)) = run(&[b"linux", b"hello", b"world"])? else {
        return Ok(());
    };
    let text = String::from_utf8_lossy(&output);
    for line in text.lines().filter(|line| line.starts_with("measure: ")) {
        kestrel_core::kprintln!("        {line}");
    }
    if exit != Exit::Code(0) || !text.contains("linux-test: all passed") {
        for line in text.lines().filter(|line| !line.starts_with("ok ")) {
            kestrel_core::kprintln!("        {line}");
        }
        return Err(alloc::format!("the program ended with {exit:?}"));
    }
    Ok(())
}

pub fn exits_and_faults_come_back() -> Result<(), String> {
    let Some((exit, _)) = run(&[b"linux", b"exit", b"42"])? else {
        return Ok(());
    };
    check!(exit == Exit::Code(42), "exit 42 came back as {:?}", exit);
    let Some((killed, _)) = run(&[b"linux", b"segv"])? else {
        return Ok(());
    };
    check!(
        killed == Exit::Signal(SIGSEGV),
        "a bad access ended as {:?}",
        killed
    );
    Ok(())
}
