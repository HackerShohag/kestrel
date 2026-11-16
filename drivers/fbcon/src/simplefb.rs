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

use kestrel_core::boot;
use kestrel_core::console::{self, ConsoleSink};
use kestrel_core::fdt::{Fdt, Node};
use kestrel_core::io::{IoError, IoMem};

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
        for line in y..y.saturating_add(height).min(self.height) {
            let start = line * self.stride;
            for column in x..x.saturating_add(width).min(self.width) {
                match self.format {
                    Format::Rgb565 => self.memory.write16(start + 2 * column, value as u16),
                    _ => self.memory.write32(start + 4 * column, value),
                }
            }
        }
    }
}

struct Sink(TextConsole<Framebuffer>);

impl ConsoleSink for Sink {
    fn write(&self, text: &str) {
        self.0.write(text);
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

    let memory = IoMem::claim(address, len).map_err(Error::Memory)?;
    let framebuffer = Framebuffer {
        memory,
        width,
        height,
        stride,
        format,
    };
    let console = TextConsole::new(framebuffer).ok_or(Error::TooSmall)?;
    let size = (console.columns(), console.rows());
    // The console lives as long as the kernel does.
    let sink: &'static Sink = Box::leak(Box::new(Sink(console)));
    if !console::set_sink(sink) {
        return Err(Error::ConsoleTaken);
    }
    Ok(size)
}
