// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Configuring the kernel, the way Linux is configured.
//!
//! The options are declared in `Kconfig` files (see `kconfig.rs`). A board
//! comes with a defconfig, `arch/<arch>/configs/<board>_defconfig`, that
//! says how its options differ from the defaults. Configuring writes the
//! complete configuration to `.config` at the root of the tree:
//!
//! ```text
//! cargo xtask oneplus-enchilada_defconfig   # or: cargo xtask defconfig oneplus-enchilada
//! cargo xtask menuconfig                    # change options interactively
//! cargo xtask config CMDLINE="reboot=60"    # change options from the command line
//! cargo xtask build                         # builds what .config describes
//! ```
//!
//! Every build reads `.config`. It hands the configuration to the build
//! script of the kernel image through a copy in `target/kestrel/config`,
//! and the build script turns each option into a `CONFIG_*` cfg or
//! environment variable for the Rust code.

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::{fs, mem};

use crate::kconfig::{Config, Kind, Symbol, Tree};
use crate::{Arch, Result, board};

/// The file the configuration is kept in, at the root of the tree.
pub const DOT_CONFIG: &str = ".config";
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// A machine the kernel can be configured for.
pub struct Machine {
    pub name: &'static str,
    pub arch: Arch,
    pub description: &'static str,
    /// How a real machine wants its kernel packaged. `None` for machines
    /// that QEMU emulates.
    pub boot_image: Option<&'static board::Board>,
}

impl Machine {
    pub fn emulated(&self) -> bool {
        self.boot_image.is_none()
    }
}

pub fn machines() -> Vec<Machine> {
    vec![
        Machine {
            name: "q35",
            arch: Arch::X86_64,
            description: "PC emulated by QEMU (q35, UEFI firmware)",
            boot_image: None,
        },
        Machine {
            name: "virt",
            arch: Arch::Aarch64,
            description: "ARM machine emulated by QEMU (virt, GICv3)",
            boot_image: None,
        },
        Machine {
            name: "oneplus-enchilada",
            arch: Arch::Aarch64,
            description: "OnePlus 6 phone (boot image for fastboot)",
            boot_image: board::find("oneplus-enchilada"),
        },
    ]
}

fn machine(name: &str) -> Option<Machine> {
    machines().into_iter().find(|machine| machine.name == name)
}

/// The configuration a command runs with.
pub struct Setup {
    pub config: Config,
    pub machine: Machine,
    pub tree: Tree,
}

pub fn tree(root: &Path) -> Result<Tree> {
    let tree = Tree::read(root)?;
    tree.check()?;
    Ok(tree)
}

/// Where the defconfig called `name` (with or without `_defconfig`) is.
fn defconfig_path(root: &Path, name: &str) -> Option<PathBuf> {
    let name = name.strip_suffix("_defconfig").unwrap_or(name);
    machines().iter().find_map(|machine| {
        let path = root
            .join("arch")
            .join(machine.arch.dir())
            .join("configs")
            .join(format!("{name}_defconfig"));
        path.exists().then_some(path)
    })
}

/// The defconfigs there are, by name, in the order of the board list.
fn defconfigs(root: &Path) -> Vec<String> {
    machines()
        .iter()
        .filter(|machine| defconfig_path(root, machine.name).is_some())
        .map(|machine| format!("{}_defconfig", machine.name))
        .collect()
}

fn read_config(tree: &Tree, path: &Path) -> Result<Config> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let (config, warnings) =
        Config::parse(&text, tree).map_err(|e| format!("{}: {e}", path.display()))?;
    for warning in warnings {
        eprintln!("xtask: {}: {warning}", path.display());
    }
    Ok(config)
}

/// Check the board, set what follows from it, and fill in the rest.
fn complete(tree: Tree, mut config: Config) -> Result<Setup> {
    let name = config.get("BOARD").to_string();
    let machine = machine(&name).ok_or_else(|| {
        let known: Vec<&str> = machines().iter().map(|machine| machine.name).collect();
        if name.is_empty() {
            format!("no board is configured; boards: {}", known.join(", "))
        } else {
            format!("unknown board `{name}`; boards: {}", known.join(", "))
        }
    })?;
    for arch in [Arch::X86_64, Arch::Aarch64] {
        let value = if arch == machine.arch { "y" } else { "n" };
        config.set(&tree, arch.symbol(), value)?;
    }
    config.resolve(&tree);
    Ok(Setup {
        config,
        machine,
        tree,
    })
}

/// The configuration of the defconfig called `name`.
pub fn from_defconfig(root: &Path, name: &str) -> Result<Setup> {
    let tree = tree(root)?;
    let path = defconfig_path(root, name).ok_or_else(|| {
        format!(
            "there is no defconfig called `{name}`; there are: {}",
            defconfigs(root).join(", ")
        )
    })?;
    let config = read_config(&tree, &path)?;
    let setup = complete(tree, config)?;
    let expected = root.join("arch").join(setup.machine.arch.dir());
    if !path.starts_with(&expected) {
        return Err(format!(
            "{} configures board `{}`, whose defconfig belongs in {}",
            path.display(),
            setup.machine.name,
            expected.join("configs").display()
        ));
    }
    Ok(setup)
}

/// The configuration in `.config`. Building without one is an error, as
/// it is for Linux: the board has to be chosen first.
pub fn from_dot_config(root: &Path) -> Result<Setup> {
    let path = root.join(DOT_CONFIG);
    if !path.exists() {
        return Err(format!(
            "there is no {DOT_CONFIG}: configure the kernel first, for example\n\
             \n    cargo xtask {}\n\n\
             (defconfigs: {}). Or name a configuration for this command only, with \
             --defconfig NAME or --arch x86|arm64.",
            defconfigs(root)
                .first()
                .map_or("defconfig NAME", String::as_str),
            defconfigs(root).join(", ")
        ));
    }
    let tree = tree(root)?;
    let config = read_config(&tree, &path)?;
    complete(tree, config)
}

/// Write `.config`, keeping the one before as `.config.old`.
fn save(root: &Path, setup: &Setup) -> Result<()> {
    let path = root.join(DOT_CONFIG);
    if path.exists() {
        fs::rename(&path, root.join(".config.old")).map_err(|e| e.to_string())?;
    }
    fs::write(&path, setup.config.render(&setup.tree, VERSION)).map_err(|e| e.to_string())?;
    println!(
        "xtask: configuration written to {DOT_CONFIG} (board {}: {})",
        setup.machine.name, setup.machine.description
    );
    Ok(())
}

/// Write the configuration where the kernel's build script reads it, if
/// it changed, and return the path.
pub fn kernel_config_file(root: &Path, setup: &Setup) -> Result<PathBuf> {
    let directory = root.join("target/kestrel");
    fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
    let path = directory.join("config");
    let text = setup.config.render(&setup.tree, VERSION);
    if fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
        fs::write(&path, text).map_err(|e| e.to_string())?;
    }
    Ok(path)
}

/// `cargo xtask defconfig [NAME]` and `cargo xtask NAME_defconfig`.
pub fn defconfig(root: &Path, name: Option<&str>) -> Result<()> {
    let Some(name) = name else {
        println!("Boards and their defconfigs:");
        for machine in machines() {
            if defconfig_path(root, machine.name).is_some() {
                println!(
                    "  {:<28} {:<6} {}",
                    format!("{}_defconfig", machine.name),
                    machine.arch.dir(),
                    machine.description
                );
            }
        }
        println!("\nConfigure with: cargo xtask <name>_defconfig");
        return Ok(());
    };
    save(root, &from_defconfig(root, name)?)
}

/// `cargo xtask config [SYMBOL=VALUE...]`: show the configuration, or
/// change options in `.config`.
pub fn config(root: &Path, assignments: &[String]) -> Result<()> {
    let mut setup = from_dot_config(root)?;
    if assignments.is_empty() {
        print!("{}", setup.config.render(&setup.tree, VERSION));
        return Ok(());
    }
    let mut config = mem::take(&mut setup.config);
    for assignment in assignments {
        let (name, value) = assignment
            .split_once('=')
            .ok_or_else(|| format!("`{assignment}` is not SYMBOL=VALUE"))?;
        let name = name.strip_prefix("CONFIG_").unwrap_or(name);
        let symbol = setup
            .tree
            .symbol(name)
            .ok_or_else(|| format!("there is no option CONFIG_{name}"))?;
        if symbol.prompt.is_none() {
            return Err(format!(
                "CONFIG_{name} is not set by hand; it follows from the board"
            ));
        }
        config.set(&setup.tree, name, value)?;
    }
    let setup = complete(setup.tree, config)?;
    for assignment in assignments {
        let name = assignment.split('=').next().unwrap_or("");
        let name = name.strip_prefix("CONFIG_").unwrap_or(name);
        let wanted = assignment.split_once('=').map_or("", |(_, value)| value);
        if setup.config.get(name) != wanted {
            println!(
                "xtask: CONFIG_{name} is {} because of what it depends on",
                setup.config.get(name)
            );
        }
    }
    save(root, &setup)
}

/// `cargo xtask savedefconfig`: write `defconfig` with only what differs
/// from the defaults, ready to become a board's defconfig.
pub fn savedefconfig(root: &Path) -> Result<()> {
    let setup = from_dot_config(root)?;
    let path = root.join("defconfig");
    fs::write(&path, setup.config.minimal(&setup.tree)).map_err(|e| e.to_string())?;
    println!(
        "xtask: wrote {}; to make it the board's: mv defconfig arch/{}/configs/{}_defconfig",
        path.display(),
        setup.machine.arch.dir(),
        setup.machine.name
    );
    Ok(())
}

fn visible(setup: &Setup) -> Vec<&Symbol> {
    setup
        .tree
        .symbols
        .iter()
        .filter(|symbol| symbol.prompt.is_some())
        .filter(|symbol| {
            symbol
                .depends_on
                .as_ref()
                .is_none_or(|dependency| setup.config.enabled(dependency))
        })
        .collect()
}

fn read_line(input: &mut impl BufRead) -> Option<String> {
    let _ = io::stdout().flush();
    let mut line = String::new();
    match input.read_line(&mut line) {
        Ok(0) | Err(_) => None,
        Ok(_) => Some(line.trim_end_matches(['\n', '\r']).to_string()),
    }
}

/// `cargo xtask menuconfig`: change options interactively, a line at a
/// time, and save them to `.config`.
pub fn menuconfig(root: &Path) -> Result<()> {
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let mut setup = match from_dot_config(root) {
        Ok(setup) => setup,
        Err(_) if !root.join(DOT_CONFIG).exists() => {
            println!("There is no {DOT_CONFIG} yet. Choose a board to start from:");
            match choose_board(root, &mut input)? {
                Some(setup) => setup,
                None => return Ok(()),
            }
        }
        Err(error) => return Err(error),
    };
    let mut changed = false;
    loop {
        println!("\n{} {VERSION}\n", setup.tree.title);
        let symbols = visible(&setup);
        for (index, symbol) in symbols.iter().enumerate() {
            let value = setup.config.get(&symbol.name);
            let shown = match (symbol.kind, symbol.name.as_str()) {
                (_, "BOARD") => format!("{value} ({})", setup.machine.description),
                (Kind::Bool, _) => String::from(if value == "y" { "[*]" } else { "[ ]" }),
                (Kind::String, _) => format!("\"{value}\""),
            };
            println!(
                "  {:>2}  {:<58} {shown}",
                index + 1,
                symbol.prompt.as_deref().unwrap_or("")
            );
        }
        print!(
            "\nNumber to change, `?N` for help on one, `s` to save and leave, `q` to leave without saving: "
        );
        let Some(answer) = read_line(&mut input) else {
            println!();
            break;
        };
        let answer = answer.trim();
        match answer {
            "s" => {
                save(root, &setup)?;
                return Ok(());
            }
            "q" => break,
            _ => {}
        }
        let (help, number) = match answer.strip_prefix('?') {
            Some(rest) => (true, rest.trim()),
            None => (false, answer),
        };
        let Some(symbol) = number
            .parse::<usize>()
            .ok()
            .and_then(|number| number.checked_sub(1))
            .and_then(|index| symbols.get(index))
            .map(|symbol| (*symbol).clone())
        else {
            println!("(not an option number)");
            continue;
        };
        if help {
            println!("\nCONFIG_{} ({}):\n", symbol.name, symbol.file);
            for line in symbol.help.lines() {
                println!("  {line}");
            }
            continue;
        }
        if symbol.name == "BOARD" {
            println!("Changing the board starts again from the new board's defconfig.");
            if let Some(fresh) = choose_board(root, &mut input)? {
                setup = fresh;
                changed = true;
            }
            continue;
        }
        let mut config = mem::take(&mut setup.config);
        match symbol.kind {
            Kind::Bool => {
                let toggled = if config.enabled(&symbol.name) {
                    "n"
                } else {
                    "y"
                };
                config.set(&setup.tree, &symbol.name, toggled)?;
            }
            Kind::String => {
                print!(
                    "New value for CONFIG_{} (now \"{}\"; empty keeps it, `-` clears it): ",
                    symbol.name,
                    config.get(&symbol.name)
                );
                match read_line(&mut input).as_deref() {
                    None | Some("") => {}
                    Some("-") => config.set(&setup.tree, &symbol.name, "")?,
                    Some(value) => config.set(&setup.tree, &symbol.name, value)?,
                }
            }
        }
        setup = complete(setup.tree, config)?;
        changed = true;
    }
    if changed {
        println!("Left without saving; {DOT_CONFIG} is as it was.");
    }
    Ok(())
}

fn choose_board(root: &Path, input: &mut impl BufRead) -> Result<Option<Setup>> {
    let names: Vec<(String, String)> = machines()
        .iter()
        .filter(|machine| defconfig_path(root, machine.name).is_some())
        .map(|machine| (machine.name.to_string(), machine.description.to_string()))
        .collect();
    for (index, (name, description)) in names.iter().enumerate() {
        println!("  {:>2}  {name:<20} {description}", index + 1);
    }
    print!("Board number (empty to cancel): ");
    let Some(answer) = read_line(input) else {
        return Ok(None);
    };
    let Some((name, _)) = answer
        .trim()
        .parse::<usize>()
        .ok()
        .and_then(|number| number.checked_sub(1))
        .and_then(|index| names.get(index))
    else {
        return Ok(None);
    };
    from_defconfig(root, name).map(Some)
}
