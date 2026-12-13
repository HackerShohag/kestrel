// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests of UFS storage: QEMU's UFS controller, whose disk image
//! `cargo xtask` writes afresh for every run (tools/xtask/src/gpt.rs).

use alloc::string::String;
use alloc::vec;

use kestrel_blk::{BLOCK_SIZE, Disk, genhd};

/// What partition `kestrel-data` starts with.
const MAGIC: &[u8; 16] = b"KESTREL-UFS-TEST";
/// Where `kestrel-scratch` starts on the disk, in 4096-byte blocks.
const SCRATCH_START: u64 = 272;

fn error(what: &'static str) -> impl Fn(kestrel_vfs::Errno) -> String {
    move |error| alloc::format!("{what}: {error:?}")
}

/// QEMU's UFS disk comes up as a SCSI disk with its GPT partitions; the
/// data partition reads back what xtask wrote, and the scratch partition
/// keeps what is written to it, as seen through the partition and
/// through the whole disk.
pub fn qemus_disk_reads_writes_and_has_partitions() -> Result<(), String> {
    if kestrel_core::pci::find(0x1b36, 0x0013).is_none() {
        kestrel_core::kprintln!("        (no UFS controller on this machine; not exercised)");
        return Ok(());
    }
    let entries = genhd::disks();
    let partition = |name: &str| {
        entries
            .iter()
            .find(|entry| entry.partition.as_ref().is_some_and(|p| p.name == name))
            .cloned()
            .ok_or(alloc::format!("no partition called {name}"))
    };
    let data = partition("kestrel-data")?;
    let scratch = partition("kestrel-scratch")?;
    let disk_name = data.parent.clone().ok_or("the partition has no disk")?;
    check!(
        disk_name.starts_with("sd"),
        "the disk is called {disk_name}"
    );
    let whole = genhd::find(&disk_name).ok_or("the disk is not listed")?;
    check!(!whole.device.read_only(), "QEMU's UFS disk is writable");

    let data_disk = Disk::new(data.device.clone());
    let first = data_disk
        .read(0, 4)
        .map_err(error("reading kestrel-data"))?;
    check!(
        &first[..MAGIC.len()] == MAGIC,
        "kestrel-data does not start with the magic"
    );
    check!(
        first[3 * BLOCK_SIZE..].iter().all(|&b| b == 3),
        "block 3 of kestrel-data is not what xtask wrote"
    );

    let scratch_disk = Disk::new(scratch.device.clone());
    let pattern: alloc::vec::Vec<u8> = (0..3 * BLOCK_SIZE).map(|at| (at % 241) as u8).collect();
    scratch_disk
        .write(5, pattern.clone())
        .map_err(error("writing kestrel-scratch"))?;
    scratch_disk.flush().map_err(error("flushing"))?;
    let back = scratch_disk
        .read(5, 3)
        .map_err(error("reading kestrel-scratch"))?;
    check!(
        back == pattern,
        "kestrel-scratch did not keep what was written"
    );
    let through_disk = Disk::new(whole.device.clone())
        .read(SCRATCH_START + 5, 3)
        .map_err(error("reading the disk"))?;
    check!(
        through_disk == pattern,
        "the disk does not show the partition's write"
    );
    // Writes stay inside the partition: the block after them is untouched.
    let after = scratch_disk
        .read(8, 1)
        .map_err(error("reading kestrel-scratch"))?;
    check!(
        after == vec![0; BLOCK_SIZE],
        "a write spilled past its blocks"
    );
    kestrel_core::kprintln!(
        "        ({disk_name}: {} blocks; {} and {} by name; 12 KiB written and read back)",
        Disk::new(whole.device).blocks(),
        data.name,
        scratch.name
    );
    Ok(())
}
