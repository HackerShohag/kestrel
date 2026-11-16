// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

fn main() {
    // The same layout as the Tier 2 program: linked at 0x400000.
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:rerun-if-changed=../selftest/user.lds");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("none") {
        println!("cargo:rustc-link-arg-bins=-T{dir}/../selftest/user.lds");
        println!("cargo:rustc-link-arg-bins=-zmax-page-size=0x1000");
    }
}
