// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `cargo xtask linux-source`: the Linux release that drivers are
//! translated from.
//!
//! Stage 5 rewrites Linux C drivers in safe Rust, against one pinned
//! release so that every translation reads the same code: the latest
//! stable release when it was pinned (the user's choice, 2026-11-21, over
//! the spec's long-term release). Its
//! source is downloaded (checked against kernel.org's published SHA-256)
//! and unpacked under `target/linux/`, never into the tree: no C is part
//! of Kestrel. A translated file names the file of this release it comes
//! from and carries that file's copyright lines.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::Result;

/// The latest stable release on 2026-11-21.
pub const VERSION: &str = "7.3.5";
const SHA256: &str = "8f293f83d54f0b7b9be56863ebc5e4ea79d73e530b4ae55c572be97ef39f0990";

/// Where the source is unpacked.
pub fn dir(root: &Path) -> PathBuf {
    root.join("target/linux").join(format!("linux-{VERSION}"))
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

/// Download, check and unpack the release, if that was not done yet.
pub fn source(root: &Path) -> Result<()> {
    let source = dir(root);
    if source.join("MAINTAINERS").exists() {
        println!("xtask: Linux {VERSION} is in {}", source.display());
        return Ok(());
    }
    let base = root.join("target/linux");
    fs::create_dir_all(&base).map_err(|e| e.to_string())?;
    let tarball = base.join(format!("linux-{VERSION}.tar.xz"));
    if !tarball.exists() {
        let major = VERSION.split('.').next().unwrap_or("7");
        let url =
            format!("https://cdn.kernel.org/pub/linux/kernel/v{major}.x/linux-{VERSION}.tar.xz");
        println!("xtask: downloading {url}");
        // About 150 MB: an interrupted download goes on where it stopped.
        let partial = tarball.with_extension("part");
        run(Command::new("curl")
            .args(["-sSfL", "-C", "-", "-o"])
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
    println!("xtask: unpacking into {}", base.display());
    run(Command::new("tar")
        .arg("-xJf")
        .arg(&tarball)
        .arg("-C")
        .arg(&base))?;
    println!("xtask: Linux {VERSION} is in {}", source.display());
    Ok(())
}
