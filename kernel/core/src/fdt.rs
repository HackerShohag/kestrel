// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Reading a flattened device tree.
//!
//! On ARM machines the boot loader describes the hardware with a device
//! tree blob: where memory is, which CPUs exist, where the interrupt
//! controller and the serial port live. This module reads such a blob in
//! place. It allocates nothing, because the first thing the kernel needs
//! from the tree is the memory map, before there is a heap.
//!
//! All parsing is bounds-checked byte-slice code. A malformed blob yields
//! `None` or an early end of iteration, never a panic. The module builds
//! for the host as well, where its tests run.

use core::str;

use kestrel_bootinfo::{MemoryKind, MemoryRegion};

const MAGIC: u32 = 0xD00D_FEED;
const BEGIN_NODE: u32 = 1;
const END_NODE: u32 = 2;
const PROPERTY: u32 = 3;
const NOP: u32 = 4;

fn be32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn be64(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_be_bytes(
        bytes.get(offset..offset + 8)?.try_into().ok()?,
    ))
}

/// A NUL-terminated string at the start of `bytes`.
fn c_str(bytes: &[u8]) -> Option<&str> {
    let end = bytes.iter().position(|&byte| byte == 0)?;
    str::from_utf8(&bytes[..end]).ok()
}

/// Total size of the blob that starts at `header`, if it is a device tree.
/// `header` needs to hold the first 8 bytes only.
pub fn blob_size(header: &[u8]) -> Option<usize> {
    (be32(header, 0)? == MAGIC)
        .then(|| be32(header, 4))?
        .map(|size| size as usize)
}

/// A device tree blob.
#[derive(Clone, Copy)]
pub struct Fdt<'a> {
    /// The structure block: the nodes and their properties.
    structure: &'a [u8],
    /// The strings block: property names.
    strings: &'a [u8],
    /// The memory reservation block and everything after it.
    reservations: &'a [u8],
}

/// One item of the structure block.
enum Token<'a> {
    Begin(&'a str),
    End,
    Property(&'a str, &'a [u8]),
}

impl<'a> Fdt<'a> {
    /// Whether `other` is this very tree, in the same memory: not one that
    /// happens to say the same.
    pub fn is_same(&self, other: &Fdt) -> bool {
        core::ptr::eq(self.structure, other.structure)
    }

    /// Wrap `data`, which must hold the whole blob.
    pub fn new(data: &'a [u8]) -> Option<Fdt<'a>> {
        let total = blob_size(data)?;
        let data = data.get(..total)?;
        let structure_start = be32(data, 8)? as usize;
        let strings_start = be32(data, 12)? as usize;
        let reservations_start = be32(data, 16)? as usize;
        let strings_size = be32(data, 32)? as usize;
        let structure_size = be32(data, 36)? as usize;
        Some(Fdt {
            structure: data.get(structure_start..structure_start.checked_add(structure_size)?)?,
            strings: data.get(strings_start..strings_start.checked_add(strings_size)?)?,
            reservations: data.get(reservations_start..)?,
        })
    }

    /// The token at `position` in the structure block and the position of
    /// the one after it. `None` at the end of the tree or on bad data.
    fn token(&self, mut position: usize) -> Option<(Token<'a>, usize)> {
        loop {
            let kind = be32(self.structure, position)?;
            position += 4;
            match kind {
                NOP => {}
                BEGIN_NODE => {
                    let name = c_str(self.structure.get(position..)?)?;
                    // The name and its terminator, padded to four bytes.
                    let next = position + (name.len() + 1).next_multiple_of(4);
                    return Some((Token::Begin(name), next));
                }
                END_NODE => return Some((Token::End, position)),
                PROPERTY => {
                    let len = be32(self.structure, position)? as usize;
                    let name = c_str(
                        self.strings
                            .get(be32(self.structure, position + 4)? as usize..)?,
                    )?;
                    let value = self
                        .structure
                        .get(position + 8..(position + 8).checked_add(len)?)?;
                    return Some((
                        Token::Property(name, value),
                        position + 8 + len.next_multiple_of(4),
                    ));
                }
                _ => return None,
            }
        }
    }

    /// The root node.
    pub fn root(&self) -> Option<Node<'a>> {
        match self.token(0)? {
            (Token::Begin(name), body) => Some(Node {
                fdt: *self,
                name,
                body,
                address_cells: 2,
                size_cells: 1,
            }),
            _ => None,
        }
    }

    /// The node at `path`, for example `/chosen` or `/soc/serial@a84000`.
    pub fn find(&self, path: &str) -> Option<Node<'a>> {
        let mut node = self.root()?;
        for part in path.split('/').filter(|part| !part.is_empty()) {
            node = node.children().find(|child| child.name == part)?;
        }
        Some(node)
    }

    /// Call `visit` for every node, parents before children, until it
    /// returns `false`.
    pub fn for_each(&self, visit: &mut dyn FnMut(Node<'a>) -> bool) {
        fn walk<'a>(node: Node<'a>, visit: &mut dyn FnMut(Node<'a>) -> bool) -> bool {
            visit(node) && node.children().all(|child| walk(child, visit))
        }
        if let Some(root) = self.root() {
            walk(root, visit);
        }
    }

    /// The first node whose `compatible` property lists `name`.
    pub fn compatible(&self, name: &str) -> Option<Node<'a>> {
        let mut found = None;
        self.for_each(&mut |node| {
            if node.is_compatible(name) {
                found = Some(node);
            }
            found.is_none()
        });
        found
    }

    /// The node with this `phandle`.
    pub fn by_phandle(&self, phandle: u32) -> Option<Node<'a>> {
        let mut found = None;
        self.for_each(&mut |node| {
            if node.u32("phandle") == Some(phandle) {
                found = Some(node);
            }
            found.is_none()
        });
        found
    }

    /// The (address, size) pairs of the memory reservation block: memory
    /// the firmware wants left alone.
    pub fn reservations(&self) -> impl Iterator<Item = (u64, u64)> + use<'a> {
        let block = self.reservations;
        (0..)
            .map(move |index| Some((be64(block, index * 16)?, be64(block, index * 16 + 8)?)))
            .map_while(|entry| entry.filter(|&(address, size)| address != 0 || size != 0))
    }
}

/// A node of the tree.
#[derive(Clone, Copy)]
pub struct Node<'a> {
    fdt: Fdt<'a>,
    name: &'a str,
    /// Position of the node's first property or child.
    body: usize,
    /// How many 32-bit cells an address and a size in this node's `reg`
    /// take. They are set by the node's parent.
    address_cells: u32,
    size_cells: u32,
}

impl<'a> Node<'a> {
    /// The node's name, including the unit address after `@` if any.
    pub fn name(&self) -> &'a str {
        self.name
    }

    /// The node's properties as (name, value) pairs.
    pub fn properties(&self) -> impl Iterator<Item = (&'a str, &'a [u8])> + use<'a> {
        let fdt = self.fdt;
        let mut position = self.body;
        core::iter::from_fn(move || match fdt.token(position)? {
            (Token::Property(name, value), next) => {
                position = next;
                Some((name, value))
            }
            _ => None,
        })
    }

    /// The value of property `name`.
    pub fn property(&self, name: &str) -> Option<&'a [u8]> {
        self.properties()
            .find(|(found, _)| *found == name)
            .map(|(_, value)| value)
    }

    /// How many cells an address takes in the address space this node is
    /// in: its parent's `#address-cells`. A bus node's `ranges` uses it for
    /// the parent's side of each entry.
    pub fn parent_address_cells(&self) -> u32 {
        self.address_cells
    }

    /// Property `name` as one 32-bit number.
    pub fn u32(&self, name: &str) -> Option<u32> {
        be32(self.property(name)?, 0)
    }

    /// Property `name` as a string.
    pub fn string(&self, name: &str) -> Option<&'a str> {
        c_str(self.property(name)?)
    }

    /// Property `name` as a sequence of 32-bit cells.
    pub fn cells(&self, name: &str) -> impl Iterator<Item = u32> + use<'a> {
        let value = self.property(name).unwrap_or(&[]);
        value
            .as_chunks::<4>()
            .0
            .iter()
            .map(|cell| u32::from_be_bytes(*cell))
    }

    /// Whether the node's `compatible` list contains `name`.
    pub fn is_compatible(&self, name: &str) -> bool {
        self.property("compatible").is_some_and(|list| {
            list.split(|&byte| byte == 0)
                .any(|entry| entry == name.as_bytes())
        })
    }

    /// Whether the node is usable: it has no `status`, or `okay`.
    pub fn is_enabled(&self) -> bool {
        self.string("status")
            .is_none_or(|status| status == "okay" || status == "ok")
    }

    /// The node's children.
    pub fn children(&self) -> impl Iterator<Item = Node<'a>> + use<'a> {
        let fdt = self.fdt;
        // Addresses in the children are sized by this node's cell counts.
        let address_cells = self.u32("#address-cells").unwrap_or(2);
        let size_cells = self.u32("#size-cells").unwrap_or(1);
        let mut position = self.body;
        core::iter::from_fn(move || {
            loop {
                match fdt.token(position)? {
                    (Token::Property(..), next) => position = next,
                    (Token::End, _) => return None,
                    (Token::Begin(name), body) => {
                        // Skip to the end of this child for the next call.
                        let mut depth = 1;
                        let mut cursor = body;
                        while depth > 0 {
                            let (token, next) = fdt.token(cursor)?;
                            match token {
                                Token::Begin(_) => depth += 1,
                                Token::End => depth -= 1,
                                Token::Property(..) => {}
                            }
                            cursor = next;
                        }
                        position = cursor;
                        return Some(Node {
                            fdt,
                            name,
                            body,
                            address_cells,
                            size_cells,
                        });
                    }
                }
            }
        })
    }

    /// The node's `reg` property as (address, size) pairs.
    pub fn reg(&self) -> impl Iterator<Item = (u64, u64)> + use<'a> {
        let (address_cells, size_cells) = (self.address_cells as usize, self.size_cells as usize);
        let value = self.property("reg").unwrap_or(&[]);
        let number = |cells: &[u8]| {
            cells.as_chunks::<4>().0.iter().fold(0u64, |sum, cell| {
                sum << 32 | u32::from_be_bytes(*cell) as u64
            })
        };
        // Cell counts above two do not occur for addresses the kernel uses.
        let entry = 4 * (address_cells + size_cells);
        value
            .chunks_exact(entry.max(4))
            .filter(move |_| (1..=2).contains(&address_cells) && size_cells <= 2)
            .map(move |chunk| {
                (
                    number(&chunk[..4 * address_cells]),
                    number(&chunk[4 * address_cells..]),
                )
            })
    }
}

/// Collects ranges of RAM and what they are used for into a memory map.
struct MapBuilder<'a> {
    regions: &'a mut [MemoryRegion],
    count: usize,
}

impl MapBuilder<'_> {
    fn push(&mut self, start: u64, end: u64, kind: MemoryKind) -> Option<()> {
        *self.regions.get_mut(self.count)? = MemoryRegion {
            start,
            len: end - start,
            kind,
            reserved: 0,
        };
        self.count += 1;
        Some(())
    }

    /// Add `len` bytes of free RAM at `start`, trimmed to whole pages. A
    /// range that overlaps one already added is ignored.
    fn add_ram(&mut self, start: u64, len: u64) -> Option<()> {
        let end = start.saturating_add(len) & !PAGE_MASK;
        let start = start.checked_add(PAGE_MASK)? & !PAGE_MASK;
        let overlaps = self.regions[..self.count]
            .iter()
            .any(|region| region.start < end && start < region.end());
        if start >= end || overlaps {
            return Some(());
        }
        self.push(start, end, MemoryKind::USABLE)
    }

    /// Give the RAM inside `len` bytes at `start`, widened to whole
    /// pages, the use `kind`.
    fn mark(&mut self, start: u64, len: u64, kind: MemoryKind) -> Option<()> {
        let end = start.saturating_add(len).saturating_add(PAGE_MASK) & !PAGE_MASK;
        let start = start & !PAGE_MASK;
        // Pieces split off below are appended; they lie outside the range
        // and are skipped when the loop reaches them.
        let mut index = 0;
        while index < self.count {
            let region = self.regions[index];
            index += 1;
            if region.kind == kind || region.end() <= start || end <= region.start {
                continue;
            }
            let (from, to) = (region.start.max(start), region.end().min(end));
            self.regions[index - 1] = MemoryRegion {
                start: from,
                len: to - from,
                kind,
                reserved: 0,
            };
            if region.start < from {
                self.push(region.start, from, region.kind)?;
            }
            if to < region.end() {
                self.push(to, region.end(), region.kind)?;
            }
        }
        Some(())
    }

    /// Sort the map and merge neighbours of the same kind. Returns the
    /// number of regions.
    fn finish(self) -> usize {
        let regions = &mut self.regions[..self.count];
        regions.sort_unstable_by_key(|region| region.start);
        let mut kept = 0;
        for index in 0..regions.len() {
            let region = regions[index];
            if kept > 0
                && regions[kept - 1].kind == region.kind
                && regions[kept - 1].end() == region.start
            {
                regions[kept - 1].len += region.len;
            } else {
                regions[kept] = region;
                kept += 1;
            }
        }
        kept
    }
}

const PAGE_MASK: u64 = crate::mm::PAGE_SIZE as u64 - 1;

/// Build the boot memory map from a device tree: the RAM its `memory`
/// nodes list is usable, except what the tree reserves (the reservation
/// block and the `/reserved-memory` nodes with a fixed place) and except
/// the ranges in `loaded`, (start, length) pairs that hold what the boot
/// loader put into memory. Empty pairs are skipped.
///
/// The map is written to `regions`, sorted and without overlaps. Returns
/// the number of entries, or `None` if `regions` is too small.
pub fn memory_map(
    tree: &Fdt<'_>,
    loaded: &[(u64, u64)],
    regions: &mut [MemoryRegion],
) -> Option<usize> {
    let mut map = MapBuilder { regions, count: 0 };
    let root = tree.root()?;
    let memory = root
        .children()
        .filter(|node| node.string("device_type") == Some("memory") && node.is_enabled());
    for (start, len) in memory.flat_map(|node| node.reg()) {
        map.add_ram(start, len)?;
    }
    for (start, len) in tree.reservations() {
        map.mark(start, len, MemoryKind::RESERVED)?;
    }
    let reserved = tree.find("/reserved-memory");
    for (start, len) in reserved
        .iter()
        .flat_map(|node| node.children())
        .flat_map(|node| node.reg())
    {
        map.mark(start, len, MemoryKind::RESERVED)?;
    }
    for &(start, len) in loaded.iter().filter(|(_, len)| *len > 0) {
        map.mark(start, len, MemoryKind::LOADER)?;
    }
    Some(map.finish())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Builds device tree blobs for tests.
    #[derive(Default)]
    pub(crate) struct Builder {
        structure: Vec<u8>,
        strings: Vec<u8>,
        reservations: Vec<(u64, u64)>,
    }

    impl Builder {
        pub(crate) fn begin(&mut self, name: &str) -> &mut Self {
            self.structure.extend_from_slice(&BEGIN_NODE.to_be_bytes());
            self.structure.extend_from_slice(name.as_bytes());
            self.structure.push(0);
            self.pad();
            self
        }

        pub(crate) fn end(&mut self) -> &mut Self {
            self.structure.extend_from_slice(&END_NODE.to_be_bytes());
            self
        }

        fn pad(&mut self) {
            while !self.structure.len().is_multiple_of(4) {
                self.structure.push(0);
            }
        }

        pub(crate) fn bytes(&mut self, name: &str, value: &[u8]) -> &mut Self {
            let offset = self.strings.len() as u32;
            self.strings.extend_from_slice(name.as_bytes());
            self.strings.push(0);
            self.structure.extend_from_slice(&PROPERTY.to_be_bytes());
            self.structure
                .extend_from_slice(&(value.len() as u32).to_be_bytes());
            self.structure.extend_from_slice(&offset.to_be_bytes());
            self.structure.extend_from_slice(value);
            self.pad();
            self
        }

        pub(crate) fn cells(&mut self, name: &str, cells: &[u32]) -> &mut Self {
            let value: Vec<u8> = cells.iter().flat_map(|cell| cell.to_be_bytes()).collect();
            self.bytes(name, &value)
        }

        pub(crate) fn text(&mut self, name: &str, value: &str) -> &mut Self {
            let mut bytes = value.as_bytes().to_vec();
            bytes.push(0);
            self.bytes(name, &bytes)
        }

        /// A `compatible` list.
        pub(crate) fn compatible(&mut self, names: &[&str]) -> &mut Self {
            let value: Vec<u8> = names
                .iter()
                .flat_map(|name| name.bytes().chain([0]))
                .collect();
            self.bytes("compatible", &value)
        }

        pub(crate) fn reserve(&mut self, address: u64, size: u64) -> &mut Self {
            self.reservations.push((address, size));
            self
        }

        pub(crate) fn finish(&mut self) -> Vec<u8> {
            self.structure.extend_from_slice(&9u32.to_be_bytes());
            let reservations_start = 40;
            let structure_start = reservations_start + 16 * (self.reservations.len() + 1);
            let strings_start = structure_start + self.structure.len();
            let total = strings_start + self.strings.len();
            let mut blob = Vec::new();
            for field in [
                MAGIC,
                total as u32,
                structure_start as u32,
                strings_start as u32,
                reservations_start as u32,
                17,
                16,
                0,
                self.strings.len() as u32,
                self.structure.len() as u32,
            ] {
                blob.extend_from_slice(&field.to_be_bytes());
            }
            for (address, size) in self.reservations.iter().chain(&[(0, 0)]) {
                blob.extend_from_slice(&address.to_be_bytes());
                blob.extend_from_slice(&size.to_be_bytes());
            }
            blob.extend_from_slice(&self.structure);
            blob.extend_from_slice(&self.strings);
            blob
        }
    }

    /// A small machine in the shape of the ones the kernel runs on.
    pub(crate) fn sample() -> Vec<u8> {
        let mut tree = Builder::default();
        tree.reserve(0x8000_0000, 0x1_0000);
        tree.begin("")
            .cells("#address-cells", &[2])
            .cells("#size-cells", &[2])
            .compatible(&["vendor,board", "vendor,chip"])
            .text("model", "Test Board");
        tree.begin("chosen")
            .text("bootargs", "console=ttyAMA0 quiet")
            .text("stdout-path", "/soc/serial@9000000")
            .end();
        tree.begin("memory@40000000")
            .text("device_type", "memory")
            .cells(
                "reg",
                &[0, 0x4000_0000, 0, 0x2000_0000, 1, 0, 0, 0x8000_0000],
            )
            .end();
        tree.begin("cpus")
            .cells("#address-cells", &[1])
            .cells("#size-cells", &[0]);
        for cpu in 0..4 {
            tree.begin(&format!("cpu@{cpu}"))
                .text("device_type", "cpu")
                .cells("reg", &[cpu])
                .text("enable-method", "psci")
                .end();
        }
        tree.end();
        tree.begin("soc")
            .cells("#address-cells", &[1])
            .cells("#size-cells", &[1]);
        tree.begin("interrupt-controller@8000000")
            .compatible(&["arm,gic-v3"])
            .cells("phandle", &[7])
            .cells("reg", &[0x800_0000, 0x1_0000, 0x80A_0000, 0xF6_0000])
            .end();
        tree.begin("serial@9000000")
            .compatible(&["arm,pl011", "arm,primecell"])
            .cells("reg", &[0x900_0000, 0x1000])
            .cells("interrupts", &[0, 1, 4])
            .cells("interrupt-parent", &[7])
            .end();
        tree.begin("serial@a000000")
            .compatible(&["arm,pl011"])
            .text("status", "disabled")
            .cells("reg", &[0xA00_0000, 0x1000])
            .end();
        tree.end();
        tree.end();
        tree.finish()
    }

    #[test]
    fn reads_nodes_and_properties() {
        let blob = sample();
        let fdt = Fdt::new(&blob).unwrap();
        let root = fdt.root().unwrap();
        assert_eq!(root.name(), "");
        assert_eq!(root.string("model"), Some("Test Board"));
        assert!(root.is_compatible("vendor,chip") && !root.is_compatible("vendor"));
        let names: Vec<&str> = root.children().map(|child| child.name()).collect();
        assert_eq!(names, ["chosen", "memory@40000000", "cpus", "soc"]);

        let chosen = fdt.find("/chosen").unwrap();
        assert_eq!(chosen.string("bootargs"), Some("console=ttyAMA0 quiet"));
        assert!(chosen.property("missing").is_none());
        assert!(fdt.find("/nothing/here").is_none());
        assert_eq!(fdt.find("/cpus").unwrap().children().count(), 4);
        assert_eq!(
            fdt.reservations().collect::<Vec<_>>(),
            [(0x8000_0000, 0x1_0000)]
        );
    }

    #[test]
    fn decodes_reg_with_the_parents_cell_sizes() {
        let blob = sample();
        let fdt = Fdt::new(&blob).unwrap();
        // Two cells each under the root.
        let memory: Vec<_> = fdt.find("/memory@40000000").unwrap().reg().collect();
        assert_eq!(
            memory,
            [(0x4000_0000, 0x2000_0000), (0x1_0000_0000, 0x8000_0000)]
        );
        // One cell each under /soc.
        let gic = fdt.compatible("arm,gic-v3").unwrap();
        assert_eq!(
            gic.reg().collect::<Vec<_>>(),
            [(0x800_0000, 0x1_0000), (0x80A_0000, 0xF6_0000)]
        );
        // One address cell, no size, under /cpus.
        let cpus: Vec<_> = fdt
            .find("/cpus")
            .unwrap()
            .children()
            .flat_map(|cpu| cpu.reg())
            .collect();
        assert_eq!(cpus, [(0, 0), (1, 0), (2, 0), (3, 0)]);
    }

    #[test]
    fn finds_by_compatible_phandle_and_status() {
        let blob = sample();
        let fdt = Fdt::new(&blob).unwrap();
        let serial = fdt.compatible("arm,pl011").unwrap();
        assert_eq!(serial.name(), "serial@9000000");
        assert!(serial.is_enabled());
        assert_eq!(serial.cells("interrupts").collect::<Vec<_>>(), [0, 1, 4]);
        let parent = fdt
            .by_phandle(serial.u32("interrupt-parent").unwrap())
            .unwrap();
        assert_eq!(parent.name(), "interrupt-controller@8000000");
        assert!(!fdt.find("/soc/serial@a000000").unwrap().is_enabled());
        assert!(fdt.compatible("no,such-device").is_none());
        let mut count = 0;
        fdt.for_each(&mut |_| {
            count += 1;
            true
        });
        assert_eq!(count, 12);
    }

    #[test]
    fn damaged_blobs_do_not_panic() {
        let blob = sample();
        assert!(Fdt::new(&blob[..20]).is_none());
        assert!(Fdt::new(&[0u8; 64]).is_none());
        // Every truncation, and every single corrupted byte, must be
        // survivable: the answers may be wrong, the walk must end.
        for len in (0..blob.len()).step_by(7) {
            if let Some(fdt) = Fdt::new(&blob[..len]) {
                fdt.for_each(&mut |node| node.reg().count() < usize::MAX);
            }
        }
        for position in (0..blob.len()).step_by(3) {
            let mut damaged = blob.clone();
            damaged[position] ^= 0xFF;
            if let Some(fdt) = Fdt::new(&damaged) {
                let mut seen = 0;
                fdt.for_each(&mut |node| {
                    seen += 1 + node.properties().count() + node.reg().count();
                    seen < 100_000
                });
                let _ = fdt.reservations().take(1000).count();
            }
        }
    }

    #[test]
    fn builds_a_memory_map() {
        let mut tree = Builder::default();
        tree.reserve(0x4010_0000, 0x1000);
        tree.begin("")
            .cells("#address-cells", &[2])
            .cells("#size-cells", &[2]);
        tree.begin("memory@40000000")
            .text("device_type", "memory")
            .cells(
                "reg",
                &[
                    0,
                    0x4000_0000,
                    0,
                    0x1000_0000,
                    0,
                    0x8000_0000,
                    0,
                    0x100_0800,
                ],
            )
            .end();
        tree.begin("reserved-memory")
            .cells("#address-cells", &[2])
            .cells("#size-cells", &[2]);
        // Straddles the end of the first bank, and one byte into a page.
        tree.begin("firmware@4ff00000")
            .cells("reg", &[0, 0x4FF0_0000, 0, 0x20_0000])
            .end();
        tree.begin("framebuffer@80001000")
            .cells("reg", &[0, 0x8000_1000, 0, 1])
            .end();
        // No fixed place: nothing to reserve.
        tree.begin("pool").cells("size", &[0, 0x10_0000]).end();
        tree.end();
        tree.end();
        let blob = tree.finish();
        let tree = Fdt::new(&blob).unwrap();

        let mut regions = [MemoryRegion {
            start: 0,
            len: 0,
            kind: MemoryKind::RESERVED,
            reserved: 0,
        }; 16];
        let loaded = [(0x4008_0000, 0x12_3456), (0, 0), (0x4800_0000, 0x2000)];
        let count = memory_map(&tree, &loaded, &mut regions).unwrap();
        let map: Vec<(u64, u64, MemoryKind)> = regions[..count]
            .iter()
            .map(|region| (region.start, region.end(), region.kind))
            .collect();
        assert_eq!(
            map,
            [
                (0x4000_0000, 0x4008_0000, MemoryKind::USABLE),
                // The page the reservation block names lies inside the
                // image, and the image wins.
                (0x4008_0000, 0x401A_4000, MemoryKind::LOADER),
                (0x401A_4000, 0x4800_0000, MemoryKind::USABLE),
                (0x4800_0000, 0x4800_2000, MemoryKind::LOADER),
                (0x4800_2000, 0x4FF0_0000, MemoryKind::USABLE),
                (0x4FF0_0000, 0x5000_0000, MemoryKind::RESERVED),
                (0x8000_0000, 0x8000_1000, MemoryKind::USABLE),
                (0x8000_1000, 0x8000_2000, MemoryKind::RESERVED),
                // The second bank ends in the middle of a page.
                (0x8000_2000, 0x8100_0000, MemoryKind::USABLE),
            ]
        );

        // Too little room is reported, not overrun.
        assert!(memory_map(&tree, &loaded, &mut regions[..3]).is_none());
    }
}
