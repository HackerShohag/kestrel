// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! `menuconfig`: the full-screen configuration program, made to look and
//! work like Linux's (`scripts/kconfig/mconf` with its `lxdialog` screens).
//!
//! It needs nothing but a terminal that understands ANSI escape codes:
//! `stty` switches the terminal to raw input, the screen is drawn with
//! escape codes, and both are put back on the way out, panics included.
//! The keys are described in `Documentation/kbuild/kconfig.md`.

use std::io::{self, IsTerminal, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use crate::Result;
use crate::config::{self, Setup};
use crate::kconfig::{Config, Entry, Kind, Menu};

// The colours of lxdialog's classic theme.
const SCREEN: &str = "\x1b[0;37;44m";
const BACKTITLE: &str = "\x1b[1;36;44m";
const DIALOG: &str = "\x1b[0;30;47m";
const TITLE: &str = "\x1b[1;33;47m";
const ITEM: &str = "\x1b[0;30;47m";
const ITEM_SELECTED: &str = "\x1b[1;37;44m";
const KEY: &str = "\x1b[1;31;47m";
const KEY_SELECTED: &str = "\x1b[1;33;44m";
const BUTTON: &str = "\x1b[0;30;47m";
const BUTTON_ACTIVE: &str = "\x1b[1;37;44m";
const INPUT: &str = "\x1b[0;37;44m";
const SHADOW: &str = "\x1b[0;30;40m";

const INSTRUCTIONS: &str = "Arrow keys navigate the menu.  <Enter> selects submenus ---> (or \
    empty submenus ----).  Highlighted letters are hotkeys.  Pressing <Y> includes, <N> excludes. \
    Press <Esc><Esc> to exit, <?> for Help, </> for Search.  Legend: [*] built-in  [ ] excluded";

/// A key, as the terminal sends it.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Key {
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
    Enter,
    Tab,
    Backspace,
    Delete,
    Escape,
    Interrupt,
    Char(char),
}

/// The terminal in raw mode, on the alternate screen. Dropping it puts
/// everything back.
struct Terminal {
    saved: String,
    pending: Vec<u8>,
}

fn stty(args: &[&str]) -> Option<String> {
    let output = Command::new("stty")
        .args(args)
        .stdin(Stdio::inherit())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_string())
}

impl Terminal {
    fn open() -> Result<Terminal> {
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return Err(String::from(
                "menuconfig needs a terminal; `make config` asks the questions line by line instead",
            ));
        }
        let saved = stty(&["-g"]).ok_or("cannot read the terminal settings (stty -g)")?;
        // Byte by byte, no echo, signals as keys, and reads that give up
        // after a tenth of a second so that a lone <Esc> can be told apart
        // from the start of an escape sequence.
        stty(&[
            "-icanon", "-echo", "-isig", "-ixon", "min", "0", "time", "1",
        ])
        .ok_or("cannot switch the terminal to raw input")?;
        print!("\x1b[?1049h\x1b[?25l");
        let _ = io::stdout().flush();
        Ok(Terminal {
            saved,
            pending: Vec::new(),
        })
    }

    fn size(&self) -> (usize, usize) {
        stty(&["size"])
            .and_then(|size| {
                let mut parts = size
                    .split_whitespace()
                    .map(|part| part.parse::<usize>().ok());
                Some((parts.next()??, parts.next()??))
            })
            .filter(|&(rows, cols)| rows > 0 && cols > 0)
            .unwrap_or((24, 80))
    }

    /// The next byte, or `None` if none came within a tenth of a second.
    fn byte(&mut self) -> Option<u8> {
        if !self.pending.is_empty() {
            return Some(self.pending.remove(0));
        }
        let mut buffer = [0u8; 64];
        match io::stdin().read(&mut buffer) {
            Ok(0) | Err(_) => None,
            Ok(read) => {
                self.pending.extend_from_slice(&buffer[1..read]);
                Some(buffer[0])
            }
        }
    }

    fn key(&mut self) -> Key {
        loop {
            let Some(byte) = self.byte() else { continue };
            return match byte {
                0x1b => self.escape(),
                b'\r' | b'\n' => Key::Enter,
                b'\t' => Key::Tab,
                0x7f | 0x08 => Key::Backspace,
                0x03 => Key::Interrupt,
                byte if byte.is_ascii_graphic() || byte == b' ' => Key::Char(byte as char),
                _ => continue,
            };
        }
    }

    fn escape(&mut self) -> Key {
        match self.byte() {
            None | Some(0x1b) => Key::Escape,
            Some(b'[' | b'O') => {
                let mut sequence = Vec::new();
                while let Some(byte) = self.byte() {
                    sequence.push(byte);
                    if byte.is_ascii_alphabetic() || byte == b'~' {
                        break;
                    }
                }
                match sequence.as_slice() {
                    b"A" => Key::Up,
                    b"B" => Key::Down,
                    b"C" => Key::Right,
                    b"D" => Key::Left,
                    b"H" | b"1~" | b"7~" => Key::Home,
                    b"F" | b"4~" | b"8~" => Key::End,
                    b"5~" => Key::PageUp,
                    b"6~" => Key::PageDown,
                    b"3~" => Key::Delete,
                    b"Z" => Key::Tab,
                    _ => Key::Char('\0'),
                }
            }
            Some(_) => Key::Escape,
        }
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        print!("\x1b[0m\x1b[?25h\x1b[?1049l");
        let _ = io::stdout().flush();
        stty(&[self.saved.as_str()]);
    }
}

/// A frame being drawn.
struct Screen {
    rows: usize,
    cols: usize,
    out: String,
}

impl Screen {
    fn new(rows: usize, cols: usize) -> Screen {
        let mut screen = Screen {
            rows,
            cols,
            out: String::new(),
        };
        screen.out.push_str(SCREEN);
        screen.out.push_str("\x1b[2J");
        screen
    }

    /// Write `text` at (`row`, `col`) in `style`, cut or padded to `width`.
    fn text(&mut self, row: usize, col: usize, style: &str, text: &str, width: usize) {
        if row >= self.rows || col >= self.cols {
            return;
        }
        let width = width.min(self.cols - col);
        let mut shown: String = text.chars().take(width).collect();
        let used = shown.chars().count();
        shown.extend(std::iter::repeat_n(' ', width - used));
        self.out
            .push_str(&format!("\x1b[{};{}H{style}{shown}", row + 1, col + 1));
    }

    fn fill(&mut self, top: usize, left: usize, height: usize, width: usize, style: &str) {
        for row in top..top + height {
            self.text(row, left, style, "", width);
        }
    }

    fn frame(&mut self, top: usize, left: usize, height: usize, width: usize, style: &str) {
        if height < 2 || width < 2 {
            return;
        }
        let line = "─".repeat(width - 2);
        self.text(top, left, style, &format!("┌{line}┐"), width);
        for row in top + 1..top + height - 1 {
            self.text(row, left, style, "│", 1);
            self.text(row, left + width - 1, style, "│", 1);
        }
        self.text(top + height - 1, left, style, &format!("└{line}┘"), width);
    }

    /// A dialog: shadow, background, frame, title. Returns its inside:
    /// (top, left, height, width).
    fn dialog(&mut self, height: usize, width: usize, title: &str) -> (usize, usize, usize, usize) {
        let height = height.min(self.rows.saturating_sub(4)).max(6);
        let width = width.min(self.cols.saturating_sub(4)).max(20);
        let top = (self.rows.saturating_sub(height)) / 2;
        let left = (self.cols.saturating_sub(width)) / 2;
        self.fill(top + 1, left + width, height, 2, SHADOW);
        self.fill(top + height, left + 2, 1, width, SHADOW);
        self.fill(top, left, height, width, DIALOG);
        self.frame(top, left, height, width, DIALOG);
        if !title.is_empty() {
            let title = format!(" {title} ");
            let length = title.chars().count().min(width - 2);
            self.text(top, left + (width - length) / 2, TITLE, &title, length);
        }
        (top + 1, left + 1, height - 2, width - 2)
    }

    /// A row of buttons, centred in `width` from `left`; `active` is lit.
    fn buttons(&mut self, row: usize, left: usize, width: usize, labels: &[&str], active: usize) {
        let shown: Vec<String> = labels.iter().map(|label| format!("<{label}>")).collect();
        let total: usize = shown.iter().map(|label| label.chars().count() + 2).sum();
        let mut col = left + width.saturating_sub(total) / 2;
        for (index, label) in shown.iter().enumerate() {
            let (style, key) = if index == active {
                (BUTTON_ACTIVE, KEY_SELECTED)
            } else {
                (BUTTON, KEY)
            };
            let length = label.chars().count();
            self.text(row, col, style, label, length);
            // The first letter of a button is its hotkey.
            if let Some(position) = label.find(|c: char| c.is_ascii_alphabetic()) {
                let letter = &label[position..position + 1];
                self.text(row, col + position, key, letter, 1);
            }
            col += length + 2;
        }
    }

    fn show(self) {
        let mut out = io::stdout().lock();
        let _ = out.write_all(self.out.as_bytes());
        let _ = out.flush();
    }
}

/// Break `text` into lines of at most `width` characters, at spaces. A
/// line that starts with spaces keeps them, and so do its continuations.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for paragraph in text.split('\n') {
        let indent = paragraph.len() - paragraph.trim_start_matches(' ').len();
        let prefix = " ".repeat(indent);
        let room = width.saturating_sub(indent).max(1);
        let mut line = String::new();
        for word in paragraph.trim_start_matches(' ').split(' ') {
            let needed =
                line.chars().count() + word.chars().count() + usize::from(!line.is_empty());
            if needed > room && !line.is_empty() {
                lines.push(format!("{prefix}{}", std::mem::take(&mut line)));
            }
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
        lines.push(format!("{prefix}{line}"));
    }
    lines
}

struct Line {
    label: String,
    /// Where the hotkey letter is in `label`.
    hotkey: Option<usize>,
    entry: Entry,
}

/// The program's state.
struct App<'r> {
    root: &'r Path,
    setup: Setup,
    terminal: Terminal,
    /// The submenus entered, as indexes into their parents' entries.
    path: Vec<usize>,
    /// Cursor and first shown line, per level of `path`.
    cursor: Vec<(usize, usize)>,
    button: usize,
    changed: bool,
}

impl App<'_> {
    fn menu(&self) -> &Menu {
        let mut menu = &self.setup.tree.root;
        for &index in &self.path {
            if let Some(Entry::Menu(inner)) = menu.entries.get(index) {
                menu = inner;
            }
        }
        menu
    }

    fn config(&self) -> &Config {
        &self.setup.config
    }

    /// Whether the menu shows `entry` at all.
    fn shown(&self, entry: &Entry) -> bool {
        let config = self.config();
        let tree = &self.setup.tree;
        match entry {
            Entry::Symbol(index) => config.visible(&tree.symbols[*index]),
            Entry::Choice(index) => {
                let choice = &tree.choices[*index];
                config.choice_visible(choice)
                    && choice
                        .members
                        .iter()
                        .any(|&member| config.visible(&tree.symbols[member]))
            }
            Entry::Menu(menu) => menu.depends.iter().all(|expr| expr.eval(&config.values)),
            Entry::Comment(_, depends) => depends.iter().all(|expr| expr.eval(&config.values)),
        }
    }

    /// The lines of the current menu, and for each the index of its entry.
    fn lines(&self) -> Vec<(usize, Line)> {
        let tree = &self.setup.tree;
        let config = self.config();
        let mut lines = Vec::new();
        for (index, entry) in self.menu().entries.iter().enumerate() {
            if !self.shown(entry) {
                continue;
            }
            let (prefix, text, suffix) = match entry {
                Entry::Symbol(symbol) => {
                    let symbol = &tree.symbols[*symbol];
                    let prompt = symbol.prompt.clone().unwrap_or_default();
                    match symbol.kind {
                        Kind::Bool => {
                            let forced = tree
                                .selected_by(&symbol.name)
                                .iter()
                                .any(|selector| config.enabled(&selector.name));
                            let mark = match (forced, config.enabled(&symbol.name)) {
                                (true, _) => "-*-",
                                (false, true) => "[*]",
                                (false, false) => "[ ]",
                            };
                            (format!("{mark} "), prompt, String::new())
                        }
                        Kind::String => (
                            format!("({}) ", config.get(&symbol.name)),
                            prompt,
                            String::new(),
                        ),
                    }
                }
                Entry::Choice(choice) => {
                    let choice = &tree.choices[*choice];
                    let selected = config
                        .choice_selection(tree, choice)
                        .and_then(|member| member.prompt.clone())
                        .unwrap_or_default();
                    (
                        String::from("    "),
                        format!("{} ({selected})", choice.prompt),
                        String::from("  --->"),
                    )
                }
                Entry::Menu(menu) => {
                    let empty = !menu.entries.iter().any(|inner| self.shown(inner));
                    let arrow = if empty { "  ----" } else { "  --->" };
                    (String::from("    "), menu.title.clone(), arrow.to_string())
                }
                Entry::Comment(text, _) => (
                    String::from("    "),
                    format!("*** {text} ***"),
                    String::new(),
                ),
            };
            let hotkey = match entry {
                Entry::Comment(..) => None,
                _ => text
                    .find(|c: char| c.is_ascii_alphanumeric())
                    .map(|position| prefix.chars().count() + position),
            };
            lines.push((
                index,
                Line {
                    label: format!("{prefix}{text}{suffix}"),
                    hotkey,
                    entry: entry.clone(),
                },
            ));
        }
        lines
    }

    fn draw(&self, lines: &[(usize, Line)]) -> usize {
        let (rows, cols) = self.terminal.size();
        let mut screen = Screen::new(rows, cols);
        // The back title, as Linux puts it: the file and the title, a
        // line, and where in the menus we are.
        let title = format!("{} - {}", config::DOT_CONFIG, self.setup.title());
        screen.text(0, 1, BACKTITLE, &title, cols.saturating_sub(2));
        let mut trail = String::from(" ");
        let mut menu = &self.setup.tree.root;
        for &index in &self.path {
            if let Some(Entry::Menu(inner)) = menu.entries.get(index) {
                trail.push_str(&format!("> {} ", inner.title));
                menu = inner;
            }
        }
        let rule = "─".repeat(cols.saturating_sub(2 + trail.chars().count()));
        screen.text(
            1,
            1,
            SCREEN,
            &format!("{trail}{rule}"),
            cols.saturating_sub(2),
        );

        let height = rows.saturating_sub(4);
        let width = cols.saturating_sub(5);
        let top = 2;
        let left = 2;
        screen.fill(top + 1, left + width, height, 2, SHADOW);
        screen.fill(top + height, left + 2, 1, width, SHADOW);
        screen.fill(top, left, height, width, DIALOG);
        screen.frame(top, left, height, width, DIALOG);
        let heading = if self.path.is_empty() {
            self.setup.title()
        } else {
            self.menu().title.clone()
        };
        let heading = format!(" {heading} ");
        let length = heading.chars().count().min(width.saturating_sub(2));
        screen.text(top, left + (width - length) / 2, TITLE, &heading, length);

        let instructions = wrap(INSTRUCTIONS, width.saturating_sub(4));
        let shown_instructions = instructions.len().min(height.saturating_sub(8) / 2).max(1);
        for (offset, line) in instructions.iter().take(shown_instructions).enumerate() {
            screen.text(
                top + 1 + offset,
                left + 2,
                DIALOG,
                line,
                width.saturating_sub(4),
            );
        }

        // The box with the menu lines.
        let box_top = top + 2 + shown_instructions;
        let box_height = height.saturating_sub(shown_instructions + 5);
        let box_left = left + 2;
        let box_width = width.saturating_sub(4);
        screen.frame(box_top, box_left, box_height, box_width, DIALOG);
        let visible = box_height.saturating_sub(2);
        let (cursor, mut first) = self.cursor.last().copied().unwrap_or((0, 0));
        if cursor < first {
            first = cursor;
        }
        if visible > 0 && cursor >= first + visible {
            first = cursor + 1 - visible;
        }
        for (offset, (_, line)) in lines.iter().skip(first).take(visible).enumerate() {
            let row = box_top + 1 + offset;
            let selected = first + offset == cursor;
            let (style, key) = if selected {
                (ITEM_SELECTED, KEY_SELECTED)
            } else {
                (ITEM, KEY)
            };
            screen.text(
                row,
                box_left + 1,
                style,
                &format!(" {}", line.label),
                box_width - 2,
            );
            if let Some(position) = line.hotkey
                && let Some(letter) = line.label.chars().nth(position)
            {
                screen.text(row, box_left + 2 + position, key, &letter.to_string(), 1);
            }
        }
        // Scroll marks, as lxdialog shows them.
        if first > 0 {
            screen.text(box_top, box_left + box_width - 8, DIALOG, "(-)", 3);
        }
        if first + visible < lines.len() {
            screen.text(
                box_top + box_height - 1,
                box_left + box_width - 8,
                DIALOG,
                "(+)",
                3,
            );
        }

        screen.text(
            top + height - 3,
            left,
            DIALOG,
            &format!("├{}┤", "─".repeat(width - 2)),
            width,
        );
        screen.buttons(
            top + height - 2,
            left + 1,
            width - 2,
            &["Select", " Exit ", " Help ", " Save ", " Load "],
            self.button,
        );
        screen.show();
        first
    }

    /// Run until the user leaves. Returns whether to save.
    fn run(&mut self) -> Result<bool> {
        loop {
            let lines = self.lines();
            let level = self.path.len();
            if self.cursor.len() <= level {
                self.cursor.resize(level + 1, (0, 0));
            }
            let count = lines.len();
            if count > 0 && self.cursor[level].0 >= count {
                self.cursor[level].0 = count - 1;
            }
            let first = self.draw(&lines);
            self.cursor[level].1 = first;
            let cursor = self.cursor[level].0;
            let current = lines
                .get(cursor)
                .map(|(index, line)| (*index, line.entry.clone()));
            let page = self.terminal.size().0.saturating_sub(14).max(1);
            match self.terminal.key() {
                Key::Up => self.cursor[level].0 = cursor.saturating_sub(1),
                Key::Down => self.cursor[level].0 = (cursor + 1).min(count.saturating_sub(1)),
                Key::PageUp => self.cursor[level].0 = cursor.saturating_sub(page),
                Key::PageDown => {
                    self.cursor[level].0 = (cursor + page).min(count.saturating_sub(1))
                }
                Key::Home => self.cursor[level].0 = 0,
                Key::End => self.cursor[level].0 = count.saturating_sub(1),
                Key::Tab | Key::Right => self.button = (self.button + 1) % 5,
                Key::Left => self.button = (self.button + 4) % 5,
                Key::Interrupt => return Ok(false),
                Key::Escape => {
                    if self.path.pop().is_none() {
                        return self.leave();
                    }
                    self.cursor.truncate(self.path.len() + 1);
                    self.button = 0;
                }
                Key::Char('?') => {
                    if let Some((_, entry)) = &current {
                        self.help(entry);
                    }
                }
                Key::Char('/') => self.search(),
                Key::Char(' ') => {
                    if let Some((index, entry)) = current {
                        self.toggle_or_open(index, &entry, None);
                    }
                }
                Key::Char(letter @ ('y' | 'Y' | 'n' | 'N')) => {
                    let value = if letter.eq_ignore_ascii_case(&'y') {
                        "y"
                    } else {
                        "n"
                    };
                    match current {
                        Some((index, entry @ Entry::Symbol(_))) => {
                            self.toggle_or_open(index, &entry, Some(value));
                        }
                        _ => self.jump(&lines, cursor, letter),
                    }
                }
                Key::Enter => match self.button {
                    0 => {
                        if let Some((index, entry)) = current {
                            self.select(index, &entry);
                        }
                    }
                    1 => {
                        if self.path.pop().is_none() {
                            return self.leave();
                        }
                        self.cursor.truncate(self.path.len() + 1);
                        self.button = 0;
                    }
                    2 => {
                        if let Some((_, entry)) = &current {
                            self.help(entry);
                        }
                    }
                    3 => self.save_as(),
                    _ => self.load(),
                },
                Key::Char(letter) if letter.is_ascii_alphanumeric() => {
                    self.jump(&lines, cursor, letter);
                }
                _ => {}
            }
        }
    }

    /// Move to the next line whose hotkey is `letter`.
    fn jump(&mut self, lines: &[(usize, Line)], cursor: usize, letter: char) {
        let level = self.path.len();
        let count = lines.len();
        for step in 1..=count {
            let index = (cursor + step) % count;
            let line = &lines[index].1;
            if let Some(position) = line.hotkey
                && line
                    .label
                    .chars()
                    .nth(position)
                    .is_some_and(|c| c.eq_ignore_ascii_case(&letter))
            {
                self.cursor[level].0 = index;
                return;
            }
        }
    }

    /// <Select> on a line: enter a submenu, open a choice, edit a string,
    /// toggle a bool.
    fn select(&mut self, index: usize, entry: &Entry) {
        match entry {
            Entry::Menu(_) => {
                self.path.push(index);
                self.cursor.push((0, 0));
            }
            _ => self.toggle_or_open(index, entry, None),
        }
    }

    fn toggle_or_open(&mut self, index: usize, entry: &Entry, value: Option<&str>) {
        let tree = &self.setup.tree;
        match entry {
            Entry::Symbol(symbol) => {
                let symbol = tree.symbols[*symbol].clone();
                match symbol.kind {
                    Kind::Bool => {
                        let forced = tree
                            .selected_by(&symbol.name)
                            .iter()
                            .any(|selector| self.config().enabled(&selector.name));
                        if forced {
                            return;
                        }
                        let new = value.unwrap_or(if self.config().enabled(&symbol.name) {
                            "n"
                        } else {
                            "y"
                        });
                        self.change(&symbol.name, new);
                    }
                    Kind::String => {
                        let current = self.config().get(&symbol.name).to_string();
                        let prompt = symbol.prompt.clone().unwrap_or_default();
                        if let Some(text) = self.input(&prompt, "Please enter a string value. Use the <TAB> key to move from the input field to the buttons below it.", &current, Some(entry)) {
                            self.change(&symbol.name, &text);
                        }
                    }
                }
            }
            Entry::Choice(choice) => self.choose(*choice),
            Entry::Menu(_) => {
                self.path.push(index);
                self.cursor.push((0, 0));
            }
            Entry::Comment(..) => {}
        }
    }

    fn change(&mut self, name: &str, value: &str) {
        let mut config = std::mem::take(&mut self.setup.config);
        if config.set(&self.setup.tree, name, value).is_ok() {
            self.changed = true;
        }
        config.resolve(&self.setup.tree);
        self.setup.config = config;
    }

    /// The radio list of a choice.
    fn choose(&mut self, choice: usize) {
        let tree = &self.setup.tree;
        let members: Vec<(String, String)> = tree.choices[choice]
            .members
            .iter()
            .map(|&member| &tree.symbols[member])
            .filter(|member| self.config().visible(member))
            .map(|member| {
                (
                    member.name.clone(),
                    member.prompt.clone().unwrap_or_default(),
                )
            })
            .collect();
        let title = tree.choices[choice].prompt.clone();
        let mut cursor = members
            .iter()
            .position(|(name, _)| self.config().enabled(name))
            .unwrap_or(0);
        let mut button = 0;
        loop {
            let (rows, cols) = self.terminal.size();
            let mut screen = Screen::new(rows, cols);
            let width = members
                .iter()
                .map(|(_, prompt)| prompt.chars().count())
                .max()
                .unwrap_or(10)
                + 16;
            let width = width.max(60);
            let explanation = wrap(
                "Use the arrow keys to navigate this window or press the hotkey of the item you \
                 wish to select followed by the <SPACE BAR>. Press <?> for additional information \
                 about this option.",
                width - 4,
            );
            let height = members.len() + explanation.len() + 6;
            let (top, left, inner_height, inner_width) = screen.dialog(height, width, &title);
            for (offset, line) in explanation.iter().enumerate() {
                screen.text(top + offset, left + 1, DIALOG, line, inner_width - 2);
            }
            let list = top + explanation.len();
            screen.frame(list, left + 1, members.len() + 2, inner_width - 2, DIALOG);
            for (offset, (name, prompt)) in members.iter().enumerate() {
                let mark = if self.config().enabled(name) {
                    "(X)"
                } else {
                    "( )"
                };
                let style = if offset == cursor {
                    ITEM_SELECTED
                } else {
                    ITEM
                };
                screen.text(
                    list + 1 + offset,
                    left + 2,
                    style,
                    &format!(" {mark} {prompt}"),
                    inner_width - 4,
                );
            }
            screen.text(
                top + inner_height - 2,
                left - 1,
                DIALOG,
                &format!("├{}┤", "─".repeat(inner_width)),
                inner_width + 2,
            );
            screen.buttons(
                top + inner_height - 1,
                left,
                inner_width,
                &["Select", " Help "],
                button,
            );
            screen.show();
            match self.terminal.key() {
                Key::Up => cursor = cursor.saturating_sub(1),
                Key::Down => cursor = (cursor + 1).min(members.len().saturating_sub(1)),
                Key::Tab | Key::Left | Key::Right => button = 1 - button,
                Key::Escape | Key::Interrupt => return,
                Key::Char('?') => self.help(&Entry::Choice(choice)),
                Key::Char(' ') | Key::Enter => {
                    if button == 1 {
                        self.help(&Entry::Choice(choice));
                        continue;
                    }
                    if let Some((name, _)) = members.get(cursor) {
                        let name = name.clone();
                        if !self.config().enabled(&name) {
                            self.change(&name, "y");
                        }
                    }
                    return;
                }
                _ => {}
            }
        }
    }

    /// A text box: help, search results.
    fn text_box(&mut self, title: &str, text: &str) {
        let mut first = 0;
        loop {
            let (rows, cols) = self.terminal.size();
            let mut screen = Screen::new(rows, cols);
            let (top, left, height, width) = screen.dialog(rows - 4, cols - 6, title);
            let lines = wrap(text, width.saturating_sub(2));
            let visible = height.saturating_sub(2);
            first = first.min(lines.len().saturating_sub(visible));
            for (offset, line) in lines.iter().skip(first).take(visible).enumerate() {
                screen.text(top + offset, left + 1, DIALOG, line, width - 2);
            }
            screen.text(
                top + height - 2,
                left - 1,
                DIALOG,
                &format!("├{}┤", "─".repeat(width)),
                width + 2,
            );
            screen.buttons(top + height - 1, left, width, &[" Exit "], 0);
            let shown = (first + visible).min(lines.len());
            let percent = if lines.is_empty() {
                100
            } else {
                shown * 100 / lines.len()
            };
            screen.text(
                top + height - 2,
                left + width - 6,
                DIALOG,
                &format!("{percent:>3}%"),
                4,
            );
            screen.show();
            match self.terminal.key() {
                Key::Up | Key::Char('k') => first = first.saturating_sub(1),
                Key::Down | Key::Char('j') => first += 1,
                Key::PageUp | Key::Char('b') => first = first.saturating_sub(visible),
                Key::PageDown | Key::Char(' ') => first += visible,
                Key::Home | Key::Char('g') => first = 0,
                Key::End | Key::Char('G') => first = lines.len(),
                Key::Enter | Key::Escape | Key::Interrupt | Key::Char('e' | 'E' | 'x' | 'q') => {
                    return;
                }
                _ => {}
            }
        }
    }

    fn help(&mut self, entry: &Entry) {
        let text = config::help_text(&self.setup.tree, self.config(), entry);
        let title = match entry {
            Entry::Symbol(index) => self.setup.tree.symbols[*index]
                .prompt
                .clone()
                .unwrap_or_default(),
            Entry::Choice(index) => self.setup.tree.choices[*index].prompt.clone(),
            Entry::Menu(menu) => menu.title.clone(),
            Entry::Comment(text, _) => text.clone(),
        };
        self.text_box(&title, &text);
    }

    /// An input box. Returns the text, or `None` if the user backed out.
    fn input(
        &mut self,
        title: &str,
        prompt: &str,
        initial: &str,
        help: Option<&Entry>,
    ) -> Option<String> {
        let mut text: Vec<char> = initial.chars().collect();
        let mut position = text.len();
        let mut button = 0;
        loop {
            let (rows, cols) = self.terminal.size();
            let mut screen = Screen::new(rows, cols);
            let (top, left, height, width) = screen.dialog(11, 70, title);
            let lines = wrap(prompt, width - 2);
            for (offset, line) in lines.iter().take(3).enumerate() {
                screen.text(top + offset, left + 1, DIALOG, line, width - 2);
            }
            let field = width - 4;
            let start = position.saturating_sub(field - 1);
            let shown: String = text.iter().skip(start).take(field).collect();
            screen.frame(top + 3, left + 1, 3, width - 2, DIALOG);
            screen.text(top + 4, left + 2, INPUT, &shown, field);
            screen.text(
                top + height - 2,
                left - 1,
                DIALOG,
                &format!("├{}┤", "─".repeat(width)),
                width + 2,
            );
            let labels: &[&str] = if help.is_some() {
                &["  Ok  ", " Help "]
            } else {
                &["  Ok  ", "Cancel"]
            };
            screen.buttons(top + height - 1, left, width, labels, button);
            // The cursor, shown in the field.
            screen.out.push_str(&format!(
                "\x1b[{};{}H\x1b[?25h",
                top + 5,
                left + 3 + position - start
            ));
            screen.show();
            let key = self.terminal.key();
            print!("\x1b[?25l");
            match key {
                Key::Escape | Key::Interrupt => return None,
                Key::Tab => button = 1 - button,
                Key::Enter if button == 1 => {
                    // Without help to show, the second button cancels.
                    let entry = help?.clone();
                    self.help(&entry);
                }
                Key::Enter => return Some(text.into_iter().collect()),
                Key::Left => position = position.saturating_sub(1),
                Key::Right => position = (position + 1).min(text.len()),
                Key::Home => position = 0,
                Key::End => position = text.len(),
                Key::Backspace if position > 0 => {
                    position -= 1;
                    text.remove(position);
                }
                Key::Delete if position < text.len() => {
                    text.remove(position);
                }
                Key::Char(character) if character != '\0' => {
                    text.insert(position, character);
                    position += 1;
                }
                _ => {}
            }
        }
    }

    fn search(&mut self) {
        let Some(query) = self.input(
            "Search Configuration Parameter",
            "Enter (sub)string to search for (with or without \"CONFIG_\")",
            "",
            None,
        ) else {
            return;
        };
        let query = query.trim();
        let query = query
            .strip_prefix("CONFIG_")
            .unwrap_or(query)
            .to_uppercase();
        let tree = &self.setup.tree;
        let mut text = String::new();
        let mut found = 0;
        for (index, symbol) in tree.symbols.iter().enumerate() {
            let prompt = symbol.prompt.as_deref().unwrap_or("").to_uppercase();
            if symbol.name.contains(&query) || (!query.is_empty() && prompt.contains(&query)) {
                found += 1;
                text.push_str(&config::symbol_info(tree, self.config(), index));
                text.push('\n');
            }
        }
        if found == 0 {
            text = String::from("No matches found.");
        }
        self.text_box("Search Results", &text);
    }

    fn save_as(&mut self) {
        let prompt = "Enter a filename to which this configuration should be saved as an alternate. \
                      Leave blank to abort.";
        let Some(name) = self.input("Save Configuration", prompt, config::DOT_CONFIG, None) else {
            return;
        };
        if name.trim().is_empty() {
            return;
        }
        let path = self.root.join(name.trim());
        let message = match config::save_to(&self.setup, &path) {
            Ok(()) => {
                if path == self.root.join(config::DOT_CONFIG) {
                    self.changed = false;
                }
                format!("Configuration written to {}", path.display())
            }
            Err(error) => format!("Nothing was saved: {error}"),
        };
        self.text_box("Save Configuration", &message);
    }

    fn load(&mut self) {
        let prompt = "Enter the name of the configuration file you wish to load. Accept the name \
                      shown to restore the configuration you last retrieved. Leave blank to abort.";
        let Some(name) = self.input(
            "Load Alternate Configuration",
            prompt,
            config::DOT_CONFIG,
            None,
        ) else {
            return;
        };
        if name.trim().is_empty() {
            return;
        }
        let path = self.root.join(name.trim());
        let loaded = std::fs::read_to_string(&path)
            .map_err(|error| error.to_string())
            .and_then(|text| {
                crate::kconfig::Config::parse(&text, &self.setup.tree).map(|(config, _)| config)
            });
        match loaded {
            Ok(mut config) => {
                config.resolve(&self.setup.tree);
                self.setup.config = config;
                self.changed = true;
            }
            Err(error) => self.text_box(
                "Load Alternate Configuration",
                &format!("Cannot load {}: {error}", path.display()),
            ),
        }
    }

    /// Leaving at the top: ask whether to save, as Linux does.
    fn leave(&mut self) -> Result<bool> {
        if !self.changed {
            return Ok(false);
        }
        let mut button = 0;
        loop {
            let (rows, cols) = self.terminal.size();
            let mut screen = Screen::new(rows, cols);
            let (top, left, height, width) = screen.dialog(8, 60, "");
            screen.text(
                top + 1,
                left + 1,
                DIALOG,
                "Do you wish to save your new configuration?",
                width - 2,
            );
            screen.text(
                top + 2,
                left + 1,
                DIALOG,
                "(Press <ESC><ESC> to continue kernel configuration.)",
                width - 2,
            );
            screen.text(
                top + height - 2,
                left - 1,
                DIALOG,
                &format!("├{}┤", "─".repeat(width)),
                width + 2,
            );
            screen.buttons(top + height - 1, left, width, &[" Yes ", "  No  "], button);
            screen.show();
            match self.terminal.key() {
                Key::Tab | Key::Left | Key::Right => button = 1 - button,
                Key::Char('y' | 'Y') => return Ok(true),
                Key::Char('n' | 'N') => return Ok(false),
                Key::Enter => return Ok(button == 0),
                Key::Escape => return self.run(),
                Key::Interrupt => return Ok(false),
                _ => {}
            }
        }
    }
}

/// `menuconfig`: change `.config` in the full-screen program.
pub fn menuconfig(root: &Path) -> Result<()> {
    let setup = if root.join(config::DOT_CONFIG).exists() {
        config::from_dot_config(root)?
    } else {
        let tree = config::tree(root)?;
        config::finish(tree, Config::default())?
    };
    let terminal = Terminal::open()?;
    let mut app = App {
        root,
        setup,
        terminal,
        path: Vec::new(),
        cursor: vec![(0, 0)],
        button: 0,
        changed: !root.join(config::DOT_CONFIG).exists(),
    };
    let save = app.run()?;
    let App {
        setup, terminal, ..
    } = app;
    drop(terminal);
    if save {
        config::save_to(&setup, &root.join(config::DOT_CONFIG))?;
        println!(
            "\n\n*** End of the configuration.\n*** Execute 'make' to start the build or try 'make help'.\n"
        );
    } else {
        println!("\n\nYour configuration changes were NOT saved.\n");
    }
    Ok(())
}
