// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Build script of the kernel image: picks the linker script, and turns
//! the kernel configuration into what the Rust code can see, the way
//! Linux does for its Rust code. A bool option that is set becomes a cfg
//! (`#[cfg(CONFIG_SELFTEST)]`); a string option becomes an environment
//! variable at compile time (`env!("CONFIG_CMDLINE")`).
//!
//! The configuration is the file `KESTREL_CONFIG` names (`cargo xtask`
//! sets it), else `.config` at the root of the tree, else the defaults of
//! the `Kconfig` files.

use std::path::Path;

#[path = "../tools/xtask/src/kconfig.rs"]
mod kconfig;

use kconfig::{Config, Kind, Tree};

fn main() {
    let dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
    let root = Path::new(&dir).parent().expect("init is below the root");

    // The directory under `arch/` has the name Linux gives the
    // architecture, which is not always Rust's.
    let arch = match std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        _ => "x86",
    };
    // One linker script per architecture, kept with the architecture: the
    // images differ in link address and in what the boot protocol needs to
    // find in them.
    let script = root.join(format!("arch/{arch}/kernel/kestrel.lds"));
    println!("cargo:rerun-if-changed={}", script.display());
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("none") {
        println!("cargo:rustc-link-arg-bins=-T{}", script.display());
        println!("cargo:rustc-link-arg-bins=-zmax-page-size=0x1000");
    }

    // The Tier 2 domain of the self-test, a program built by `xtask` before
    // the kernel. A plain `cargo build` of the kernel has none: the
    // self-test then skips its Tier 2 tests.
    println!("cargo:rerun-if-env-changed=KESTREL_TIER2_IMAGE");
    let image = match std::env::var("KESTREL_TIER2_IMAGE") {
        Ok(path) => {
            println!("cargo:rerun-if-changed={path}");
            path
        }
        Err(_) => {
            let empty = Path::new(&std::env::var("OUT_DIR").unwrap()).join("no-tier2-image");
            std::fs::write(&empty, b"").unwrap();
            empty.display().to_string()
        }
    };
    println!("cargo::rustc-env=KESTREL_TIER2_IMAGE={image}");

    let tree = Tree::read(root).unwrap_or_else(|error| panic!("reading Kconfig: {error}"));
    for file in &tree.files {
        println!("cargo:rerun-if-changed={}", file.display());
    }
    println!("cargo:rerun-if-env-changed=KESTREL_CONFIG");
    let path = match std::env::var("KESTREL_CONFIG") {
        Ok(path) => Path::new(&path).to_path_buf(),
        Err(_) => root.join(".config"),
    };
    println!("cargo:rerun-if-changed={}", path.display());
    let mut config = match std::fs::read_to_string(&path) {
        Ok(text) => {
            let (config, warnings) = Config::parse(&text, &tree)
                .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
            for warning in warnings {
                println!("cargo:warning={}: {warning}", path.display());
            }
            config
        }
        Err(_) => Config::default(),
    };
    config.resolve(&tree);

    for symbol in &tree.symbols {
        let name = &symbol.name;
        match symbol.kind {
            Kind::Bool => {
                println!("cargo::rustc-check-cfg=cfg(CONFIG_{name})");
                if config.enabled(name) {
                    println!("cargo::rustc-cfg=CONFIG_{name}");
                }
            }
            Kind::String => {
                println!("cargo::rustc-env=CONFIG_{name}={}", config.get(name));
            }
        }
    }
}
