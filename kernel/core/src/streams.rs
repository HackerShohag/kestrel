// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! IOMMU streams as the device tree names them: a device's `iommus`
//! lists, for each IOMMU it reaches memory through, the stream identifiers
//! its requests carry. Pure parsing and matching, for `dma`.

use alloc::vec::Vec;

use crate::fdt::{Fdt, Node};

/// Requests whose stream identifier equals `id` in every bit that `mask`
/// leaves clear: one `iommus` entry.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Stream {
    pub id: u16,
    pub mask: u16,
}

impl Stream {
    /// Whether some stream identifier matches both.
    pub fn overlaps(self, other: Stream) -> bool {
        (self.id ^ other.id) & !(self.mask | other.mask) == 0
    }
}

/// The streams that `node`'s `iommus` names on the IOMMU whose phandle is
/// `iommu`, each specifier as long as its IOMMU's `#iommu-cells` says (one
/// cell: no mask). `None` if the property is malformed or names a stream
/// identifier wider than 16 bits.
pub(crate) fn streams_of(tree: &Fdt, node: &Node, iommu: u32) -> Option<Vec<Stream>> {
    let cells: Vec<u32> = node.cells("iommus").collect();
    let mut streams = Vec::new();
    let mut at = 0;
    while at < cells.len() {
        let phandle = cells[at];
        let count = tree.by_phandle(phandle)?.u32("#iommu-cells")? as usize;
        let specifier = cells.get(at + 1..at + 1 + count)?;
        at += 1 + count;
        if phandle != iommu {
            continue;
        }
        let (id, mask) = match *specifier {
            [id] => (id, 0),
            [id, mask] => (id, mask),
            _ => return None,
        };
        streams.push(Stream {
            id: u16::try_from(id).ok()?,
            mask: u16::try_from(mask).ok()?,
        });
    }
    Some(streams)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fdt::tests::Builder;
    use alloc::vec;

    #[test]
    fn streams_overlap_where_their_masks_allow() {
        let stream = |id, mask| Stream { id, mask };
        assert!(stream(0x740, 0).overlaps(stream(0x740, 0)));
        assert!(!stream(0x740, 0).overlaps(stream(0x760, 0)));
        // The display's 0x880 covers 0x880 to 0x888 in bit 3.
        assert!(stream(0x880, 0x8).overlaps(stream(0x888, 0)));
        assert!(!stream(0x880, 0x8).overlaps(stream(0x881, 0)));
        assert!(stream(0x704, 0x1).overlaps(stream(0x705, 0)));
        assert!(stream(0x100, 0xf).overlaps(stream(0x10f, 0x0)));
        assert!(!stream(0x100, 0xf).overlaps(stream(0x110, 0x0)));
    }

    #[test]
    fn iommus_names_streams_on_each_iommu() {
        let mut tree = Builder::default();
        tree.begin("");
        tree.begin("smmu")
            .cells("#iommu-cells", &[2])
            .cells("phandle", &[1]);
        tree.end();
        tree.begin("other")
            .cells("#iommu-cells", &[1])
            .cells("phandle", &[2]);
        tree.end();
        tree.begin("device")
            .cells("iommus", &[1, 0x880, 0x8, 2, 7, 1, 0xc80, 0x8]);
        tree.end();
        tree.begin("wide").cells("iommus", &[1, 0x10000, 0]);
        tree.end();
        tree.begin("short").cells("iommus", &[1, 0x740]);
        tree.end();
        tree.begin("dangling").cells("iommus", &[9, 1]);
        tree.end();
        tree.end();
        let blob = tree.finish();
        let tree = Fdt::new(&blob).unwrap();
        let streams = |path: &str, iommu| streams_of(&tree, &tree.find(path).unwrap(), iommu);
        assert_eq!(
            streams("/device", 1),
            Some(vec![
                Stream {
                    id: 0x880,
                    mask: 0x8
                },
                Stream {
                    id: 0xc80,
                    mask: 0x8
                }
            ])
        );
        assert_eq!(streams("/device", 2), Some(vec![Stream { id: 7, mask: 0 }]));
        assert_eq!(streams("/device", 3), Some(Vec::new()));
        assert_eq!(streams("/wide", 1), None);
        assert_eq!(streams("/short", 1), None);
        assert_eq!(streams("/dangling", 1), None);
    }
}
