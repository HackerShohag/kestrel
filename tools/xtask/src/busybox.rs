// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `cargo xtask busybox`: build a static BusyBox for the initramfs.
//!
//! BusyBox is C and is not part of Kestrel: its source is downloaded (one
//! pinned release, checked against its SHA-256), unpacked and built under
//! `target/busybox/`, never in the tree. The x86-64 build uses `musl-gcc`;
//! the AArch64 build uses `aarch64-linux-gnu-gcc`. When
//! `target/busybox/<arch>/busybox` exists, every initramfs `xtask` makes
//! for that architecture carries it as `/bin/busybox` with a link for each
//! applet, and the self-test runs its shell.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::{Arch, Result};

const VERSION: &str = "1.37.0";
const SHA256: &str = "3311dff32e746499f4df0d5df04d7eb396382d7e108bb9250e7b519b837043a4";

/// Where the build for `arch` puts its binary and its applet list.
pub fn dir(root: &Path, arch: Arch) -> PathBuf {
    root.join("target/busybox").join(arch.dir())
}

/// The binary and the paths of its applets (`/bin/ls`, `/usr/bin/awk`...),
/// if BusyBox was built for `arch`.
pub fn built(root: &Path, arch: Arch) -> Result<Option<(Vec<u8>, Vec<String>)>> {
    let dir = dir(root, arch);
    let Ok(binary) = fs::read(dir.join("busybox")) else {
        return Ok(None);
    };
    let links = fs::read_to_string(dir.join("busybox.links"))
        .map_err(|e| format!("reading {}: {e}", dir.join("busybox.links").display()))?;
    Ok(Some((binary, links.lines().map(str::to_string).collect())))
}

fn run(command: &mut Command) -> Result<()> {
    let shown = format!("{command:?}");
    let status = command
        .status()
        .map_err(|e| format!("cannot run {shown}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{shown} failed: {status}"))
    }
}

/// Download, check, unpack and build BusyBox for `arch`.
pub fn build(root: &Path, arch: Arch) -> Result<()> {
    let base = root.join("target/busybox");
    fs::create_dir_all(&base).map_err(|e| e.to_string())?;
    let tarball = base.join(format!("busybox-{VERSION}.tar.bz2"));
    if !tarball.exists() {
        let url = format!("https://busybox.net/downloads/busybox-{VERSION}.tar.bz2");
        println!("xtask: downloading {url}");
        let partial = tarball.with_extension("part");
        run(Command::new("curl")
            .args(["-sSfL", "-o"])
            .arg(&partial)
            .arg(&url))?;
        fs::rename(&partial, &tarball).map_err(|e| e.to_string())?;
    }
    let sum = Command::new("sha256sum")
        .arg(&tarball)
        .output()
        .map_err(|e| format!("cannot run sha256sum: {e}"))?;
    let sum = String::from_utf8_lossy(&sum.stdout);
    if sum.split_whitespace().next() != Some(SHA256) {
        let _ = fs::remove_file(&tarball);
        return Err(format!(
            "{} does not have the published SHA-256; removed it",
            tarball.display()
        ));
    }
    let source = base.join(format!("busybox-{VERSION}"));
    if !source.exists() {
        run(Command::new("tar")
            .arg("-xjf")
            .arg(&tarball)
            .arg("-C")
            .arg(&base))?;
    }

    let out = dir(root, arch);
    fs::create_dir_all(&out).map_err(|e| e.to_string())?;
    let make = || {
        let mut command = Command::new("make");
        command
            .arg("-C")
            .arg(&source)
            .arg(format!("O={}", out.display()));
        match arch {
            Arch::X86_64 => command.args(["CC=musl-gcc", "HOSTCC=gcc"]),
            Arch::Aarch64 => command.arg("CROSS_COMPILE=aarch64-linux-gnu-"),
        };
        command
    };
    run(make().arg("defconfig"))?;
    // Static; without `tc`, which no longer builds against current kernel
    // headers, and without the SHA instructions of x86, which 1.37 tries
    // to use on every architecture.
    let config = out.join(".config");
    let text = fs::read_to_string(&config).map_err(|e| e.to_string())?;
    let text = text
        .replace("# CONFIG_STATIC is not set", "CONFIG_STATIC=y")
        .replace("CONFIG_TC=y", "# CONFIG_TC is not set")
        .replace("CONFIG_SHA1_HWACCEL=y", "# CONFIG_SHA1_HWACCEL is not set")
        .replace(
            "CONFIG_SHA256_HWACCEL=y",
            "# CONFIG_SHA256_HWACCEL is not set",
        );
    fs::write(&config, text).map_err(|e| e.to_string())?;
    let jobs = std::thread::available_parallelism().map_or(4, |n| n.get());
    run(make().arg(format!("-j{jobs}")))?;
    run(make().arg("busybox.links"))?;
    println!("xtask: built {}", out.join("busybox").display());
    Ok(())
}
