// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Help for host tests of drivers: building device trees.
//!
//! ```ignore
//! let mut tree = FdtBuilder::new();
//! tree.begin("");
//! tree.cells("#address-cells", &[2]);
//! tree.begin("rtc@9010000");
//! tree.strings("compatible", &["arm,pl031", "arm,primecell"]);
//! tree.cells("reg", &[0, 0x9010000, 0, 0x1000]);
//! tree.end();
//! tree.end();
//! let fdt = tree.finish();
//! ```

use kestrel_core::fdt::Fdt;
use rust_alloc::boxed::Box;
use rust_alloc::vec::Vec;

/// Builds a flattened device tree blob.
#[derive(Default)]
pub struct FdtBuilder {
    structure: Vec<u8>,
    strings: Vec<u8>,
}

const BEGIN_NODE: u32 = 1;
const END_NODE: u32 = 2;
const PROPERTY: u32 = 3;
const END: u32 = 9;

impl FdtBuilder {
    /// An empty tree.
    pub fn new() -> FdtBuilder {
        FdtBuilder::default()
    }

    fn word(&mut self, value: u32) {
        self.structure.extend_from_slice(&value.to_be_bytes());
    }

    fn pad(&mut self) {
        while !self.structure.len().is_multiple_of(4) {
            self.structure.push(0);
        }
    }

    /// Open a node called `name` ("" for the root).
    pub fn begin(&mut self, name: &str) {
        self.word(BEGIN_NODE);
        self.structure.extend_from_slice(name.as_bytes());
        self.structure.push(0);
        self.pad();
    }

    /// Close the node opened last.
    pub fn end(&mut self) {
        self.word(END_NODE);
    }

    /// A property with raw bytes.
    pub fn property(&mut self, name: &str, value: &[u8]) {
        let offset = self.name_offset(name);
        self.word(PROPERTY);
        self.word(value.len() as u32);
        self.word(offset);
        self.structure.extend_from_slice(value);
        self.pad();
    }

    fn name_offset(&mut self, name: &str) -> u32 {
        let mut at = 0;
        while at < self.strings.len() {
            let end = at + self.strings[at..].iter().position(|&b| b == 0).unwrap_or(0);
            if &self.strings[at..end] == name.as_bytes() {
                return at as u32;
            }
            at = end + 1;
        }
        let offset = self.strings.len() as u32;
        self.strings.extend_from_slice(name.as_bytes());
        self.strings.push(0);
        offset
    }

    /// A property of 32-bit cells.
    pub fn cells(&mut self, name: &str, cells: &[u32]) {
        let bytes: Vec<u8> = cells.iter().flat_map(|cell| cell.to_be_bytes()).collect();
        self.property(name, &bytes);
    }

    /// A property of strings.
    pub fn strings(&mut self, name: &str, strings: &[&str]) {
        let mut bytes = Vec::new();
        for string in strings {
            bytes.extend_from_slice(string.as_bytes());
            bytes.push(0);
        }
        self.property(name, &bytes);
    }

    /// A property without a value.
    pub fn flag(&mut self, name: &str) {
        self.property(name, &[]);
    }

    /// The finished blob, kept for the rest of the test run.
    pub fn finish(mut self) -> Fdt<'static> {
        self.word(END);
        const HEADER: usize = 40;
        const RESERVATIONS: usize = 16;
        let structure_start = HEADER + RESERVATIONS;
        let strings_start = structure_start + self.structure.len();
        let total = strings_start + self.strings.len();
        let mut blob = Vec::with_capacity(total);
        for word in [
            0xd00d_feed,
            total as u32,
            structure_start as u32,
            strings_start as u32,
            HEADER as u32,
            17,
            16,
            0,
            self.strings.len() as u32,
            self.structure.len() as u32,
        ] {
            blob.extend_from_slice(&u32::to_be_bytes(word));
        }
        blob.extend_from_slice(&[0; RESERVATIONS]);
        blob.extend_from_slice(&self.structure);
        blob.extend_from_slice(&self.strings);
        let blob: &'static [u8] = Box::leak(blob.into_boxed_slice());
        Fdt::new(blob).expect("the builder makes valid trees")
    }
}
