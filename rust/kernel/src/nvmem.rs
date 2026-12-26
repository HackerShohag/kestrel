// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2015 Srinivas Kandagatla <srinivas.kandagatla@linaro.org>
// Copyright (C) 2013 Maxime Ripard <maxime.ripard@free-electrons.com>

// Translated in part from Linux 7.3.5's drivers/nvmem/core.c, which is
// GPL-2.0.

//! Small non-volatile memories: fuses and EEPROMs that hold calibration
//! values and addresses.
//!
//! Linux's Rust crate has no nvmem API yet; this one is Kestrel's, shaped
//! like Linux's C one. A provider implements [`NvmemOps`] (the callbacks
//! of Linux's `struct nvmem_config`) and registers for its device tree
//! node ([`register`], `nvmem_register`), whose children are its cells:
//! `reg` gives a cell's bytes and `bits` a field in them. A consumer gets
//! a cell by its node's `nvmem-cells` and `nvmem-cell-names`
//! ([`NvmemCell::get`], `nvmem_cell_get`) and reads it. A cell whose
//! memory has not come makes the consumer wait (`EPROBE_DEFER`).
//!
//! There is no way to write: the only memory so far is a phone's fuses,
//! where a write cannot be undone. Also left out: keepout ranges, layouts
//! found by a parser, cell lookup tables, and the files in sysfs.

use rust_alloc::string::String;
use rust_alloc::sync::Arc;
use rust_alloc::vec;
use rust_alloc::vec::Vec;

use crate::device::Device;
use crate::device::property::{FwNode, NArgs};
use crate::error::{EEXIST, EINVAL, ENOENT, EPROBE_DEFER, ERANGE, Result};
use crate::pr_err;
use crate::str::CStr;

const BITS_PER_BYTE: u32 = 8;

/// What a memory does, the callbacks of Linux's `struct nvmem_config`.
pub trait NvmemOps: Send + Sync + 'static {
    /// Fill `val` with the bytes from `offset`; both are multiples of the
    /// word size.
    fn reg_read(&self, offset: u32, val: &mut [u8]) -> Result;
    /// Change what the device tree says about a cell to what the memory
    /// can do.
    fn fixup_dt_cell_info(&self, cell: &mut CellInfo) {
        let _ = cell;
    }
}

/// Where a cell is, Linux's `struct nvmem_cell_info`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CellInfo {
    /// The first byte.
    pub offset: u32,
    /// How many bytes the cell has.
    pub bytes: u32,
    /// The first bit in those bytes, if the cell is a bit field.
    pub bit_offset: u32,
    /// How many bits it has; 0 if it is whole bytes.
    pub nbits: u32,
}

/// A memory to register, Linux's `struct nvmem_config`.
pub struct Config {
    pub name: String,
    /// How many bytes it has.
    pub size: usize,
    /// What the start of every access is a multiple of.
    pub stride: u32,
    /// What the length of every access is a multiple of.
    pub word_size: u32,
    pub ops: Arc<dyn NvmemOps>,
}

/// Linux's `struct nvmem_cell_entry`.
struct Entry {
    /// The cell's node.
    path: String,
    info: CellInfo,
    /// The bytes to read: `info.bytes`, in whole words.
    raw_len: u32,
}

/// Linux's `struct nvmem_device`.
struct NvmemDevice {
    path: String,
    config: Config,
    cells: Vec<Entry>,
}

static DEVICES: kestrel_core::sync::SpinLock<Vec<Arc<NvmemDevice>>> =
    kestrel_core::sync::SpinLock::new(Vec::new());

impl NvmemDevice {
    /// `nvmem_cell_info_to_nvmem_cell_entry`: check a cell against what
    /// the memory can read.
    fn entry(&self, node: &FwNode, mut info: CellInfo) -> Result<Entry> {
        let word = self.config.word_size;
        if info.nbits != 0 {
            info.bytes = info
                .nbits
                .checked_add(info.bit_offset)
                .ok_or(EINVAL)?
                .div_ceil(BITS_PER_BYTE);
        }
        if !info.offset.is_multiple_of(self.config.stride) {
            pr_err!(
                "{}: cell {} unaligned to nvmem stride {}\n",
                self.config.name,
                node.display_name(),
                self.config.stride
            );
            return Err(EINVAL);
        }
        let raw_len = info.bytes.checked_next_multiple_of(word).ok_or(EINVAL)?;
        let end = info.offset.checked_add(raw_len).ok_or(EINVAL)? as usize;
        if raw_len == 0 || end > self.config.size.next_multiple_of(word as usize) {
            pr_err!(
                "{}: cell {} is outside the memory\n",
                self.config.name,
                node.display_name()
            );
            return Err(EINVAL);
        }
        Ok(Entry {
            path: String::from(node.path()),
            info,
            raw_len,
        })
    }

    /// `nvmem_add_cells_from_dt`: the children of `node` that have a
    /// `reg`.
    fn add_cells(&mut self, node: &FwNode) -> Result {
        for child in node.children() {
            if !child.property_present(c"reg") {
                continue;
            }
            let reg = cells(&child, c"reg")?;
            let &[offset, bytes, ..] = reg.as_slice() else {
                pr_err!("nvmem: invalid reg on {}\n", child.path());
                return Err(EINVAL);
            };
            let mut info = CellInfo {
                offset,
                bytes,
                bit_offset: 0,
                nbits: 0,
            };
            if child.property_present(c"bits")
                && let &[bit_offset, nbits] = cells(&child, c"bits")?.as_slice()
            {
                let bits = u64::from(bytes) * u64::from(BITS_PER_BYTE);
                if nbits == 0 || u64::from(bit_offset) + u64::from(nbits) > bits {
                    pr_err!("nvmem: invalid bits on {}\n", child.path());
                    return Err(EINVAL);
                }
                info.bit_offset = bit_offset;
                info.nbits = nbits;
            }
            self.config.ops.fixup_dt_cell_info(&mut info);
            let entry = self.entry(&child, info)?;
            self.cells.push(entry);
        }
        Ok(())
    }

    /// `__nvmem_cell_read`.
    fn read(&self, entry: &Entry) -> Result<Vec<u8>> {
        let mut raw = vec![0; entry.raw_len as usize];
        self.config.ops.reg_read(entry.info.offset, &mut raw)?;
        raw.truncate(entry.info.bytes as usize);
        if entry.info.nbits != 0 {
            shift_bits(&mut raw, entry.info.bit_offset, entry.info.nbits);
        }
        Ok(raw)
    }
}

fn cells(node: &FwNode, name: &CStr) -> Result<Vec<u32>> {
    let count = node.property_count_elem::<u32>(name)?;
    let values = node
        .property_read_array_vec::<u32>(name, count)?
        .optional()
        .ok_or(EINVAL)?;
    Ok(values.iter().copied().collect())
}

/// `nvmem_shift_read_buffer_in_place`: move the `nbits` bits from
/// `bit_offset` (little-endian) to the start of `bytes`, and clear the
/// rest.
fn shift_bits(bytes: &mut [u8], bit_offset: u32, nbits: u32) {
    let skip = (bit_offset / BITS_PER_BYTE) as usize;
    let shift = bit_offset % BITS_PER_BYTE;
    for at in 0..bytes.len() {
        let low = bytes.get(at + skip).copied().unwrap_or(0);
        let high = bytes.get(at + skip + 1).copied().unwrap_or(0);
        let wide = u16::from_le_bytes([low, high]) >> shift;
        let left = nbits.saturating_sub(at as u32 * BITS_PER_BYTE);
        let mask = if left >= BITS_PER_BYTE {
            0xff
        } else {
            (1u16 << left) - 1
        };
        bytes[at] = (wide & mask) as u8;
    }
}

/// A registered memory; dropping it takes the memory back
/// (`nvmem_unregister`). Cells consumers hold keep working as long as the
/// provider's operations do.
pub struct Registration {
    path: String,
}

impl Drop for Registration {
    fn drop(&mut self) {
        DEVICES.lock().retain(|device| device.path != self.path);
    }
}

/// Offer the memory at `node`, with the cells its children describe
/// (`nvmem_register`). They are the node's own children or, in newer
/// device trees, those of its `nvmem-layout`, if that is a
/// `fixed-layout`.
pub fn register(node: &FwNode, config: Config) -> Result<Registration> {
    if config.word_size == 0 || config.stride == 0 {
        return Err(EINVAL);
    }
    let mut device = NvmemDevice {
        path: String::from(node.path()),
        config,
        cells: Vec::new(),
    };
    device.add_cells(node)?;
    if let Some(layout) = node.get_child_by_name(c"nvmem-layout")
        && layout
            .property_match_string(c"compatible", c"fixed-layout")
            .is_ok()
    {
        device.add_cells(&layout)?;
    }
    let mut devices = DEVICES.lock();
    if devices.iter().any(|other| other.path == device.path) {
        return Err(EEXIST);
    }
    let path = device.path.clone();
    devices.push(Arc::new(device));
    Ok(Registration { path })
}

/// A cell a consumer holds, Linux's `struct nvmem_cell`.
pub struct NvmemCell {
    device: Arc<NvmemDevice>,
    index: usize,
}

impl NvmemCell {
    /// The cell of `dev` called `name` in `nvmem-cell-names` (or its
    /// first). `ENOENT` if it has none, `EPROBE_DEFER` while the memory
    /// has not come.
    pub fn get(dev: &Device, name: Option<&CStr>) -> Result<NvmemCell> {
        NvmemCell::of_get(dev.fwnode().ok_or(ENOENT)?, name)
    }

    /// The cell of `node` called `name` (`of_nvmem_cell_get`).
    pub fn of_get(node: &FwNode, name: Option<&CStr>) -> Result<NvmemCell> {
        let index = match name {
            Some(name) => node
                .property_match_string(c"nvmem-cell-names", name)
                .map_err(|_| ENOENT)?,
            None => 0,
        };
        // Cells here are whole values: `#nvmem-cell-cells`, for a cell
        // that holds several, is not supported.
        let reference = node
            .property_get_reference_args(c"nvmem-cells", NArgs::N(0), index as u32)
            .map_err(|_| ENOENT)?;
        let cell = reference.fwnode();
        let mut memory = cell.parent().ok_or(EINVAL)?;
        if memory.path().ends_with("/nvmem-layout") {
            memory = memory.parent().ok_or(EINVAL)?;
        }
        let devices = DEVICES.lock();
        let device = devices
            .iter()
            .find(|device| device.path == memory.path())
            .ok_or(EPROBE_DEFER)?;
        let index = device
            .cells
            .iter()
            .position(|entry| entry.path == cell.path())
            .ok_or(ENOENT)?;
        Ok(NvmemCell {
            device: device.clone(),
            index,
        })
    }

    /// The cell's bytes, a bit field shifted down to bit 0
    /// (`nvmem_cell_read`).
    pub fn read(&self) -> Result<Vec<u8>> {
        self.device.read(&self.device.cells[self.index])
    }

    /// The cell as a little-endian number of up to 32 bits
    /// (`nvmem_cell_read_variable_le_u32`).
    pub fn read_variable_le_u32(&self) -> Result<u32> {
        let mut bytes = self.read()?;
        let nbits = self.device.cells[self.index].info.nbits;
        if nbits != 0 {
            bytes.truncate(nbits.div_ceil(BITS_PER_BYTE) as usize);
        }
        if bytes.len() > 4 {
            return Err(ERANGE);
        }
        let mut value = [0; 4];
        value[..bytes.len()].copy_from_slice(&bytes);
        Ok(u32::from_le_bytes(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::FdtBuilder;

    /// A memory that holds `0x10, 0x11, ...` and, like the fuses, is read
    /// in words of four bytes.
    struct Counting;

    impl NvmemOps for Counting {
        fn reg_read(&self, offset: u32, val: &mut [u8]) -> Result {
            assert!(offset.is_multiple_of(4) && val.len().is_multiple_of(4));
            for (at, byte) in val.iter_mut().enumerate() {
                *byte = 0x10 + offset as u8 + at as u8;
            }
            Ok(())
        }
        fn fixup_dt_cell_info(&self, cell: &mut CellInfo) {
            let byte_offset = cell.offset % 4;
            cell.bit_offset += byte_offset * 8;
            cell.offset -= byte_offset;
            if byte_offset != 0 && cell.nbits == 0 {
                cell.nbits = cell.bytes * 8;
            }
        }
    }

    fn config(size: usize) -> Config {
        Config {
            name: String::from("fuses"),
            size,
            stride: 4,
            word_size: 4,
            ops: Arc::new(Counting),
        }
    }

    /// A memory called `name` with one cell, and a consumer of it.
    fn tree(name: &str, reg: &[u32], bits: &[u32], layout: bool) -> (FwNode, FwNode) {
        let mut tree = FdtBuilder::new();
        tree.begin("");
        tree.begin(name);
        if layout {
            tree.begin("nvmem-layout");
            tree.strings("compatible", &["fixed-layout"]);
        }
        tree.begin("trim");
        tree.cells("reg", reg);
        if !bits.is_empty() {
            tree.cells("bits", bits);
        }
        tree.cells("phandle", &[1]);
        tree.end();
        if layout {
            tree.end();
        }
        tree.end();
        tree.begin("consumer");
        tree.cells("nvmem-cells", &[1]);
        tree.strings("nvmem-cell-names", &["trim"]);
        tree.end();
        tree.end();
        let root = FwNode::root(tree.finish()).unwrap();
        let name = crate::str::CString::try_from_str(name).unwrap();
        (
            (*root.get_child_by_name(&name).unwrap()).clone(),
            (*root.get_child_by_name(c"consumer").unwrap()).clone(),
        )
    }

    #[test]
    fn a_bit_field_in_the_middle_of_a_word_is_read() {
        let (memory, consumer) = tree("fuse-a", &[0x7, 1], &[1, 4], false);
        // The memory has not come.
        assert_eq!(NvmemCell::of_get(&consumer, None).err(), Some(EPROBE_DEFER));
        let registration = register(&memory, config(0x20)).unwrap();
        assert_eq!(register(&memory, config(0x20)).err(), Some(EEXIST));
        let cell = NvmemCell::of_get(&consumer, Some(c"trim")).unwrap();
        // Byte 7 is 0x17: bits 1 to 4 are 0b1011.
        assert_eq!(cell.read().unwrap()[0], 0b1011);
        assert!(cell.read().unwrap()[1..].iter().all(|&byte| byte == 0));
        assert_eq!(cell.read_variable_le_u32(), Ok(0b1011));
        assert_eq!(
            NvmemCell::of_get(&consumer, Some(c"other")).err(),
            Some(ENOENT)
        );
        drop(registration);
        assert_eq!(NvmemCell::of_get(&consumer, None).err(), Some(EPROBE_DEFER));
    }

    #[test]
    fn whole_bytes_are_read_from_a_fixed_layout() {
        let (memory, consumer) = tree("fuse-b", &[0x5, 6], &[], true);
        let _registration = register(&memory, config(0x20)).unwrap();
        let cell = NvmemCell::of_get(&consumer, None).unwrap();
        assert_eq!(
            cell.read().unwrap()[..6],
            [0x15, 0x16, 0x17, 0x18, 0x19, 0x1a]
        );
        assert_eq!(cell.read_variable_le_u32(), Err(ERANGE));
    }

    #[test]
    fn cells_that_do_not_fit_are_refused() {
        for (name, reg, bits) in [
            ("fuse-c", &[0x20u32, 4][..], &[][..]),
            ("fuse-d", &[0x1c, 5], &[]),
            ("fuse-e", &[0xffff_fffc, 8], &[]),
            ("fuse-f", &[0, 0], &[]),
            ("fuse-g", &[0], &[]),
            ("fuse-h", &[0, 1], &[4, 5]),
            ("fuse-i", &[0, 1], &[0, 0]),
            ("fuse-j", &[0, 1], &[u32::MAX, 2]),
        ] {
            let (memory, _) = tree(name, reg, bits, false);
            assert_eq!(
                register(&memory, config(0x20)).err(),
                Some(EINVAL),
                "{name}"
            );
        }
    }

    #[test]
    fn bits_are_shifted_across_bytes() {
        let mut bytes = 0x1234_5678u32.to_le_bytes();
        shift_bits(&mut bytes, 12, 12);
        assert_eq!(u32::from_le_bytes(bytes), 0x345);
        let mut bytes = 0x1234_5678u32.to_le_bytes();
        shift_bits(&mut bytes, 0, 32);
        assert_eq!(u32::from_le_bytes(bytes), 0x1234_5678);
        let mut bytes = 0x1234_5678u32.to_le_bytes();
        shift_bits(&mut bytes, 27, 5);
        assert_eq!(u32::from_le_bytes(bytes), 0x1234_5678 >> 27);
    }
}
