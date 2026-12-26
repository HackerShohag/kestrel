// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2012 Google, Inc.
//
// Translated from Linux 7.3.5's fs/pstore/ram_core.c (GPL-2.0), onto
// kestrel-rfl.

//! A log in a range of RAM that a restart leaves alone, laid out as Linux
//! lays it out, so that either kernel reads what the other left: a header
//! (signature, where the oldest byte is, how many there are), the bytes,
//! then Reed-Solomon parity for each 128 of them and for the header.
//!
//! What differs from Linux: writers take no lock, not even against each
//! other, because the panic path must never wait here. The header's numbers
//! move with atomic operations, and two writers at once can at worst spoil
//! the parity of a block. The data is kept in ordinary memory as well, so
//! that computing a parity does not read the slow write-combining mapping.

use core::sync::atomic::{AtomicU8, AtomicU32, Ordering};

use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::io::{Io, mem::DevresIoMem};
use kernel::prelude::*;

use crate::reed_solomon::{ROOTS, RsControl};

/// "DBGC"
const PERSISTENT_RAM_SIG: u32 = 0x4347_4244;
/// The signature, the start and the size.
const HEADER: usize = 12;
/// How much data shares one parity (Linux's default `block_size`).
const ECC_BLOCK: usize = 128;
/// x**8 + x**4 + x**3 + x**2 + 1
const ECC_POLY: u32 = 0x11d;

/// What the boot before left.
pub struct OldLog {
    pub text: Vec<u8>,
    pub corrected_bytes: usize,
    pub bad_blocks: usize,
}

/// One zone of the memory (`struct persistent_ram_zone`).
pub struct PersistentRamZone {
    memory: Arc<DevresIoMem>,
    /// Where the zone starts in `memory`.
    base: usize,
    start: AtomicU32,
    size: AtomicU32,
    sig: u32,
    /// The data as last written.
    shadow: Vec<AtomicU8>,
    ecc: Option<RsControl>,
    /// How many blocks the data has room for in the parity area.
    ecc_blocks: usize,
}

fn load(memory: &DevresIoMem, at: usize, out: &mut [u8]) -> Result {
    let io = memory.try_access().ok_or(ENXIO)?;
    // Whole words where they are aligned: every read is a bus transaction.
    let mut done = 0;
    while done < out.len() {
        if (at + done).is_multiple_of(4) && out.len() - done >= 4 {
            let word = (&*io).try_read32(at + done)?;
            out[done..done + 4].copy_from_slice(&word.to_le_bytes());
            done += 4;
        } else {
            out[done] = (&*io).try_read8(at + done)?;
            done += 1;
        }
    }
    Ok(())
}

impl PersistentRamZone {
    /// The zone of `len` bytes at `base` in `memory`, and what was logged
    /// there before (`persistent_ram_new` with `PRZ_FLAG_ZAP_OLD`: the zone
    /// starts empty). `ecc_size` is 0 for none, or [`ROOTS`].
    pub fn new(
        memory: Arc<DevresIoMem>,
        base: usize,
        len: usize,
        sig: u32,
        ecc_size: usize,
    ) -> Result<(PersistentRamZone, Option<OldLog>)> {
        let mut data_len = len.checked_sub(HEADER).ok_or(EINVAL)?;
        let (mut ecc, mut ecc_blocks) = (None, 0);
        if ecc_size != 0 {
            if ecc_size != ROOTS {
                pr_err!("invalid ecc_size {}\n", ecc_size);
                return Err(EINVAL);
            }
            ecc_blocks = data_len
                .checked_sub(ROOTS)
                .ok_or(EINVAL)?
                .div_ceil(ECC_BLOCK + ROOTS);
            let total = (ecc_blocks + 1) * ROOTS;
            data_len = data_len
                .checked_sub(total)
                .filter(|&len| len > 0)
                .ok_or(EINVAL)?;
            ecc = Some(RsControl::new(ECC_POLY).ok_or(EINVAL)?);
        }
        let mut shadow = Vec::new();
        shadow.try_reserve_exact(data_len).map_err(|_| ENOMEM)?;
        // What is there, also where nobody wrote yet: a block's parity is
        // that of all its bytes.
        let mut chunk = [0; 256];
        while shadow.len() < data_len {
            let chunk = &mut chunk[..(data_len - shadow.len()).min(256)];
            load(&memory, base + HEADER + shadow.len(), chunk)?;
            shadow.extend(chunk.iter().map(|&byte| AtomicU8::new(byte)));
        }
        let zone = PersistentRamZone {
            memory,
            base,
            start: AtomicU32::new(0),
            size: AtomicU32::new(0),
            sig: sig ^ PERSISTENT_RAM_SIG,
            shadow,
            ecc,
            ecc_blocks,
        };
        let old = zone.save_old()?;
        zone.zap();
        Ok((zone, old))
    }

    /// How many bytes of log fit.
    pub fn buffer_size(&self) -> usize {
        self.shadow.len()
    }

    /// Where the parity of block `block` is; the one after the last is the
    /// header's.
    fn parity_at(&self, block: usize) -> usize {
        self.base + HEADER + self.shadow.len() + block * ROOTS
    }

    /// Read `out` at `at`, repaired with the parity of `block`
    /// (`persistent_ram_decode_rs8`). `Err(())` if it is beyond repair.
    fn load_checked(&self, at: usize, out: &mut [u8], block: usize) -> Result<Result<usize, ()>> {
        load(&self.memory, at, out)?;
        let Some(ecc) = &self.ecc else {
            return Ok(Ok(0));
        };
        let mut parity = [0; ROOTS];
        load(&self.memory, self.parity_at(block), &mut parity)?;
        Ok(ecc.decode(out, &mut parity).map_err(|_| ()))
    }

    /// What is in the zone (`persistent_ram_post_init` and
    /// `persistent_ram_save_old`).
    fn save_old(&self) -> Result<Option<OldLog>> {
        let (mut corrected_bytes, mut bad_blocks) = (0, 0);
        let mut count = |outcome: Result<usize, ()>| match outcome {
            Ok(corrected) => corrected_bytes += corrected,
            Err(()) => bad_blocks += 1,
        };
        let mut header = [0; HEADER];
        count(self.load_checked(self.base, &mut header, self.ecc_blocks)?);
        let word =
            |at: usize| u32::from_le_bytes(header[at..at + 4].try_into().expect("four bytes"));
        let (sig, start, size) = (word(0), word(4) as usize, word(8) as usize);
        if sig != self.sig {
            pr_info!("no valid data in buffer (sig = {:#010x})\n", sig);
            return Ok(None);
        }
        if size == 0 {
            return Ok(None);
        }
        if size > self.buffer_size() || start > size {
            pr_info!(
                "found existing invalid buffer, size {}, start {}\n",
                size,
                start
            );
            return Ok(None);
        }
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(self.buffer_size())
            .map_err(|_| ENOMEM)?;
        // Whole blocks, as the parity is of whole blocks.
        bytes.resize(size.next_multiple_of(ECC_BLOCK).min(self.buffer_size()), 0);
        for (block, bytes) in bytes.chunks_mut(ECC_BLOCK).enumerate() {
            let at = self.base + HEADER + block * ECC_BLOCK;
            count(self.load_checked(at, bytes, block)?);
        }
        bytes.truncate(size);
        bytes.rotate_left(start % size);
        Ok(Some(OldLog {
            text: bytes,
            corrected_bytes,
            bad_blocks,
        }))
    }

    /// Empty the zone (`persistent_ram_zap`).
    fn zap(&self) {
        self.start.store(0, Ordering::Relaxed);
        self.size.store(0, Ordering::Relaxed);
        if let Some(io) = self.memory.try_access() {
            let _ = (&*io).try_write32(self.sig, self.base);
        }
        self.update_header();
    }

    fn store(&self, at: usize, bytes: &[u8]) {
        if let Some(io) = self.memory.try_access() {
            for (offset, &byte) in bytes.iter().enumerate() {
                let _ = (&*io).try_write8(byte, at + offset);
            }
        }
    }

    /// Write the header and its parity
    /// (`persistent_ram_update_header_ecc`).
    fn update_header(&self) {
        let mut header = [0; HEADER];
        header[0..4].copy_from_slice(&self.sig.to_le_bytes());
        header[4..8].copy_from_slice(&self.start.load(Ordering::Relaxed).to_le_bytes());
        header[8..12].copy_from_slice(&self.size.load(Ordering::Relaxed).to_le_bytes());
        self.store(self.base, &header);
        if let Some(ecc) = &self.ecc {
            self.store(self.parity_at(self.ecc_blocks), &ecc.encode(header));
        }
    }

    /// Write `bytes` at `start`, where they fit, and the parity of the
    /// blocks they are in (`persistent_ram_update`).
    fn update(&self, start: usize, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        for (shadow, &byte) in self.shadow[start..].iter().zip(bytes) {
            shadow.store(byte, Ordering::Relaxed);
        }
        self.store(self.base + HEADER + start, bytes);
        let Some(ecc) = &self.ecc else {
            return;
        };
        for block in start / ECC_BLOCK..=(start + bytes.len() - 1) / ECC_BLOCK {
            let data = self.shadow[block * ECC_BLOCK..].iter().take(ECC_BLOCK);
            let parity = ecc.encode(data.map(|byte| byte.load(Ordering::Relaxed)));
            self.store(self.parity_at(block), &parity);
        }
    }

    /// Add `bytes` to the log, over the oldest if it is full
    /// (`persistent_ram_write`). From any context.
    pub fn write(&self, bytes: &[u8]) {
        let room = self.buffer_size();
        let bytes = &bytes[bytes.len().saturating_sub(room)..];
        let count = bytes.len();
        let add = |size: u32| Some((size as usize + count).min(room) as u32);
        let _ = self
            .size
            .try_update(Ordering::Relaxed, Ordering::Relaxed, add);
        let advance = |start: u32| Some(((start as usize + count) % room) as u32);
        let start = self
            .start
            .try_update(Ordering::Relaxed, Ordering::Relaxed, advance)
            .unwrap_or(0) as usize;
        let (first, rest) = bytes.split_at(count.min(room - start));
        self.update(start, first);
        self.update(0, rest);
        self.update_header();
    }
}
