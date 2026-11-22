// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    println!("cargo:rerun-if-changed=../selftest/user.lds");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("none") {
        println!("cargo:rustc-link-arg-bins=-zmax-page-size=0x1000");
        // The same layout as the Tier 2 program: linked at 0x400000.
        for program in ["linux-test", "dynamic-test"] {
            println!("cargo:rustc-link-arg-bin={program}=-T{dir}/../selftest/user.lds");
        }
        // Where the initramfs has the interpreter.
        println!("cargo:rustc-link-arg-bin=dynamic-test=--dynamic-linker=/usr/test/interp");
        // The interpreter is position-independent, as dynamic linkers are.
        println!("cargo:rustc-link-arg-bin=dynamic-interp=-pie");
        println!("cargo:rustc-link-arg-bin=dynamic-interp=--no-dynamic-linker");
    }
}
