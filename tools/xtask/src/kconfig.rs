// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Reading `Kconfig` files and `.config` files.
//!
//! The kernel's options are declared the way Linux declares them, in
//! `Kconfig` files, in a small subset of the language:
//!
//! ```text
//! mainmenu "Kestrel Configuration"
//! source "init/Kconfig"
//!
//! config SELFTEST
//!     bool "Run the self-test at boot"
//!     default y
//!     depends on ARM64
//!     help
//!       Text, indented further than the keywords.
//! ```
//!
//! The files indent with tabs, as Linux's do. Types are `bool` and
//! `string`. A symbol without a prompt cannot be set by hand; the build
//! tooling sets it (the architecture symbols are set from the board).
//! `depends on` names one bool symbol: when that is off, the symbol is off
//! too.
//!
//! A configuration is written as Linux writes `.config`: `CONFIG_NAME=y`,
//! `# CONFIG_NAME is not set`, `CONFIG_NAME="text"`.
//!
//! This file is used by two programs: `xtask`, and the build script of
//! the kernel image, which includes it by path. It therefore needs nothing
//! but the standard library.

#![allow(dead_code)]

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// The type of a symbol.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Bool,
    String,
}

/// One `config` entry.
#[derive(Clone, Debug)]
pub struct Symbol {
    pub name: String,
    pub kind: Kind,
    /// What the option is called in a menu. `None` for symbols that are
    /// not set by hand.
    pub prompt: Option<String>,
    /// `y` or `n` for a bool, the text for a string.
    pub default: String,
    pub depends_on: Option<String>,
    pub help: String,
    /// The `Kconfig` file that declares it, relative to the source root.
    pub file: String,
}

/// All symbols, in the order the `Kconfig` files declare them, and the
/// files they were read from.
pub struct Tree {
    pub title: String,
    pub symbols: Vec<Symbol>,
    pub files: Vec<PathBuf>,
}

impl Tree {
    /// Read the `Kconfig` at the root of the source tree and every file it
    /// sources.
    pub fn read(root: &Path) -> Result<Tree, String> {
        let mut tree = Tree {
            title: String::from("Configuration"),
            symbols: Vec::new(),
            files: Vec::new(),
        };
        tree.read_file(root, "Kconfig")?;
        Ok(tree)
    }

    pub fn symbol(&self, name: &str) -> Option<&Symbol> {
        self.symbols.iter().find(|symbol| symbol.name == name)
    }

    fn read_file(&mut self, root: &Path, relative: &str) -> Result<(), String> {
        let path = root.join(relative);
        let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        self.files.push(path);
        let at = |number: usize| format!("{relative}:{}", number + 1);
        let mut current: Option<Symbol> = None;
        let mut in_help = false;
        let mut help_indent = 0;
        for (number, line) in text.lines().enumerate() {
            let indent = line.len() - line.trim_start().len();
            let content = line.trim();
            if in_help {
                if content.is_empty() {
                    if let Some(symbol) = &mut current {
                        symbol.help.push('\n');
                    }
                    continue;
                }
                if help_indent == 0 {
                    help_indent = indent;
                }
                if indent >= help_indent && indent > 0 {
                    if let Some(symbol) = &mut current {
                        symbol.help.push_str(content);
                        symbol.help.push('\n');
                    }
                    continue;
                }
                in_help = false;
            }
            if content.is_empty() || content.starts_with('#') {
                continue;
            }
            let (keyword, rest) = content
                .split_once(char::is_whitespace)
                .map(|(keyword, rest)| (keyword, rest.trim()))
                .unwrap_or((content, ""));
            match keyword {
                "mainmenu" => self.title = quoted(rest).ok_or_else(|| at(number))?,
                "source" => {
                    self.finish(current.take());
                    let file = quoted(rest).ok_or_else(|| at(number))?;
                    self.read_file(root, &file)?;
                }
                "config" => {
                    self.finish(current.take());
                    if rest.is_empty()
                        || !rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
                    {
                        return Err(format!("{}: bad symbol name `{rest}`", at(number)));
                    }
                    if self.symbol(rest).is_some() {
                        return Err(format!("{}: `{rest}` is declared twice", at(number)));
                    }
                    current = Some(Symbol {
                        name: rest.to_string(),
                        kind: Kind::Bool,
                        prompt: None,
                        default: String::new(),
                        depends_on: None,
                        help: String::new(),
                        file: relative.to_string(),
                    });
                }
                "bool" | "string" => {
                    let symbol = current.as_mut().ok_or_else(|| at(number))?;
                    symbol.kind = if keyword == "bool" {
                        Kind::Bool
                    } else {
                        Kind::String
                    };
                    if !rest.is_empty() {
                        symbol.prompt = Some(quoted(rest).ok_or_else(|| at(number))?);
                    }
                }
                "default" => {
                    let symbol = current.as_mut().ok_or_else(|| at(number))?;
                    symbol.default = match symbol.kind {
                        Kind::Bool if rest == "y" || rest == "n" => rest.to_string(),
                        Kind::String => quoted(rest).ok_or_else(|| at(number))?,
                        Kind::Bool => return Err(format!("{}: a bool is y or n", at(number))),
                    };
                }
                "depends" => {
                    let symbol = current.as_mut().ok_or_else(|| at(number))?;
                    let name = rest.strip_prefix("on").map(str::trim);
                    symbol.depends_on = Some(name.ok_or_else(|| at(number))?.to_string());
                }
                "help" | "---help---" => {
                    current.as_ref().ok_or_else(|| at(number))?;
                    in_help = true;
                    help_indent = 0;
                }
                other => return Err(format!("{}: unknown keyword `{other}`", at(number))),
            }
        }
        self.finish(current.take());
        // Dependencies must name bools that exist; checked once all files
        // are in, by `check`.
        Ok(())
    }

    fn finish(&mut self, symbol: Option<Symbol>) {
        if let Some(mut symbol) = symbol {
            if symbol.kind == Kind::Bool && symbol.default.is_empty() {
                symbol.default = String::from("n");
            }
            symbol.help = symbol.help.trim_end().to_string();
            self.symbols.push(symbol);
        }
    }

    /// Check what can only be checked with every file read.
    pub fn check(&self) -> Result<(), String> {
        for symbol in &self.symbols {
            if let Some(dependency) = &symbol.depends_on {
                match self.symbol(dependency) {
                    Some(target) if target.kind == Kind::Bool => {}
                    _ => {
                        return Err(format!(
                            "{}: `{}` depends on `{dependency}`, which is not a bool symbol",
                            symbol.file, symbol.name
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

/// The text between the quotes of `"..."`, with `\"` and `\\` undone.
fn quoted(text: &str) -> Option<String> {
    let inner = text.strip_prefix('"')?.strip_suffix('"')?;
    let mut value = String::new();
    let mut characters = inner.chars();
    while let Some(character) = characters.next() {
        if character == '\\' {
            value.push(characters.next()?);
        } else {
            value.push(character);
        }
    }
    Some(value)
}

fn quote(text: &str) -> String {
    format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""))
}

/// Values of symbols, by name, without the `CONFIG_` prefix.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Config {
    pub values: BTreeMap<String, String>,
}

impl Config {
    /// Read a `.config` or a defconfig. Lines for symbols the tree does
    /// not know are reported in the warnings and left out.
    pub fn parse(text: &str, tree: &Tree) -> Result<(Config, Vec<String>), String> {
        let mut config = Config::default();
        let mut warnings = Vec::new();
        for (number, line) in text.lines().enumerate() {
            let line = line.trim();
            let (name, value) = if let Some(rest) = line.strip_prefix("# CONFIG_") {
                match rest.strip_suffix(" is not set") {
                    Some(name) => (name, String::from("n")),
                    None => continue,
                }
            } else if line.is_empty() || line.starts_with('#') {
                continue;
            } else if let Some((name, value)) = line
                .strip_prefix("CONFIG_")
                .and_then(|rest| rest.split_once('='))
            {
                (name, value.to_string())
            } else {
                return Err(format!(
                    "line {}: not a configuration line: {line}",
                    number + 1
                ));
            };
            let Some(symbol) = tree.symbol(name) else {
                warnings.push(format!(
                    "line {}: unknown symbol CONFIG_{name}, ignored",
                    number + 1
                ));
                continue;
            };
            let value = match symbol.kind {
                Kind::Bool if value == "y" || value == "n" => value,
                Kind::Bool => {
                    return Err(format!("line {}: CONFIG_{name} is y or n", number + 1));
                }
                Kind::String => quoted(&value)
                    .ok_or_else(|| format!("line {}: CONFIG_{name} needs quotes", number + 1))?,
            };
            config.values.insert(name.to_string(), value);
        }
        Ok((config, warnings))
    }

    pub fn get(&self, name: &str) -> &str {
        self.values.get(name).map_or("", String::as_str)
    }

    pub fn enabled(&self, name: &str) -> bool {
        self.get(name) == "y"
    }

    /// Set `name` to `value` (`y`/`n` for a bool), after checking both.
    pub fn set(&mut self, tree: &Tree, name: &str, value: &str) -> Result<(), String> {
        let name = name.strip_prefix("CONFIG_").unwrap_or(name);
        let symbol = tree
            .symbol(name)
            .ok_or_else(|| format!("there is no option CONFIG_{name}"))?;
        if symbol.kind == Kind::Bool && value != "y" && value != "n" {
            return Err(format!("CONFIG_{name} is a bool: y or n"));
        }
        self.values.insert(name.to_string(), value.to_string());
        Ok(())
    }

    /// Fill in defaults, and turn off what depends on something that is
    /// off. After this every symbol has a value.
    pub fn resolve(&mut self, tree: &Tree) {
        for symbol in &tree.symbols {
            self.values
                .entry(symbol.name.clone())
                .or_insert_with(|| symbol.default.clone());
        }
        // Dependencies may chain; a few passes settle them.
        for _ in 0..tree.symbols.len() {
            let mut changed = false;
            for symbol in &tree.symbols {
                let Some(dependency) = &symbol.depends_on else {
                    continue;
                };
                if !self.enabled(dependency)
                    && symbol.kind == Kind::Bool
                    && self.enabled(&symbol.name)
                {
                    self.values.insert(symbol.name.clone(), String::from("n"));
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
    }

    /// The whole configuration, as `.config` holds it.
    pub fn render(&self, tree: &Tree, version: &str) -> String {
        let mut text = format!(
            "#\n# Automatically generated file; DO NOT EDIT.\n# {} {version}\n#\n",
            tree.title
        );
        for symbol in &tree.symbols {
            text.push_str(&self.line(symbol));
        }
        text
    }

    /// Only what differs from the defaults: what a defconfig holds.
    pub fn minimal(&self, tree: &Tree) -> String {
        let mut text = String::new();
        for symbol in &tree.symbols {
            if self.get(&symbol.name) != symbol.default && symbol.prompt.is_some()
                || symbol.name == "BOARD"
            {
                text.push_str(&self.line(symbol));
            }
        }
        text
    }

    fn line(&self, symbol: &Symbol) -> String {
        let value = self.get(&symbol.name);
        match symbol.kind {
            Kind::Bool if value == "y" => format!("CONFIG_{}=y\n", symbol.name),
            Kind::Bool => format!("# CONFIG_{} is not set\n", symbol.name),
            Kind::String => format!("CONFIG_{}={}\n", symbol.name, quote(value)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tree() -> Tree {
        // Tests run in parallel: each gets a directory of its own.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let unique = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("kconfig-test-{}-{unique}", std::process::id()));
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(
            dir.join("Kconfig"),
            "mainmenu \"Test Configuration\"\n\nsource \"sub/Kconfig\"\n\nconfig NAME\n\tstring \"A name\"\n\tdefault \"x \\\"y\\\"\"\n",
        )
        .unwrap();
        fs::write(
            dir.join("sub/Kconfig"),
            "config ARCH_A\n\tbool\n\nconfig FEATURE\n\tbool \"A feature\"\n\tdefault y\n\tdepends on ARCH_A\n\thelp\n\t  Line one.\n\n\t  Line two.\n\nconfig OTHER\n\tbool \"Other\"\n",
        )
        .unwrap();
        let tree = Tree::read(&dir).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        tree
    }

    #[test]
    fn reads_symbols_in_order() {
        let tree = tree();
        tree.check().unwrap();
        assert_eq!(tree.title, "Test Configuration");
        let names: Vec<&str> = tree.symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["ARCH_A", "FEATURE", "OTHER", "NAME"]);
        let feature = tree.symbol("FEATURE").unwrap();
        assert_eq!(feature.default, "y");
        assert_eq!(feature.depends_on.as_deref(), Some("ARCH_A"));
        assert_eq!(feature.help, "Line one.\n\nLine two.");
        assert_eq!(tree.symbol("OTHER").unwrap().default, "n");
        assert!(tree.symbol("ARCH_A").unwrap().prompt.is_none());
        assert_eq!(tree.symbol("NAME").unwrap().default, "x \"y\"");
    }

    #[test]
    fn configs_round_trip() {
        let tree = tree();
        let (mut config, warnings) = Config::parse(
            "CONFIG_ARCH_A=y\n# CONFIG_FEATURE is not set\nCONFIG_GONE=y\n",
            &tree,
        )
        .unwrap();
        assert_eq!(warnings.len(), 1);
        config.resolve(&tree);
        assert!(!config.enabled("FEATURE") && config.get("NAME") == "x \"y\"");
        let text = config.render(&tree, "1");
        assert!(text.contains("# CONFIG_FEATURE is not set\n"));
        assert!(text.contains("CONFIG_NAME=\"x \\\"y\\\"\"\n"));
        let (again, _) = Config::parse(&text, &tree).unwrap();
        assert_eq!(again, config);
        assert_eq!(config.minimal(&tree), "# CONFIG_FEATURE is not set\n");
    }

    #[test]
    fn dependencies_switch_off() {
        let tree = tree();
        let (mut config, _) = Config::parse("CONFIG_FEATURE=y\n", &tree).unwrap();
        config.resolve(&tree);
        assert!(!config.enabled("FEATURE"));
        assert!(config.set(&tree, "OTHER", "maybe").is_err());
        assert!(config.set(&tree, "MISSING", "y").is_err());
        config.set(&tree, "CONFIG_OTHER", "y").unwrap();
        assert!(config.enabled("OTHER"));
        assert!(Config::parse("CONFIG_NAME=unquoted\n", &tree).is_err());
    }
}
