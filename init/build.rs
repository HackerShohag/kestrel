// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    // The directory under `arch/` has the name Linux gives the
    // architecture, which is not always Rust's.
    let arch = match std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        _ => "x86",
    };
    // One linker script per architecture, kept with the architecture: the
    // images differ in link address and in what the boot protocol needs to
    // find in them.
    let script = format!("{dir}/../arch/{arch}/kernel/kestrel.lds");
    println!("cargo:rerun-if-changed={script}");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("none") {
        println!("cargo:rustc-link-arg-bins=-T{script}");
        println!("cargo:rustc-link-arg-bins=-zmax-page-size=0x1000");
    }
}
