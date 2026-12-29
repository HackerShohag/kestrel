// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Configuring the kernel, the way Linux is configured.
//!
//! The options are declared in `Kconfig` files (see `kconfig.rs`). A board
//! comes with a defconfig, `arch/<arch>/configs/<board>_defconfig`, that
//! says how its options differ from the defaults. The configuration
//! targets are Linux's, with the same names and the same behaviour; they
//! are described in `Documentation/kbuild/kconfig.md`. Each writes the
//! complete configuration to `.config` at the root of the tree, keeping the
//! one before as `.config.old`.
//!
//! Every build reads `.config`. It hands the configuration to the build
//! script of the kernel image through a copy in `target/kestrel/config`,
//! and the build script turns each option into a `CONFIG_*` cfg or
//! environment variable for the Rust code.

use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::{fs, mem};

use crate::kconfig::{Config, Entry, Kind, Menu, Tree};
use crate::{Arch, Result, board};

/// The file the configuration is kept in, at the root of the tree.
pub const DOT_CONFIG: &str = ".config";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// A machine the kernel can be configured for.
#[derive(Clone)]
pub struct Machine {
    pub name: &'static str,
    /// The member of the board choice in `arch/Kconfig` that selects it.
    pub symbol: &'static str,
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
            symbol: "BOARD_Q35",
            arch: Arch::X86_64,
            description: "PC emulated by QEMU (q35, UEFI firmware)",
            boot_image: None,
        },
        Machine {
            name: "virt",
            symbol: "BOARD_VIRT",
            arch: Arch::Aarch64,
            description: "ARM machine emulated by QEMU (virt, GICv3)",
            boot_image: None,
        },
        Machine {
            name: "oneplus-enchilada",
            symbol: "BOARD_ONEPLUS_ENCHILADA",
            arch: Arch::Aarch64,
            description: "OnePlus 6 phone (boot image for fastboot)",
            boot_image: board::find("oneplus-enchilada"),
        },
    ]
}

/// The board QEMU emulates for an architecture: what `defconfig` and
/// `--arch` pick.
pub fn default_board(arch: Arch) -> &'static str {
    match arch {
        Arch::X86_64 => "q35",
        Arch::Aarch64 => "virt",
    }
}

/// A configuration that has been worked out, and the machine it is for.
pub struct Setup {
    pub tree: Tree,
    pub config: Config,
    pub machine: Machine,
}

impl Setup {
    pub fn render(&self) -> String {
        self.config
            .render(&self.tree, self.machine.arch.dir(), VERSION)
    }

    pub fn title(&self) -> String {
        self.tree.title(self.machine.arch.dir(), VERSION)
    }
}

pub fn tree(root: &Path) -> Result<Tree> {
    Tree::read(root)
}

/// Where the defconfig called `name` (with or without `_defconfig`) is.
fn defconfig_path(root: &Path, name: &str) -> Option<PathBuf> {
    let name = name.strip_suffix("_defconfig").unwrap_or(name);
    [Arch::X86_64, Arch::Aarch64].iter().find_map(|arch| {
        let path = root
            .join("arch")
            .join(arch.dir())
            .join("configs")
            .join(format!("{name}_defconfig"));
        path.exists().then_some(path)
    })
}

/// The defconfigs there are, in the order of the board list.
pub fn defconfigs(root: &Path) -> Vec<(String, Machine)> {
    machines()
        .into_iter()
        .filter(|machine| defconfig_path(root, machine.name).is_some())
        .map(|machine| (format!("{}_defconfig", machine.name), machine))
        .collect()
}

/// Read a configuration file without working anything out.
fn read_raw(tree: &Tree, path: &Path) -> Result<Config> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let (config, warnings) =
        Config::parse(&text, tree).map_err(|e| format!("{}: {e}", path.display()))?;
    for warning in warnings {
        eprintln!("xtask: {}: {warning}", path.display());
    }
    Ok(config)
}

/// Work the configuration out and find the machine it is for.
pub fn finish(tree: Tree, mut config: Config) -> Result<Setup> {
    config.resolve(&tree);
    let name = config.get("BOARD").to_string();
    let machine = machines()
        .into_iter()
        .find(|machine| machine.name == name)
        .ok_or_else(|| {
            format!("the configuration names no known board (CONFIG_BOARD=\"{name}\")")
        })?;
    if !config.enabled(machine.arch.symbol()) {
        return Err(format!(
            "board {name} needs CONFIG_{}, which the configuration does not have",
            machine.arch.symbol()
        ));
    }
    Ok(Setup {
        tree,
        config,
        machine,
    })
}

/// The configuration of the defconfig called `name`.
pub fn from_defconfig(root: &Path, name: &str) -> Result<Setup> {
    let tree = tree(root)?;
    let path = defconfig_path(root, name).ok_or_else(|| {
        let known: Vec<String> = defconfigs(root).into_iter().map(|(name, _)| name).collect();
        format!(
            "there is no defconfig called `{name}`; there are: {}",
            known.join(", ")
        )
    })?;
    let config = read_raw(&tree, &path)?;
    let setup = finish(tree, config)?;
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
        let known: Vec<String> = defconfigs(root).into_iter().map(|(name, _)| name).collect();
        return Err(format!(
            "there is no {DOT_CONFIG}: configure the kernel first, for example\n\
             \n    make menuconfig        (or: cargo xtask menuconfig)\n    \
             make {}\n\n\
             Defconfigs: {}. A single command can also name a configuration for \
             itself, with --defconfig NAME or --arch x86|arm64.",
            known.first().map_or("defconfig", String::as_str),
            known.join(", ")
        ));
    }
    let tree = tree(root)?;
    let config = read_raw(&tree, &path)?;
    finish(tree, config)
}

/// `.config` as it is, if there is one, and the defaults otherwise: the
/// starting point of the targets that update a configuration.
fn current_or_defaults(root: &Path) -> Result<(Tree, Config, Config)> {
    let tree = tree(root)?;
    let path = root.join(DOT_CONFIG);
    let raw = if path.exists() {
        read_raw(&tree, &path)?
    } else {
        println!("#\n# No {DOT_CONFIG} yet: starting from the defaults\n#");
        Config::default()
    };
    let mut config = raw.clone();
    config.resolve(&tree);
    Ok((tree, raw, config))
}

/// Write `path`, keeping what was there as `<path>.old`.
pub fn save_to(setup: &Setup, path: &Path) -> Result<()> {
    if path.exists() {
        let mut old = path.as_os_str().to_owned();
        old.push(".old");
        fs::rename(path, &old).map_err(|e| e.to_string())?;
    }
    fs::write(path, setup.render()).map_err(|e| format!("{}: {e}", path.display()))
}

fn save(root: &Path, setup: &Setup) -> Result<()> {
    save_to(setup, &root.join(DOT_CONFIG))?;
    println!(
        "#\n# configuration written to {DOT_CONFIG}\n# board: {} ({})\n#",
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
    let text = setup.render();
    if fs::read_to_string(&path).ok().as_deref() != Some(text.as_str()) {
        fs::write(&path, text).map_err(|e| e.to_string())?;
    }
    Ok(path)
}

/// `NAME_defconfig`, and `defconfig`: the default board of the
/// architecture asked for (x86 if none is).
pub fn defconfig(root: &Path, name: Option<&str>, arch: Option<Arch>) -> Result<()> {
    let name = name.unwrap_or_else(|| default_board(arch.unwrap_or(Arch::X86_64)));
    save(root, &from_defconfig(root, name)?)
}

/// Whether `config` (as read from the file, nothing worked out) says
/// anything about the visible entries this one stands for.
fn is_new(tree: &Tree, raw: &Config, entry: &Entry) -> bool {
    match entry {
        Entry::Symbol(index) => !raw.values.contains_key(&tree.symbols[*index].name),
        Entry::Choice(index) => tree.choices[*index]
            .members
            .iter()
            .all(|&member| !raw.values.contains_key(&tree.symbols[member].name)),
        _ => false,
    }
}

/// Which questions `config` and `oldconfig` ask.
#[derive(Clone, Copy, PartialEq)]
pub enum Ask {
    /// Every visible option, as `make config` does.
    All,
    /// Only options the configuration says nothing about.
    New,
}

/// `config` and `oldconfig`: the line-oriented program, as Linux's.
pub fn conf(root: &Path, ask: Ask) -> Result<()> {
    let (tree, raw, config) = current_or_defaults(root)?;
    let stdin = io::stdin();
    let mut session = Session {
        tree: &tree,
        raw,
        config,
        input: stdin.lock(),
        ask,
        ended: false,
        asked: 0,
        headings: Vec::new(),
        terminal: io::IsTerminal::is_terminal(&io::stdin()),
    };
    let arch = machines()
        .into_iter()
        .find(|machine| session.config.enabled(machine.symbol))
        .map_or("x86", |machine| machine.arch.dir());
    println!("*\n* {}\n*", tree.title(arch, VERSION));
    session.menu(&tree.root, false);
    if ask == Ask::New && session.asked == 0 {
        println!("#\n# No change to the configuration in {DOT_CONFIG}\n#");
    }
    let config = mem::take(&mut session.config);
    drop(session);
    save(root, &finish(tree, config)?)
}

struct Session<'t, R> {
    tree: &'t Tree,
    raw: Config,
    config: Config,
    input: R,
    ask: Ask,
    /// The input ended: the remaining questions keep their answers.
    ended: bool,
    asked: usize,
    /// Titles of the menus entered whose heading is not printed yet.
    headings: Vec<String>,
    /// Whether answers come from a terminal, which shows them already.
    terminal: bool,
}

impl<R: BufRead> Session<'_, R> {
    fn read(&mut self) -> Option<String> {
        if self.ended {
            println!();
            return None;
        }
        let _ = io::stdout().flush();
        let mut line = String::new();
        match self.input.read_line(&mut line) {
            Ok(0) | Err(_) => {
                println!();
                self.ended = true;
                None
            }
            Ok(_) => {
                let line = line.trim().to_string();
                // Answers from a file or a pipe are shown, as Linux does.
                if !self.terminal {
                    println!("{line}");
                }
                Some(line)
            }
        }
    }

    fn wanted(&self, entry: &Entry) -> bool {
        self.ask == Ask::All || is_new(self.tree, &self.raw, entry)
    }

    fn menu(&mut self, menu: &Menu, titled: bool) {
        if titled {
            self.headings.push(menu.title.clone());
        }
        for entry in &menu.entries {
            match entry {
                Entry::Menu(inner) => {
                    if inner
                        .depends
                        .iter()
                        .all(|expr| expr.eval(&self.config.values))
                    {
                        self.menu(inner, true);
                    }
                }
                Entry::Comment(text, depends) => {
                    if self.ask == Ask::All && depends.iter().all(|e| e.eval(&self.config.values)) {
                        println!("*\n* {text}\n*");
                    }
                }
                Entry::Symbol(_) | Entry::Choice(_) => {
                    if !self.visible(entry) || !self.wanted(entry) {
                        continue;
                    }
                    for heading in self.headings.drain(..) {
                        println!("*\n* {heading}\n*");
                    }
                    self.question(entry);
                    self.config.resolve(self.tree);
                }
            }
        }
        if titled {
            // Nothing was asked in it: its heading goes unprinted.
            self.headings.pop();
        }
    }

    fn visible(&self, entry: &Entry) -> bool {
        match entry {
            Entry::Symbol(index) => self.config.visible(&self.tree.symbols[*index]),
            Entry::Choice(index) => {
                let choice = &self.tree.choices[*index];
                self.config.choice_visible(choice)
                    && choice
                        .members
                        .iter()
                        .any(|&member| self.config.visible(&self.tree.symbols[member]))
            }
            _ => false,
        }
    }

    fn question(&mut self, entry: &Entry) {
        self.asked += 1;
        let new = if is_new(self.tree, &self.raw, entry) {
            " (NEW)"
        } else {
            ""
        };
        match entry {
            Entry::Symbol(index) => {
                let symbol = &self.tree.symbols[*index];
                let prompt = symbol.prompt.as_deref().unwrap_or("");
                loop {
                    let value = self.config.get(&symbol.name).to_string();
                    match symbol.kind {
                        Kind::Bool => {
                            let choices = if value == "y" { "Y/n/?" } else { "N/y/?" };
                            print!("{prompt} ({}) [{choices}]{new} ", symbol.name);
                        }
                        Kind::String => print!("{prompt} ({}) [{value}]{new} ", symbol.name),
                    }
                    let Some(answer) = self.read() else { return };
                    match (symbol.kind, answer.as_str()) {
                        (_, "") => return,
                        (_, "?") => print_help(self.tree, &self.config, entry),
                        (Kind::Bool, "y" | "Y" | "n" | "N") => {
                            let _ =
                                self.config
                                    .set(self.tree, &symbol.name, &answer.to_lowercase());
                            return;
                        }
                        (Kind::Bool, _) => {}
                        (Kind::String, _) => {
                            let _ = self.config.set(self.tree, &symbol.name, &answer);
                            return;
                        }
                    }
                }
            }
            Entry::Choice(index) => {
                let choice = &self.tree.choices[*index];
                let members: Vec<_> = choice
                    .members
                    .iter()
                    .map(|&member| &self.tree.symbols[member])
                    .filter(|member| self.config.visible(member))
                    .collect();
                loop {
                    println!("{}{new}", choice.prompt);
                    for (number, member) in members.iter().enumerate() {
                        let mark = if self.config.enabled(&member.name) {
                            ">"
                        } else {
                            " "
                        };
                        println!(
                            "{mark} {}. {} ({})",
                            number + 1,
                            member.prompt.as_deref().unwrap_or(""),
                            member.name
                        );
                    }
                    print!("choice[1-{}?]: ", members.len());
                    let Some(answer) = self.read() else { return };
                    if answer.is_empty() {
                        return;
                    }
                    if answer == "?" {
                        print_help(self.tree, &self.config, entry);
                        continue;
                    }
                    if let Some(member) = answer
                        .parse::<usize>()
                        .ok()
                        .and_then(|number| number.checked_sub(1))
                        .and_then(|index| members.get(index))
                    {
                        let _ = self.config.set(self.tree, &member.name, "y");
                        return;
                    }
                }
            }
            _ => {}
        }
    }
}

fn print_help(tree: &Tree, config: &Config, entry: &Entry) {
    println!();
    for line in help_text(tree, config, entry).lines() {
        println!("{line}");
    }
    println!();
}

/// What the help screens show about an entry, the way Linux shows it.
pub fn help_text(tree: &Tree, config: &Config, entry: &Entry) -> String {
    let mut text = String::new();
    let location = |location: &[String]| {
        let mut text = String::from("  Location:\n");
        for (depth, title) in location.iter().enumerate() {
            text.push_str(&format!("{}-> {title}\n", "  ".repeat(depth + 2)));
        }
        text
    };
    match entry {
        Entry::Symbol(index) => {
            let symbol = &tree.symbols[*index];
            text.push_str(&format!("CONFIG_{}:\n\n", symbol.name));
            if symbol.help.is_empty() {
                text.push_str("There is no help available for this option.\n");
            } else {
                text.push_str(&symbol.help);
                text.push('\n');
            }
            text.push('\n');
            text.push_str(&symbol_info(tree, config, *index));
        }
        Entry::Choice(index) => {
            let choice = &tree.choices[*index];
            if choice.help.is_empty() {
                text.push_str("There is no help available for this option.\n");
            } else {
                text.push_str(&choice.help);
                text.push('\n');
            }
            text.push_str(&format!(
                "\nChoice: {}\nDefined at {}:{}\n",
                choice.prompt, choice.file, choice.line
            ));
            text.push_str(&location(&choice.location));
            text.push_str("  Members:\n");
            for &member in &choice.members {
                let member = &tree.symbols[member];
                text.push_str(&format!(
                    "    {} [={}]\n",
                    member.name,
                    config.get(&member.name)
                ));
            }
        }
        Entry::Menu(menu) => {
            text.push_str(&format!(
                "{}\n\nThere is no help available for this menu.\n",
                menu.title
            ));
        }
        Entry::Comment(comment, _) => text.push_str(&format!("{comment}\n")),
    }
    text
}

/// The `Symbol:` block of a help or search screen.
pub fn symbol_info(tree: &Tree, config: &Config, index: usize) -> String {
    let symbol = &tree.symbols[index];
    let mut text = format!(
        "Symbol: {} [={}]\nType  : {}\nDefined at {}:{}\n",
        symbol.name,
        config.get(&symbol.name),
        symbol.kind.name(),
        symbol.file,
        symbol.line
    );
    if let Some(prompt) = &symbol.prompt {
        text.push_str(&format!("  Prompt: {prompt}\n"));
    }
    if !symbol.depends.is_empty() {
        let depends: Vec<String> = symbol
            .depends
            .iter()
            .map(|expr| expr.describe(&config.values))
            .collect();
        text.push_str(&format!("  Depends on: {}\n", depends.join(" && ")));
    }
    if let Some(choice) = symbol.choice {
        text.push_str(&format!(
            "  Member of the choice: {}\n",
            tree.choices[choice].prompt
        ));
    }
    text.push_str("  Location:\n");
    for (depth, title) in symbol.location.iter().enumerate() {
        text.push_str(&format!("{}-> {title}\n", "  ".repeat(depth + 2)));
    }
    if !symbol.selects.is_empty() {
        let selects: Vec<&str> = symbol
            .selects
            .iter()
            .map(|(name, _)| name.as_str())
            .collect();
        text.push_str(&format!("Selects: {}\n", selects.join(" && ")));
    }
    let selected_by = tree.selected_by(&symbol.name);
    if !selected_by.is_empty() {
        text.push_str(&format!(
            "Selected by [{}]:\n",
            if selected_by.iter().any(|s| config.enabled(&s.name)) {
                "y"
            } else {
                "n"
            }
        ));
        for selector in selected_by {
            text.push_str(&format!(
                "  - {} [={}]\n",
                selector.name,
                config.get(&selector.name)
            ));
        }
    }
    text
}

/// `olddefconfig`: options the configuration says nothing about get
/// their defaults, without questions.
pub fn olddefconfig(root: &Path) -> Result<()> {
    let (tree, _, config) = current_or_defaults(root)?;
    save(root, &finish(tree, config)?)
}

/// `listnewconfig`: the options the configuration says nothing about.
pub fn listnewconfig(root: &Path) -> Result<()> {
    let tree = tree(root)?;
    let raw = read_raw(&tree, &root.join(DOT_CONFIG))?;
    let mut config = raw.clone();
    config.resolve(&tree);
    for symbol in &tree.symbols {
        if config.visible(symbol) && !raw.values.contains_key(&symbol.name) {
            println!("CONFIG_{}={}", symbol.name, config.get(&symbol.name));
        }
    }
    Ok(())
}

/// `savedefconfig`: write `defconfig` with only what differs from the
/// defaults, ready to become a board's defconfig.
pub fn savedefconfig(root: &Path) -> Result<()> {
    let setup = from_dot_config(root)?;
    let path = root.join("defconfig");
    fs::write(&path, setup.config.minimal(&setup.tree)).map_err(|e| e.to_string())?;
    println!(
        "#\n# minimal configuration written to defconfig\n# to make it the board's: \
         mv defconfig arch/{}/configs/{}_defconfig\n#",
        setup.machine.arch.dir(),
        setup.machine.name
    );
    Ok(())
}

/// What `allnoconfig`, `allyesconfig` and `alldefconfig` answer.
#[derive(Clone, Copy)]
pub enum All {
    No,
    Yes,
    Default,
}

/// `allnoconfig`, `allyesconfig`, `alldefconfig`: every visible bool
/// answered the same way, from scratch. Choices take their defaults.
pub fn all(root: &Path, answer: All) -> Result<()> {
    let tree = tree(root)?;
    let mut config = Config::default();
    if let All::No | All::Yes = answer {
        let value = if let All::Yes = answer { "y" } else { "n" };
        // Answers open up or close off other options; repeat until settled.
        for _ in 0..=tree.symbols.len() {
            config.resolve(&tree);
            let before = config.clone();
            for symbol in &tree.symbols {
                if symbol.choice.is_none() && symbol.kind == Kind::Bool && config.visible(symbol) {
                    config.values.insert(symbol.name.clone(), value.to_string());
                }
            }
            config.resolve(&tree);
            if config == before {
                break;
            }
        }
    }
    save(root, &finish(tree, config)?)
}

/// `scripts/config`: change options in `.config` from the command line,
/// as Linux's `scripts/config` does.
pub fn setconfig(root: &Path, args: &[String]) -> Result<()> {
    let usage = "usage: scripts/config options command ...\n\
        commands:\n\
        \t--enable|-e option      Enable option\n\
        \t--disable|-d option     Disable option\n\
        \t--set-str option string Set option to \"string\"\n\
        \t--state|-s option       Print state of option (n,y,undef or the string)\n\
        options are written with or without the CONFIG_ prefix";
    if args.is_empty() {
        return Err(usage.to_string());
    }
    let tree = tree(root)?;
    let path = root.join(DOT_CONFIG);
    let mut config = if path.exists() {
        read_raw(&tree, &path)?
    } else {
        Config::default()
    };
    let mut changed = false;
    let mut args = args.iter();
    while let Some(command) = args.next() {
        let mut name = || -> Result<String> {
            let name = args.next().ok_or(usage)?;
            Ok(name.strip_prefix("CONFIG_").unwrap_or(name).to_string())
        };
        match command.as_str() {
            "--enable" | "-e" => {
                config.set(&tree, &name()?, "y")?;
                changed = true;
            }
            "--disable" | "-d" => {
                config.set(&tree, &name()?, "n")?;
                changed = true;
            }
            "--set-str" => {
                let name = name()?;
                let value = args.next().ok_or(usage)?;
                config.set(&tree, &name, value)?;
                changed = true;
            }
            "--state" | "-s" => {
                let name = name()?;
                let mut resolved = config.clone();
                resolved.resolve(&tree);
                match resolved.values.get(&name) {
                    Some(value) => println!("{value}"),
                    None => println!("undef"),
                }
            }
            other => return Err(format!("unknown command `{other}`\n{usage}")),
        }
    }
    if changed {
        let setup = finish(tree, config)?;
        save_to(&setup, &path)?;
    }
    Ok(())
}
