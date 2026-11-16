// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Reading `Kconfig` files and `.config` files.
//!
//! The kernel's options are declared the way Linux declares them, in
//! `Kconfig` files, in a subset of Linux's language (described in full in
//! `Documentation/kbuild/kconfig-language.md`):
//!
//! ```text
//! mainmenu "Kestrel/$(ARCH) $(KERNELVERSION) Kernel Configuration"
//! source "init/Kconfig"
//!
//! menu "Kernel hacking"
//!
//! config SELFTEST
//!     bool "Run the self-test at boot"
//!     default y
//!     depends on DEBUG_KERNEL && !ARM64
//!     select SOMETHING_ELSE
//!     help
//!       Text, indented further than the keywords.
//!
//! choice
//!     prompt "Board"
//!     default BOARD_Q35
//! config BOARD_Q35
//!     bool "QEMU q35 PC"
//! endchoice
//!
//! endmenu
//! ```
//!
//! Types are `bool` and `string`. Expressions are symbols combined with
//! `!`, `&&` and `||` (no parentheses). The rules are Linux's:
//!
//! - A symbol whose dependencies are not met is off (or empty).
//! - A symbol without a prompt cannot be set by hand: it takes the first
//!   default whose condition holds, or is set by a `select`.
//! - `select` forces the selected bool on, whatever its dependencies.
//! - Exactly one member of a choice is on: the one the configuration names,
//!   else the choice's default, else the first visible member.
//!
//! A configuration is written as Linux writes `.config`.
//!
//! This file is used by two programs: `xtask`, and the build script of the
//! kernel image, which includes it by path. It therefore needs nothing but
//! the standard library.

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

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Bool => "bool",
            Kind::String => "string",
        }
    }
}

/// A condition: symbols combined with `!`, `&&` and `||`.
#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Symbol(String),
    Not(Box<Expr>),
    And(Box<Expr>, Box<Expr>),
    Or(Box<Expr>, Box<Expr>),
}

impl Expr {
    fn parse(text: &str) -> Option<Expr> {
        if text.contains('(') || text.contains(')') {
            return None;
        }
        let mut alternatives = text.split("||").map(|part| {
            let mut terms = part.split("&&").map(|term| {
                let term = term.trim();
                match term.strip_prefix('!') {
                    Some(name) => Some(Expr::Not(Box::new(Expr::name(name.trim())?))),
                    None => Expr::name(term),
                }
            });
            let first = terms.next()??;
            terms.try_fold(first, |left, right| {
                Some(Expr::And(Box::new(left), Box::new(right?)))
            })
        });
        let first = alternatives.next()??;
        alternatives.try_fold(first, |left, right| {
            Some(Expr::Or(Box::new(left), Box::new(right?)))
        })
    }

    fn name(text: &str) -> Option<Expr> {
        let valid = !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
        valid.then(|| Expr::Symbol(text.to_string()))
    }

    pub fn eval(&self, values: &BTreeMap<String, String>) -> bool {
        match self {
            Expr::Symbol(name) => values.get(name).is_some_and(|value| value == "y"),
            Expr::Not(inner) => !inner.eval(values),
            Expr::And(left, right) => left.eval(values) && right.eval(values),
            Expr::Or(left, right) => left.eval(values) || right.eval(values),
        }
    }

    /// The expression as written, with the value of every symbol, the way
    /// Linux's help screens show dependencies: `ARM64 [=y] && !X86 [=n]`.
    pub fn describe(&self, values: &BTreeMap<String, String>) -> String {
        match self {
            Expr::Symbol(name) => {
                let value = values.get(name).map_or("n", String::as_str);
                format!("{name} [={value}]")
            }
            Expr::Not(inner) => format!("!{}", inner.describe(values)),
            Expr::And(left, right) => {
                format!("{} && {}", left.describe(values), right.describe(values))
            }
            Expr::Or(left, right) => {
                format!("{} || {}", left.describe(values), right.describe(values))
            }
        }
    }

    fn symbols(&self, into: &mut Vec<String>) {
        match self {
            Expr::Symbol(name) => into.push(name.clone()),
            Expr::Not(inner) => inner.symbols(into),
            Expr::And(left, right) | Expr::Or(left, right) => {
                left.symbols(into);
                right.symbols(into);
            }
        }
    }
}

/// One `config` entry.
#[derive(Clone, Debug)]
pub struct Symbol {
    pub name: String,
    pub kind: Kind,
    /// What the option is called in a menu. `None` for symbols that are
    /// not set by hand.
    pub prompt: Option<String>,
    /// Values and the conditions under which they apply, first match wins.
    pub defaults: Vec<(String, Option<Expr>)>,
    /// Its own dependencies and those of the menus and choice around it.
    pub depends: Vec<Expr>,
    pub selects: Vec<(String, Option<Expr>)>,
    /// The choice it is a member of.
    pub choice: Option<usize>,
    pub help: String,
    /// Where it is declared, relative to the source root, and the line.
    pub file: String,
    pub line: usize,
    /// The menus it is in, outermost first.
    pub location: Vec<String>,
}

/// A `choice`: a group of bools of which exactly one is on.
#[derive(Clone, Debug)]
pub struct Choice {
    pub prompt: String,
    pub default: Option<String>,
    pub members: Vec<usize>,
    pub depends: Vec<Expr>,
    pub help: String,
    pub file: String,
    pub line: usize,
    pub location: Vec<String>,
}

/// What a menu shows, in order.
#[derive(Clone, Debug)]
pub enum Entry {
    Symbol(usize),
    Choice(usize),
    Menu(Menu),
    Comment(String, Vec<Expr>),
}

#[derive(Clone, Debug, Default)]
pub struct Menu {
    pub title: String,
    pub entries: Vec<Entry>,
    pub depends: Vec<Expr>,
}

/// Everything the `Kconfig` files declare.
pub struct Tree {
    title: String,
    pub symbols: Vec<Symbol>,
    pub choices: Vec<Choice>,
    pub root: Menu,
    pub files: Vec<PathBuf>,
}

/// What the parser is in the middle of.
enum Current {
    None,
    Symbol(usize),
    Choice(usize),
    /// The header of the innermost open menu: `depends on` applies to it.
    Menu,
    Comment,
}

struct Parser {
    tree: Tree,
    /// Open menus, innermost last. The root menu is the first.
    menus: Vec<Menu>,
    choice: Option<usize>,
    current: Current,
}

impl Parser {
    fn inherited(&self) -> Vec<Expr> {
        let mut depends: Vec<Expr> = self
            .menus
            .iter()
            .flat_map(|menu| menu.depends.clone())
            .collect();
        if let Some(choice) = self.choice {
            depends.extend(self.tree.choices[choice].depends.clone());
        }
        depends
    }

    fn location(&self) -> Vec<String> {
        self.menus
            .iter()
            .skip(1)
            .map(|menu| menu.title.clone())
            .collect()
    }

    fn push(&mut self, entry: Entry) {
        self.menus
            .last_mut()
            .expect("the root menu is always open")
            .entries
            .push(entry);
    }
}

impl Tree {
    /// Read the `Kconfig` at the root of the source tree and every file it
    /// sources.
    pub fn read(root: &Path) -> Result<Tree, String> {
        let mut parser = Parser {
            tree: Tree {
                title: String::from("Configuration"),
                symbols: Vec::new(),
                choices: Vec::new(),
                root: Menu::default(),
                files: Vec::new(),
            },
            menus: vec![Menu::default()],
            choice: None,
            current: Current::None,
        };
        read_file(&mut parser, root, "Kconfig")?;
        if parser.menus.len() != 1 {
            return Err(String::from("Kconfig: a `menu` has no `endmenu`"));
        }
        if parser.choice.is_some() {
            return Err(String::from("Kconfig: a `choice` has no `endchoice`"));
        }
        let mut tree = parser.tree;
        tree.root = parser.menus.pop().expect("checked");
        tree.check()?;
        Ok(tree)
    }

    pub fn symbol(&self, name: &str) -> Option<&Symbol> {
        self.symbols.iter().find(|symbol| symbol.name == name)
    }

    fn index(&self, name: &str) -> Option<usize> {
        self.symbols.iter().position(|symbol| symbol.name == name)
    }

    /// The title of the configuration, with `$(ARCH)` and
    /// `$(KERNELVERSION)` filled in.
    pub fn title(&self, arch: &str, version: &str) -> String {
        self.title
            .replace("$(ARCH)", arch)
            .replace("$(SRCARCH)", arch)
            .replace("$(KERNELVERSION)", version)
    }

    /// The symbols that select `name`.
    pub fn selected_by(&self, name: &str) -> Vec<&Symbol> {
        self.symbols
            .iter()
            .filter(|symbol| symbol.selects.iter().any(|(target, _)| target == name))
            .collect()
    }

    /// Check what can only be checked with every file read.
    fn check(&self) -> Result<(), String> {
        let at = |file: &str, line: usize| format!("{file}:{line}");
        for symbol in &self.symbols {
            let mut names = Vec::new();
            for expr in &symbol.depends {
                expr.symbols(&mut names);
            }
            for (_, condition) in symbol.defaults.iter().chain(&symbol.selects) {
                if let Some(condition) = condition {
                    condition.symbols(&mut names);
                }
            }
            for name in names {
                if !self
                    .symbol(&name)
                    .is_some_and(|target| target.kind == Kind::Bool)
                {
                    return Err(format!(
                        "{}: `{}` refers to `{name}`, which is not a bool symbol",
                        at(&symbol.file, symbol.line),
                        symbol.name
                    ));
                }
            }
            for (target, _) in &symbol.selects {
                if symbol.kind != Kind::Bool
                    || !self
                        .symbol(target)
                        .is_some_and(|target| target.kind == Kind::Bool)
                {
                    return Err(format!(
                        "{}: `{}` may only select bools, from a bool",
                        at(&symbol.file, symbol.line),
                        symbol.name
                    ));
                }
            }
        }
        for choice in &self.choices {
            if choice.members.is_empty() {
                return Err(format!(
                    "{}: an empty choice",
                    at(&choice.file, choice.line)
                ));
            }
            if let Some(default) = &choice.default
                && !choice
                    .members
                    .iter()
                    .any(|&member| self.symbols[member].name == *default)
            {
                return Err(format!(
                    "{}: the default `{default}` is not a member of the choice",
                    at(&choice.file, choice.line)
                ));
            }
        }
        Ok(())
    }
}

fn read_file(parser: &mut Parser, root: &Path, relative: &str) -> Result<(), String> {
    let path = root.join(relative);
    let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    parser.tree.files.push(path);
    let at = |number: usize, what: &str| format!("{relative}:{}: {what}", number + 1);
    let mut in_help = false;
    let mut help_indent = 0;
    for (number, line) in text.lines().enumerate() {
        let indent = line.len() - line.trim_start().len();
        let content = line.trim();
        if in_help {
            if content.is_empty() {
                append_help(parser, "\n");
                continue;
            }
            if help_indent == 0 {
                help_indent = indent;
            }
            if indent >= help_indent && indent > 0 {
                append_help(parser, &format!("{content}\n"));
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
        let string =
            |text: &str| quoted(text).ok_or_else(|| at(number, "expected a quoted string"));
        let condition = |text: &str| -> Result<(String, Option<Expr>), String> {
            match text.split_once(" if ") {
                Some((value, expr)) => Ok((
                    value.trim().to_string(),
                    Some(Expr::parse(expr).ok_or_else(|| at(number, "bad expression"))?),
                )),
                None => Ok((text.trim().to_string(), None)),
            }
        };
        match keyword {
            "mainmenu" => parser.tree.title = string(rest)?,
            "source" => {
                parser.current = Current::None;
                read_file(parser, root, &string(rest)?)?;
            }
            "menu" => {
                let title = string(rest)?;
                parser.menus.push(Menu {
                    title,
                    entries: Vec::new(),
                    depends: Vec::new(),
                });
                parser.current = Current::Menu;
            }
            "endmenu" => {
                if parser.menus.len() < 2 {
                    return Err(at(number, "`endmenu` without `menu`"));
                }
                let menu = parser.menus.pop().expect("checked");
                parser.push(Entry::Menu(menu));
                parser.current = Current::None;
            }
            "choice" => {
                if parser.choice.is_some() {
                    return Err(at(number, "choices do not nest"));
                }
                let choice = Choice {
                    prompt: String::new(),
                    default: None,
                    members: Vec::new(),
                    depends: Vec::new(),
                    help: String::new(),
                    file: relative.to_string(),
                    line: number + 1,
                    location: parser.location(),
                };
                parser.tree.choices.push(choice);
                let index = parser.tree.choices.len() - 1;
                parser.choice = Some(index);
                parser.push(Entry::Choice(index));
                parser.current = Current::Choice(index);
            }
            "endchoice" => {
                if parser.choice.take().is_none() {
                    return Err(at(number, "`endchoice` without `choice`"));
                }
                parser.current = Current::None;
            }
            "comment" => {
                let text = string(rest)?;
                let depends = parser.inherited();
                parser.push(Entry::Comment(text, depends));
                parser.current = Current::Comment;
            }
            "config" | "menuconfig" => {
                let valid =
                    !rest.is_empty() && rest.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
                if !valid {
                    return Err(at(number, &format!("bad symbol name `{rest}`")));
                }
                if parser.tree.index(rest).is_some() {
                    return Err(at(number, &format!("`{rest}` is declared twice")));
                }
                let symbol = Symbol {
                    name: rest.to_string(),
                    kind: Kind::Bool,
                    prompt: None,
                    defaults: Vec::new(),
                    depends: parser.inherited(),
                    selects: Vec::new(),
                    choice: parser.choice,
                    help: String::new(),
                    file: relative.to_string(),
                    line: number + 1,
                    location: parser.location(),
                };
                parser.tree.symbols.push(symbol);
                let index = parser.tree.symbols.len() - 1;
                match parser.choice {
                    Some(choice) => parser.tree.choices[choice].members.push(index),
                    None => parser.push(Entry::Symbol(index)),
                }
                parser.current = Current::Symbol(index);
            }
            "bool" | "string" | "prompt" => {
                let prompt = if rest.is_empty() {
                    None
                } else {
                    Some(string(rest)?)
                };
                match parser.current {
                    Current::Symbol(index) => {
                        let symbol = &mut parser.tree.symbols[index];
                        match keyword {
                            "bool" => symbol.kind = Kind::Bool,
                            "string" => symbol.kind = Kind::String,
                            _ => {}
                        }
                        if prompt.is_some() {
                            symbol.prompt = prompt;
                        }
                    }
                    Current::Choice(index) if keyword != "string" => {
                        if let Some(prompt) = prompt {
                            parser.tree.choices[index].prompt = prompt;
                        }
                    }
                    _ => return Err(at(number, &format!("`{keyword}` outside a config"))),
                }
            }
            "default" => match parser.current {
                Current::Symbol(index) => {
                    let (value, condition) = condition(rest)?;
                    let symbol = &mut parser.tree.symbols[index];
                    let value = match symbol.kind {
                        Kind::Bool if value == "y" || value == "n" => value,
                        Kind::Bool => return Err(at(number, "a bool's default is y or n")),
                        Kind::String => string(&value)?,
                    };
                    symbol.defaults.push((value, condition));
                }
                Current::Choice(index) => {
                    parser.tree.choices[index].default = Some(rest.to_string())
                }
                _ => return Err(at(number, "`default` outside a config")),
            },
            "depends" => {
                let text = rest
                    .strip_prefix("on")
                    .ok_or_else(|| at(number, "expected `depends on`"))?;
                let expr = Expr::parse(text).ok_or_else(|| at(number, "bad expression"))?;
                match parser.current {
                    Current::Symbol(index) => parser.tree.symbols[index].depends.push(expr),
                    Current::Choice(index) => parser.tree.choices[index].depends.push(expr),
                    Current::Menu => parser
                        .menus
                        .last_mut()
                        .expect("a menu is open")
                        .depends
                        .push(expr),
                    _ => return Err(at(number, "`depends on` outside a config, menu or choice")),
                }
            }
            "select" => {
                let Current::Symbol(index) = parser.current else {
                    return Err(at(number, "`select` outside a config"));
                };
                let selection = condition(rest)?;
                parser.tree.symbols[index].selects.push(selection);
            }
            "help" | "---help---" => {
                if !matches!(parser.current, Current::Symbol(_) | Current::Choice(_)) {
                    return Err(at(number, "`help` outside a config or choice"));
                }
                in_help = true;
                help_indent = 0;
            }
            other => return Err(at(number, &format!("unknown keyword `{other}`"))),
        }
    }
    // Help text is trimmed once its block is over; do it for all here.
    for symbol in &mut parser.tree.symbols {
        symbol.help = symbol.help.trim_end().to_string();
    }
    for choice in &mut parser.tree.choices {
        choice.help = choice.help.trim_end().to_string();
    }
    parser.current = Current::None;
    Ok(())
}

fn append_help(parser: &mut Parser, text: &str) {
    match parser.current {
        Current::Symbol(index) => parser.tree.symbols[index].help.push_str(text),
        Current::Choice(index) => parser.tree.choices[index].help.push_str(text),
        _ => {}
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

    /// Set `name` to `value` (`y`/`n` for a bool), after checking both. A
    /// member of a choice set to `y` becomes the choice's selection.
    pub fn set(&mut self, tree: &Tree, name: &str, value: &str) -> Result<(), String> {
        let name = name.strip_prefix("CONFIG_").unwrap_or(name);
        let symbol = tree
            .symbol(name)
            .ok_or_else(|| format!("there is no option CONFIG_{name}"))?;
        if symbol.kind == Kind::Bool && value != "y" && value != "n" {
            return Err(format!("CONFIG_{name} is a bool: y or n"));
        }
        if let (Some(choice), "y") = (symbol.choice, value) {
            for &member in &tree.choices[choice].members {
                self.values
                    .insert(tree.symbols[member].name.clone(), String::from("n"));
            }
        }
        self.values.insert(name.to_string(), value.to_string());
        Ok(())
    }

    /// Whether the dependencies of `symbol` are met.
    pub fn depends_met(&self, symbol: &Symbol) -> bool {
        symbol.depends.iter().all(|expr| expr.eval(&self.values))
    }

    /// Whether the user can change `symbol` in this configuration.
    pub fn visible(&self, symbol: &Symbol) -> bool {
        symbol.prompt.is_some() && self.depends_met(symbol)
    }

    pub fn choice_visible(&self, choice: &Choice) -> bool {
        choice.depends.iter().all(|expr| expr.eval(&self.values))
    }

    /// The member of `choice` that is on.
    pub fn choice_selection<'t>(&self, tree: &'t Tree, choice: &Choice) -> Option<&'t Symbol> {
        choice
            .members
            .iter()
            .map(|&member| &tree.symbols[member])
            .find(|member| self.enabled(&member.name))
    }

    /// The value `symbol` would have if nobody had set it.
    pub fn default_of(&self, symbol: &Symbol) -> String {
        symbol
            .defaults
            .iter()
            .find(|(_, condition)| {
                condition
                    .as_ref()
                    .is_none_or(|expr| expr.eval(&self.values))
            })
            .map(|(value, _)| value.clone())
            .unwrap_or_else(|| match symbol.kind {
                Kind::Bool => String::from("n"),
                Kind::String => String::new(),
            })
    }

    /// Work out the value of every symbol from what was set, the defaults,
    /// the dependencies, the choices and the selects. After this every
    /// symbol has a value.
    pub fn resolve(&mut self, tree: &Tree) {
        let set = self.values.clone();
        let mut current = Config::default();
        for _ in 0..=tree.symbols.len() + 1 {
            let mut next = Config::default();
            for symbol in tree.symbols.iter().filter(|symbol| symbol.choice.is_none()) {
                let value = if !current.depends_met(symbol) {
                    match symbol.kind {
                        Kind::Bool => String::from("n"),
                        Kind::String => String::new(),
                    }
                } else if let (Some(_), Some(value)) = (&symbol.prompt, set.get(&symbol.name)) {
                    value.clone()
                } else {
                    current.default_of(symbol)
                };
                next.values.insert(symbol.name.clone(), value);
            }
            for choice in &tree.choices {
                let shown = current.choice_visible(choice);
                let members: Vec<&Symbol> = choice
                    .members
                    .iter()
                    .map(|&member| &tree.symbols[member])
                    .filter(|member| current.depends_met(member))
                    .collect();
                let selected = members
                    .iter()
                    .find(|member| set.get(&member.name).is_some_and(|value| value == "y"))
                    .or_else(|| {
                        members
                            .iter()
                            .find(|member| choice.default.as_deref() == Some(member.name.as_str()))
                    })
                    .or_else(|| members.first())
                    .map(|member| member.name.clone());
                for &member in &choice.members {
                    let name = &tree.symbols[member].name;
                    let on = shown && selected.as_deref() == Some(name.as_str());
                    next.values
                        .insert(name.clone(), String::from(if on { "y" } else { "n" }));
                }
            }
            for symbol in &tree.symbols {
                if !next.enabled(&symbol.name) {
                    continue;
                }
                for (target, condition) in &symbol.selects {
                    if condition
                        .as_ref()
                        .is_none_or(|expr| expr.eval(&current.values))
                    {
                        next.values.insert(target.clone(), String::from("y"));
                    }
                }
            }
            if next == current {
                break;
            }
            current = next;
        }
        *self = current;
    }

    /// The whole configuration, as Linux writes `.config`: menu titles as
    /// comments, every symbol whose dependencies are met.
    pub fn render(&self, tree: &Tree, arch: &str, version: &str) -> String {
        let mut text = format!(
            "#\n# Automatically generated file; DO NOT EDIT.\n# {}\n#\n",
            tree.title(arch, version)
        );
        self.render_menu(tree, &tree.root, &mut text);
        text
    }

    fn render_menu(&self, tree: &Tree, menu: &Menu, text: &mut String) {
        for entry in &menu.entries {
            match entry {
                Entry::Symbol(index) => self.render_symbol(&tree.symbols[*index], text),
                Entry::Choice(index) => {
                    for &member in &tree.choices[*index].members {
                        self.render_symbol(&tree.symbols[member], text);
                    }
                }
                Entry::Menu(inner) => {
                    if inner.depends.iter().all(|expr| expr.eval(&self.values)) {
                        text.push_str(&format!("\n#\n# {}\n#\n", inner.title));
                        self.render_menu(tree, inner, text);
                        text.push_str(&format!("# end of {}\n", inner.title));
                    }
                }
                Entry::Comment(..) => {}
            }
        }
    }

    fn render_symbol(&self, symbol: &Symbol, text: &mut String) {
        if !self.depends_met(symbol) {
            return;
        }
        text.push_str(&self.line(symbol));
    }

    /// Only what differs from what the defaults would give: what a
    /// defconfig holds.
    pub fn minimal(&self, tree: &Tree) -> String {
        let mut text = String::new();
        for symbol in &tree.symbols {
            if symbol.choice.is_some() || !self.visible(symbol) {
                continue;
            }
            if self.get(&symbol.name) != self.default_of(symbol) {
                text.push_str(&self.line(symbol));
            }
        }
        for choice in &tree.choices {
            if let Some(selected) = self.choice_selection(tree, choice)
                && choice.default.as_deref() != Some(selected.name.as_str())
            {
                text.push_str(&self.line(selected));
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
            "mainmenu \"Test/$(ARCH) $(KERNELVERSION)\"\n\nsource \"sub/Kconfig\"\n\n\
             menu \"General\"\n\nconfig NAME\n\tstring \"A name\"\n\tdefault \"x \\\"y\\\"\"\n\n\
             config LABEL\n\tstring\n\tdefault \"a\" if BOARD_A\n\tdefault \"b\"\n\nendmenu\n",
        )
        .unwrap();
        fs::write(
            dir.join("sub/Kconfig"),
            "config ARCH_A\n\tbool\n\nchoice\n\tprompt \"Board\"\n\tdefault BOARD_B\n\n\
             config BOARD_A\n\tbool \"Board A\"\n\tselect ARCH_A\n\n\
             config BOARD_B\n\tbool \"Board B\"\n\nendchoice\n\n\
             config FEATURE\n\tbool \"A feature\"\n\tdefault y\n\tdepends on ARCH_A && !OTHER\n\thelp\n\t  Line one.\n\n\t  Line two.\n\n\
             config OTHER\n\tbool \"Other\"\n",
        )
        .unwrap();
        let tree = Tree::read(&dir).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        tree
    }

    fn resolved(text: &str, tree: &Tree) -> Config {
        let (mut config, _) = Config::parse(text, tree).unwrap();
        config.resolve(tree);
        config
    }

    #[test]
    fn reads_menus_choices_and_symbols() {
        let tree = tree();
        assert_eq!(tree.title("arm64", "1.0"), "Test/arm64 1.0");
        let names: Vec<&str> = tree.symbols.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "ARCH_A", "BOARD_A", "BOARD_B", "FEATURE", "OTHER", "NAME", "LABEL"
            ]
        );
        let feature = tree.symbol("FEATURE").unwrap();
        assert_eq!(feature.help, "Line one.\n\nLine two.");
        assert_eq!(feature.depends.len(), 1);
        assert_eq!(tree.symbol("NAME").unwrap().location, ["General"]);
        assert_eq!(tree.choices[0].prompt, "Board");
        assert_eq!(tree.choices[0].members.len(), 2);
        assert_eq!(tree.selected_by("ARCH_A")[0].name, "BOARD_A");
        assert!(
            matches!(tree.root.entries.last(), Some(Entry::Menu(menu)) if menu.title == "General")
        );
    }

    #[test]
    fn choices_selects_and_conditional_defaults() {
        let tree = tree();
        // The choice's default: B. Nothing selects ARCH_A, so FEATURE is
        // off however it defaults, and LABEL takes its second default.
        let config = resolved("", &tree);
        assert!(config.enabled("BOARD_B") && !config.enabled("BOARD_A"));
        assert!(!config.enabled("ARCH_A") && !config.enabled("FEATURE"));
        assert_eq!(config.get("LABEL"), "b");
        // Choosing A selects ARCH_A, which lets FEATURE take its default.
        let config = resolved("CONFIG_BOARD_A=y\n", &tree);
        assert!(
            config.enabled("ARCH_A") && config.enabled("FEATURE") && !config.enabled("BOARD_B")
        );
        assert_eq!(config.get("LABEL"), "a");
        // A hidden symbol ignores what a file says about it.
        let config = resolved(
            "CONFIG_BOARD_A=y\n# CONFIG_ARCH_A is not set\nCONFIG_LABEL=\"z\"\n",
            &tree,
        );
        assert!(config.enabled("ARCH_A") && config.get("LABEL") == "a");
        // `!OTHER` turns FEATURE off.
        let config = resolved("CONFIG_BOARD_A=y\nCONFIG_OTHER=y\n", &tree);
        assert!(!config.enabled("FEATURE"));
    }

    #[test]
    fn configs_round_trip_and_minimise() {
        let tree = tree();
        let (config, warnings) = Config::parse("CONFIG_BOARD_A=y\nCONFIG_GONE=y\n", &tree).unwrap();
        assert_eq!(warnings.len(), 1);
        let mut config = config;
        config.resolve(&tree);
        let text = config.render(&tree, "arm64", "1.0");
        assert!(text.contains("# Test/arm64 1.0\n"));
        assert!(text.contains("\n#\n# General\n#\n") && text.contains("# end of General\n"));
        assert!(text.contains("# CONFIG_OTHER is not set\n"));
        assert!(text.contains("CONFIG_NAME=\"x \\\"y\\\"\"\n"));
        let again = resolved(&text, &tree);
        assert_eq!(again, config);
        assert_eq!(config.minimal(&tree), "CONFIG_BOARD_A=y\n");
        let mut changed = config.clone();
        changed.set(&tree, "OTHER", "y").unwrap();
        changed.resolve(&tree);
        assert_eq!(changed.minimal(&tree), "CONFIG_OTHER=y\nCONFIG_BOARD_A=y\n");
    }

    #[test]
    fn setting_checks_and_switches_choices() {
        let tree = tree();
        let mut config = resolved("", &tree);
        assert!(config.set(&tree, "OTHER", "maybe").is_err());
        assert!(config.set(&tree, "MISSING", "y").is_err());
        config.set(&tree, "CONFIG_BOARD_A", "y").unwrap();
        config.resolve(&tree);
        assert!(config.enabled("BOARD_A") && !config.enabled("BOARD_B"));
        assert!(Config::parse("CONFIG_NAME=unquoted\n", &tree).is_err());
        assert!(Expr::parse("A && (B)").is_none() && Expr::parse("A &&").is_none());
        let expr = Expr::parse("A && !B || C").unwrap();
        let values: BTreeMap<String, String> = [("A", "y"), ("B", "y"), ("C", "n")]
            .map(|(k, v)| (k.into(), v.into()))
            .into();
        assert!(!expr.eval(&values));
        assert_eq!(expr.describe(&values), "A [=y] && !B [=y] || C [=n]");
    }
}
