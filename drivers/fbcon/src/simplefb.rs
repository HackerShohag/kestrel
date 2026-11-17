// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The framebuffer the boot loader left running, as the device tree
//! describes it (`simple-framebuffer`), and the kernel console on it.
//!
//! The node gives the picture's size, the length of a line in bytes and
//! the pixel format, and says where the memory is: directly in `reg`, or
//! through `memory-region`, which names a reserved-memory node. Either
//! way the memory is reserved, so the kernel does not count it as RAM and
//! hands it out as a device.

use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use kestrel_core::boot;
use kestrel_core::console::{self, ConsoleSink};
use kestrel_core::fdt::{Fdt, Node};
use kestrel_core::io::{IoError, IoMem};
use kestrel_core::sync::{Once, SpinLock};

use crate::text::{Color, Surface, TextConsole};

/// Why there is no framebuffer console.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    /// The device tree describes no framebuffer.
    NoDevice,
    /// The description is incomplete or contradicts itself.
    BadDescription,
    /// The pixel format is not one this driver draws in.
    UnknownFormat,
    /// The core would not hand out the memory.
    Memory(IoError),
    /// The picture is too small for text.
    TooSmall,
    /// The kernel console already has a second output.
    ConsoleTaken,
}

/// How a pixel is stored.
#[derive(Clone, Copy)]
enum Format {
    /// 32 bits: blue in the lowest byte, then green, then red.
    Rgb32,
    /// 32 bits: red in the lowest byte, then green, then blue.
    Bgr32,
    /// 16 bits: five of red, six of green, five of blue.
    Rgb565,
}

impl Format {
    fn named(name: &str) -> Option<Format> {
        match name {
            "a8r8g8b8" | "x8r8g8b8" => Some(Format::Rgb32),
            "a8b8g8r8" | "x8b8g8r8" => Some(Format::Bgr32),
            "r5g6b5" => Some(Format::Rgb565),
            _ => None,
        }
    }

    fn bytes(self) -> usize {
        match self {
            Format::Rgb32 | Format::Bgr32 => 4,
            Format::Rgb565 => 2,
        }
    }

    fn encode(self, color: Color) -> u32 {
        let (red, green, blue) = (color.red as u32, color.green as u32, color.blue as u32);
        match self {
            Format::Rgb32 => 0xFF00_0000 | red << 16 | green << 8 | blue,
            Format::Bgr32 => 0xFF00_0000 | blue << 16 | green << 8 | red,
            Format::Rgb565 => (red >> 3) << 11 | (green >> 2) << 5 | blue >> 3,
        }
    }
}

struct Framebuffer {
    memory: IoMem,
    width: usize,
    height: usize,
    /// Bytes from the start of one line to the start of the next.
    stride: usize,
    format: Format,
    /// What the screen shows, a line of pixels at a time, in ordinary
    /// cached memory: scrolling moves these lines and writes the result
    /// out once, instead of reading the screen back.
    shadow: SpinLock<Vec<Vec<u32>>>,
}

impl Framebuffer {
    /// The shadow, unless somebody holds it for long: the panic path must
    /// not wait for an output that the code that panicked may be in.
    fn shadow(&self) -> Option<kestrel_core::sync::SpinLockGuard<'_, Vec<Vec<u32>>>> {
        for _ in 0..1_000_000 {
            if let Some(shadow) = self.shadow.try_lock() {
                return Some(shadow);
            }
            core::hint::spin_loop();
        }
        None
    }

    /// Write pixels `from..to` of line `line` out of `pixels`.
    fn put(&self, line: usize, from: usize, to: usize, pixels: &[u32]) {
        let start = line * self.stride;
        match self.format {
            Format::Rgb565 => {
                for column in from..to {
                    self.memory
                        .write16(start + 2 * column, pixels[column - from] as u16);
                }
            }
            _ => self
                .memory
                .write32_slice(start + 4 * from, &pixels[..to - from]),
        }
    }
}

impl Surface for Framebuffer {
    fn width(&self) -> usize {
        self.width
    }

    fn height(&self) -> usize {
        self.height
    }

    fn fill(&self, x: usize, y: usize, width: usize, height: usize, color: Color) {
        let value = self.format.encode(color);
        let (from, to) = (x.min(self.width), x.saturating_add(width).min(self.width));
        let lines = y.min(self.height)..y.saturating_add(height).min(self.height);
        match self.shadow() {
            Some(mut shadow) => {
                for line in lines {
                    shadow[line][from..to].fill(value);
                    self.put(line, from, to, &shadow[line][from..to]);
                }
            }
            None => {
                let run = alloc::vec![value; to - from];
                for line in lines {
                    self.put(line, from, to, &run);
                }
            }
        }
    }

    fn scroll(&self, top: usize, height: usize, by: usize, background: Color) {
        let end = top.saturating_add(height).min(self.height);
        let top = top.min(end);
        let Some(mut shadow) = self.shadow() else {
            // Without the shadow the picture cannot be moved: clear it.
            self.fill(0, top, self.width, end - top, background);
            return;
        };
        let by = by.min(end - top);
        let value = self.format.encode(background);
        shadow[top..end].rotate_left(by);
        for line in &mut shadow[end - by..end] {
            line.fill(value);
        }
        for line in top..end {
            self.put(line, 0, self.width, &shadow[line]);
        }
    }
}

/// How much of the console's output is kept for [`replay`]: the newest.
const HISTORY: usize = 256 * 1024;

struct Sink {
    console: TextConsole<Framebuffer>,
    /// Everything printed, as far as it fits. Allocated in full at the
    /// start, so that writing never allocates.
    history: SpinLock<VecDeque<u8>>,
    /// Set while the screen shows a page of the history: new output is
    /// kept but not drawn.
    replaying: AtomicBool,
}

impl ConsoleSink for Sink {
    fn write(&self, text: &str) {
        // The panic path does not wait: if the history is busy, this text
        // is only drawn.
        if let Some(mut history) = self.history.try_lock() {
            for &byte in text.as_bytes() {
                if history.len() == HISTORY {
                    history.pop_front();
                }
                history.push_back(byte);
            }
        }
        if !self.replaying.load(Ordering::Relaxed) {
            self.console.write(text);
        }
    }
}

static SINK: Once<&'static Sink> = Once::new();

/// The console's history laid out in pages, for showing it again.
pub struct Replay {
    sink: &'static Sink,
    lines: Vec<String>,
    per_page: usize,
}

/// Stop drawing new output and get the history ready to be shown page by
/// page: there is no input to scroll with, so the screen pages through the
/// log by itself. `None` without a framebuffer console. New output is
/// still kept, and still goes to the other outputs (the serial port, USB).
pub fn replay() -> Option<Replay> {
    let sink = *SINK.get()?;
    sink.replaying.store(true, Ordering::Relaxed);
    let bytes: Vec<u8> = sink.history.lock().iter().copied().collect();
    let text = String::from_utf8_lossy(&bytes);
    // One line of every page says where it is.
    let per_page = sink.console.rows().saturating_sub(1).max(1);
    Some(Replay {
        sink,
        lines: crate::text::lines(&text, sink.console.columns()),
        per_page,
    })
}

impl Replay {
    pub fn pages(&self) -> usize {
        self.lines.len().div_ceil(self.per_page).max(1)
    }

    /// Show page `page` (from 0, the start of the log).
    pub fn show(&self, page: usize) {
        let pages = self.pages();
        let page = page % pages;
        let mut shown = Vec::with_capacity(self.per_page + 1);
        shown.push(alloc::format!(
            "--- the log so far, page {} of {} ---",
            page + 1,
            pages
        ));
        let start = page * self.per_page;
        let end = (start + self.per_page).min(self.lines.len());
        shown.extend_from_slice(&self.lines[start..end]);
        self.sink.console.show(&shown);
    }
}

/// Where the framebuffer's memory is: (address, length).
fn memory_of(tree: &Fdt<'static>, node: &Node<'static>) -> Option<(usize, usize)> {
    let (address, len) = node
        .reg()
        .next()
        .or_else(|| tree.by_phandle(node.u32("memory-region")?)?.reg().next())?;
    Some((address as usize, len as usize))
}

/// Find the boot loader's framebuffer and show the kernel console on it,
/// starting with everything printed since boot. Returns the size of the
/// console in characters: (columns, rows).
pub fn init() -> Result<(usize, usize), Error> {
    let tree = boot::device_tree().ok_or(Error::NoDevice)?;
    let mut found = None;
    tree.for_each(&mut |node| {
        if node.is_compatible("simple-framebuffer") && node.is_enabled() {
            found = Some(node);
        }
        found.is_none()
    });
    let node = found.ok_or(Error::NoDevice)?;

    let number = |name: &str| node.u32(name).map(|value| value as usize);
    let (width, height, stride) = (
        number("width").ok_or(Error::BadDescription)?,
        number("height").ok_or(Error::BadDescription)?,
        number("stride").ok_or(Error::BadDescription)?,
    );
    let format = node
        .string("format")
        .and_then(Format::named)
        .ok_or(Error::UnknownFormat)?;
    let (address, available) = memory_of(&tree, &node).ok_or(Error::BadDescription)?;
    let len = stride.checked_mul(height).ok_or(Error::BadDescription)?;
    let line = width
        .checked_mul(format.bytes())
        .ok_or(Error::BadDescription)?;
    if width == 0 || height == 0 || stride < line || len > available {
        return Err(Error::BadDescription);
    }

    // Write-combining where the framebuffer is reserved RAM, as on
    // phones: drawing, and above all scrolling, is many times faster.
    let memory = IoMem::claim_write_combining(address, len)
        .or_else(|_| IoMem::claim(address, len))
        .map_err(Error::Memory)?;
    let framebuffer = Framebuffer {
        memory,
        width,
        height,
        stride,
        format,
        shadow: SpinLock::new((0..height).map(|_| alloc::vec![0; width]).collect()),
    };
    let console = TextConsole::new(framebuffer).ok_or(Error::TooSmall)?;
    let size = (console.columns(), console.rows());
    // The console lives as long as the kernel does.
    let sink: &'static Sink = Box::leak(Box::new(Sink {
        console,
        history: SpinLock::new(VecDeque::with_capacity(HISTORY)),
        replaying: AtomicBool::new(false),
    }));
    if !console::set_sink(sink) {
        return Err(Error::ConsoleTaken);
    }
    SINK.call_once(|| sink);
    Ok(size)
}
