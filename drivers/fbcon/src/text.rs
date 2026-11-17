// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Laying text out on a surface.
//!
//! The console is a grid of character cells. Text fills it line by line;
//! at the bottom it starts again at the top instead of scrolling, because
//! scrolling means reading the whole picture back, and a framebuffer is
//! slow to read. The line being written and the one after it are blank, so
//! the newest text is always the block that ends above the gap.

use core::sync::atomic::{AtomicUsize, Ordering};

use crate::font::{self, CELL_HEIGHT, CELL_WIDTH, GLYPH_WIDTH};

/// A colour, eight bits per channel.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Color {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
}

impl Color {
    pub const BLACK: Color = Color::new(0, 0, 0);
    pub const LIGHT_GREY: Color = Color::new(0xD0, 0xD0, 0xD0);

    pub const fn new(red: u8, green: u8, blue: u8) -> Color {
        Color { red, green, blue }
    }
}

/// Something that can be drawn on.
pub trait Surface {
    /// Width in pixels.
    fn width(&self) -> usize;
    /// Height in pixels.
    fn height(&self) -> usize;
    /// Paint the rectangle that starts at (`x`, `y`). The part of it that
    /// lies outside the surface is ignored.
    fn fill(&self, x: usize, y: usize, width: usize, height: usize, color: Color);

    /// Move the pixel lines `top..top + height` up by `by` lines, and paint
    /// the `by` lines that come free at the bottom with `background`.
    fn scroll(&self, top: usize, height: usize, by: usize, background: Color);
}

/// The console is laid out for at least this many characters per line,
/// where the surface is wide enough for them at all.
const WANTED_COLUMNS: usize = 60;
/// A tab moves to the next multiple of this many columns.
const TAB_STOP: usize = 8;

/// Lay `log` out as the console shows it: lines of at most `columns`
/// characters, tabs expanded, carriage returns starting the line over.
pub fn lines(log: &str, columns: usize) -> alloc::vec::Vec<alloc::string::String> {
    use alloc::string::String;
    let columns = columns.max(1);
    let mut out = alloc::vec::Vec::new();
    for raw in log.split('\n') {
        let mut line = String::new();
        let mut width = 0;
        for character in raw.chars() {
            match character {
                '\r' => {
                    line.clear();
                    width = 0;
                }
                '\t' => {
                    let stop = ((width / TAB_STOP + 1) * TAB_STOP).min(columns);
                    while width < stop {
                        line.push(' ');
                        width += 1;
                    }
                }
                character => {
                    if width == columns {
                        out.push(core::mem::take(&mut line));
                        width = 0;
                    }
                    line.push(character);
                    width += 1;
                }
            }
        }
        out.push(line);
    }
    // The text after the last newline is the line being written.
    if out.last().is_some_and(String::is_empty) {
        out.pop();
    }
    out
}

/// A text console on a surface.
///
/// Writing needs only a shared reference, and the position is kept in
/// atomics: two writers at once garble each other's text but nothing
/// worse, which is what the kernel console asks of a sink.
pub struct TextConsole<S> {
    surface: S,
    /// Pixels per font dot.
    scale: usize,
    /// Where the first cell starts. The margins keep text away from the
    /// rounded corners and the camera cut-out of a phone screen.
    left: usize,
    top: usize,
    columns: usize,
    rows: usize,
    column: AtomicUsize,
    row: AtomicUsize,
    foreground: Color,
    background: Color,
}

impl<S: Surface> TextConsole<S> {
    /// A console on `surface`, cleared. `None` if the surface is too small
    /// for a single line of a few characters.
    pub fn new(surface: S) -> Option<Self> {
        let (width, height) = (surface.width(), surface.height());
        let scale = (width / (CELL_WIDTH * WANTED_COLUMNS)).max(1);
        let (left, top) = (width / 36, height / 24);
        let columns = (width - 2 * left) / (CELL_WIDTH * scale);
        let rows = (height - 2 * top) / (CELL_HEIGHT * scale);
        if columns < 8 || rows < 2 {
            return None;
        }
        let console = TextConsole {
            surface,
            scale,
            left,
            top,
            columns,
            rows,
            column: AtomicUsize::new(0),
            row: AtomicUsize::new(0),
            foreground: Color::LIGHT_GREY,
            background: Color::BLACK,
        };
        console.clear();
        Some(console)
    }

    /// Characters per line.
    pub fn columns(&self) -> usize {
        self.columns
    }

    /// Lines on the surface.
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// The surface the console draws on.
    pub fn surface(&self) -> &S {
        &self.surface
    }

    /// Blank the whole surface and go back to the top.
    pub fn clear(&self) {
        let (width, height) = (self.surface.width(), self.surface.height());
        self.surface.fill(0, 0, width, height, self.background);
        self.column.store(0, Ordering::Relaxed);
        self.row.store(0, Ordering::Relaxed);
    }

    fn clear_row(&self, row: usize) {
        let height = CELL_HEIGHT * self.scale;
        self.surface.fill(
            0,
            self.top + row * height,
            self.surface.width(),
            height,
            self.background,
        );
    }

    /// Draw `character` in the cell at (`column`, `row`), which is blank.
    fn draw(&self, character: char, column: usize, row: usize) {
        let scale = self.scale;
        let x = self.left + column * CELL_WIDTH * scale;
        let y = self.top + row * CELL_HEIGHT * scale;
        for (line, &dots) in font::glyph(character).iter().enumerate() {
            // Neighbouring dots are painted as one rectangle.
            let mut start = 0;
            while start < GLYPH_WIDTH {
                if dots & (1 << start) == 0 {
                    start += 1;
                    continue;
                }
                let mut end = start;
                while end < GLYPH_WIDTH && dots & (1 << end) != 0 {
                    end += 1;
                }
                self.surface.fill(
                    x + start * scale,
                    y + line * scale,
                    (end - start) * scale,
                    scale,
                    self.foreground,
                );
                start = end;
            }
        }
    }

    /// Start the next line. On the last line, everything moves up a line
    /// and the new one is the last line again, as on a terminal.
    fn new_line(&self, column: &mut usize, row: &mut usize) {
        *column = 0;
        if *row + 1 < self.rows {
            *row += 1;
            self.clear_row(*row);
        } else {
            let height = CELL_HEIGHT * self.scale;
            self.surface
                .scroll(self.top, self.rows * height, height, self.background);
        }
    }

    /// Show `lines` from the top of a blank surface, cut to its size. The
    /// next write goes on after them.
    pub fn show(&self, lines: &[alloc::string::String]) {
        self.clear();
        let shown = lines.len().min(self.rows);
        for (row, line) in lines.iter().take(shown).enumerate() {
            for (column, character) in line.chars().take(self.columns).enumerate() {
                if character != ' ' {
                    self.draw(character, column, row);
                }
            }
        }
        self.row.store(shown.min(self.rows - 1), Ordering::Relaxed);
    }

    /// Write `text` at the current position.
    pub fn write(&self, text: &str) {
        let mut column = self.column.load(Ordering::Relaxed).min(self.columns);
        let mut row = self.row.load(Ordering::Relaxed) % self.rows;
        for character in text.chars() {
            match character {
                '\n' => self.new_line(&mut column, &mut row),
                '\r' => column = 0,
                '\t' => {
                    column = ((column / TAB_STOP + 1) * TAB_STOP).min(self.columns);
                }
                character => {
                    if column >= self.columns {
                        self.new_line(&mut column, &mut row);
                    }
                    if character != ' ' {
                        self.draw(character, column, row);
                    }
                    column += 1;
                }
            }
        }
        self.column.store(column, Ordering::Relaxed);
        self.row.store(row, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;
    use crate::font::GLYPH_HEIGHT;

    /// A surface in ordinary memory.
    struct Canvas {
        width: usize,
        height: usize,
        pixels: RefCell<Vec<Color>>,
    }

    const UNTOUCHED: Color = Color::new(1, 2, 3);

    impl Canvas {
        fn new(width: usize, height: usize) -> Canvas {
            Canvas {
                width,
                height,
                pixels: RefCell::new(vec![UNTOUCHED; width * height]),
            }
        }
    }

    impl Surface for Canvas {
        fn width(&self) -> usize {
            self.width
        }

        fn height(&self) -> usize {
            self.height
        }

        fn fill(&self, x: usize, y: usize, width: usize, height: usize, color: Color) {
            let mut pixels = self.pixels.borrow_mut();
            for row in y..(y + height).min(self.height) {
                for column in x..(x + width).min(self.width) {
                    pixels[row * self.width + column] = color;
                }
            }
        }

        fn scroll(&self, top: usize, height: usize, by: usize, background: Color) {
            let end = (top + height).min(self.height);
            {
                let mut pixels = self.pixels.borrow_mut();
                for line in top..end.saturating_sub(by) {
                    let (to, from) = (line * self.width, (line + by) * self.width);
                    pixels.copy_within(from..from + self.width, to);
                }
            }
            let free = end.saturating_sub(by).max(top);
            self.fill(0, free, self.width, end - free, background);
        }
    }

    impl TextConsole<Canvas> {
        /// Whether any pixel of the cell at (`column`, `row`) is lit.
        fn lit(&self, column: usize, row: usize) -> bool {
            self.cell(column, row).contains(&self.foreground)
        }

        fn cell(&self, column: usize, row: usize) -> Vec<Color> {
            let pixels = self.surface.pixels.borrow();
            let (width, height) = (CELL_WIDTH * self.scale, CELL_HEIGHT * self.scale);
            let (x, y) = (self.left + column * width, self.top + row * height);
            (y..y + height)
                .flat_map(|line| pixels[line * self.surface.width + x..][..width].to_vec())
                .collect()
        }

        fn position(&self) -> (usize, usize) {
            (
                self.column.load(Ordering::Relaxed),
                self.row.load(Ordering::Relaxed),
            )
        }
    }

    /// 20 columns and 4 rows of unscaled cells, with margins.
    fn small() -> TextConsole<Canvas> {
        let console = TextConsole::new(Canvas::new(127, 48)).unwrap();
        assert_eq!(
            (console.columns(), console.rows(), console.scale),
            (20, 4, 1)
        );
        console
    }

    #[test]
    fn a_new_console_is_blank() {
        let console = small();
        let pixels = console.surface.pixels.borrow();
        assert!(pixels.iter().all(|&pixel| pixel == Color::BLACK));
        assert_eq!(console.position(), (0, 0));
    }

    #[test]
    fn too_small_a_surface_is_refused() {
        assert!(TextConsole::new(Canvas::new(40, 100)).is_none());
        assert!(TextConsole::new(Canvas::new(400, 12)).is_none());
        assert!(TextConsole::new(Canvas::new(0, 0)).is_none());
    }

    #[test]
    fn a_letter_is_drawn_dot_for_dot() {
        let console = small();
        console.write("A");
        let cell = console.cell(0, 0);
        let glyph = font::glyph('A');
        for line in 0..CELL_HEIGHT {
            for column in 0..CELL_WIDTH {
                let dot =
                    line < GLYPH_HEIGHT && column < GLYPH_WIDTH && glyph[line] & (1 << column) != 0;
                let expected = if dot { Color::LIGHT_GREY } else { Color::BLACK };
                assert_eq!(cell[line * CELL_WIDTH + column], expected);
            }
        }
        assert!(!console.lit(1, 0));
        assert_eq!(console.position(), (1, 0));
    }

    #[test]
    fn a_wide_surface_gets_larger_letters() {
        // 1080 by 2280 is the screen of the phone this was written for.
        let console = TextConsole::new(Canvas::new(1080, 2280)).unwrap();
        assert_eq!(console.scale, 3);
        assert_eq!((console.columns(), console.rows()), (56, 63));
        console.write("#");
        let pixels = console.surface.pixels.borrow();
        // The top-left dot of `#` is blank, the one right of it is a
        // 3 by 3 square.
        let at = |x: usize, y: usize| pixels[(console.top + y) * 1080 + console.left + x];
        assert_eq!(at(0, 0), Color::BLACK);
        for (x, y) in [(3, 0), (5, 0), (3, 2), (5, 2)] {
            assert_eq!(at(x, y), Color::LIGHT_GREY);
        }
        assert_eq!(at(6, 0), Color::BLACK);
    }

    #[test]
    fn lines_break_at_newlines_and_at_the_edge() {
        let console = small();
        console.write("ab\ncd");
        assert!(console.lit(0, 0) && console.lit(1, 0) && !console.lit(2, 0));
        assert!(console.lit(0, 1) && console.lit(1, 1));
        assert_eq!(console.position(), (2, 1));

        // 25 more characters do not fit in what is left of 20 columns.
        console.write("0123456789012345678901234");
        assert!(console.lit(19, 1));
        assert!(console.lit(6, 2) && !console.lit(7, 2));
        assert_eq!(console.position(), (7, 2));

        console.write("\r_\tx");
        assert_eq!(console.position(), (9, 2));
        assert!(console.lit(8, 2));
    }

    #[test]
    fn the_bottom_line_pushes_the_others_up() {
        let console = small();
        console.write("one\ntwo\nthree\nfour");
        assert_eq!(console.position(), (4, 3));
        let first = console.cell(0, 0);
        let second = console.cell(0, 1);

        // A new line on the last row moves every line up one: "two" is
        // where "one" was, and the last row is blank for "five".
        console.write("\n");
        assert_eq!(console.position(), (0, 3));
        assert_eq!(console.cell(0, 0), second);
        assert_ne!(console.cell(0, 0), first);
        assert!(!console.lit(0, 3));
        console.write("five");
        assert!(console.lit(0, 3));
        assert_eq!(console.position(), (4, 3));

        // A long line goes on at the bottom too.
        console.write(&"x".repeat(25));
        assert_eq!(console.position(), (9, 3));
        assert!(console.lit(0, 3) && console.lit(8, 3) && !console.lit(9, 3));

        console.clear();
        assert!((0..4).all(|row| !console.lit(0, row)));
        assert_eq!(console.position(), (0, 0));
    }

    #[test]
    fn text_stays_inside_the_surface() {
        // Every pixel outside the grid of cells keeps the background.
        let console = small();
        for _ in 0..30 {
            console.write("The quick brown fox jumps over the lazy dog. ");
        }
        let pixels = console.surface.pixels.borrow();
        let (width, height) = (console.surface.width, console.surface.height);
        for y in 0..height {
            for x in 0..width {
                let inside = x >= console.left
                    && x < console.left + console.columns * CELL_WIDTH
                    && y >= console.top
                    && y < console.top + console.rows * CELL_HEIGHT;
                if !inside {
                    assert_eq!(pixels[y * width + x], Color::BLACK, "at {x}, {y}");
                }
            }
        }
    }

    #[test]
    fn a_log_is_laid_out_in_lines() {
        let log = "first\nan overly long line of text\n\tx\nbar\rfoo\n";
        assert_eq!(
            lines(log, 10),
            [
                "first",
                "an overly ",
                "long line ",
                "of text",
                "        x",
                "foo"
            ]
        );
        assert_eq!(lines("", 10), Vec::<String>::new());
        assert_eq!(lines("partial", 10), ["partial"]);
        assert_eq!(lines("a\n\nb\n", 10), ["a", "", "b"]);
    }

    #[test]
    fn a_page_is_shown_from_the_top() {
        let console = small();
        console.write("old text that goes away");
        let page = lines("ab\ncd\nef\ngh\nij\n", 20);
        console.show(&page);
        assert!(console.lit(0, 0) && console.lit(1, 3));
        // Cut to the four rows there are; nothing of the old text is left.
        assert!(!console.lit(5, 0));
        assert_eq!(console.position(), (0, 3));
    }
}
