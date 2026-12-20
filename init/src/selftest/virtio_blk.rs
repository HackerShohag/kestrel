// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-test of virtio-blk: `xtask` gives QEMU a disk (`virtio-blk-pci`
//! behind the IOMMU) holding a log-structured file system with BusyBox on
//! it. The test mounts it, and the initramfs's shell reads the disk
//! through `/dev/vda`, then runs the disk's own BusyBox in a `chroot`,
//! which writes, syncs and reads back a file there. Without the disk (the
//! phone) it says so.

use alloc::string::String;
use alloc::sync::Arc;

use kestrel_blk::Disk;
use kestrel_core::sync::Once;
use kestrel_lfs::Lfs;
use kestrel_linux::file::MemoryDevice;
use kestrel_linux::process::Exit;
use kestrel_vfs::FileType;

use super::busybox;
use crate::rootfs;

/// Where the test mounts the disk.
const POINT: &str = "/mnt/vda";
/// Blocks the disk's cache holds.
const CACHE: usize = 1024;

/// The file system, kept mounted after the test.
static MOUNTED: Once<Lfs> = Once::new();

/// The disk is listed, its first block is the file system's superblock, a
/// read of blocks nothing has read yet (so it waits for the device) comes
/// back whole, reads longer than the kernel's 1 MiB buffer come back
/// whole from the disk and from a file on it (BusyBox is 1.2 or 2 MiB), and
/// the disk's BusyBox reads its marker, writes, syncs and reads back.
const SCRIPT: &str = "grep -q ' vda$' /proc/partitions && echo listed; \
                      dd if=/dev/vda bs=512 count=1 2>/dev/null | head -c 8; echo; \
                      dd if=/dev/vda bs=65536 count=1 skip=200 2>/dev/null | wc -c; \
                      dd if=/dev/vda bs=2097152 count=1 2>/dev/null | wc -c; \
                      [ $(dd if=/mnt/vda/bin/busybox bs=4194304 count=1 2>/dev/null | wc -c) \
                      = $(wc -c < /mnt/vda/bin/busybox) ] && echo whole; \
                      chroot /mnt/vda /bin/sh -c 'cat /etc/kestrel-disk; \
                      echo written > /tmp/vda-test && sync && cat /tmp/vda-test; \
                      rm /tmp/vda-test; ls /bin/busybox'; exit 5";
const EXPECTED: &str =
    "listed\nKESTRLFS\n65536\n2097152\nwhole\nKESTREL-DISK\nwritten\n/bin/busybox\n";

/// BusyBox runs from a virtio disk.
pub fn busybox_runs_from_a_virtio_disk() -> Result<(), String> {
    let Some(entry) = kestrel_blk::genhd::find("vda") else {
        kestrel_core::kprintln!("        (no virtio disk on this machine; not exercised)");
        return Ok(());
    };
    if !busybox::present() {
        return Ok(());
    }
    let fail = |what: &str, error: kestrel_vfs::Errno| alloc::format!("{what}: {error:?}");
    let fs = Lfs::mount(
        Arc::new(Disk::new(entry.device)),
        CACHE,
        kestrel_core::cpu::present_count(),
    )
    .map_err(|error| fail("mounting vda", error))?;
    let vfs = rootfs::root();
    let top = vfs.root();
    for directory in ["/mnt", POINT] {
        if vfs.stat(&top, directory, true).is_err() {
            vfs.make_node(&top, directory, FileType::Directory, 0o755, (0, 0))
                .map_err(|error| fail(directory, error))?;
        }
    }
    vfs.mount(&top, POINT, fs.root())
        .map_err(|error| fail(POINT, error))?;
    let stats = fs.stats();
    MOUNTED.call_once(|| fs);
    let arguments: [&[u8]; 3] = [b"sh", b"-c", SCRIPT.as_bytes()];
    let (exit, text) = busybox::shell(&arguments, Arc::new(MemoryDevice::null()))?;
    if exit != Exit::Code(5) || text != EXPECTED {
        for line in text.lines() {
            kestrel_core::kprintln!("        | {line}");
        }
        return Err(alloc::format!("the script ended with {exit:?}"));
    }
    kestrel_core::kprintln!(
        "        (vda: {} segments, BusyBox ran from it)",
        stats.segments
    );
    Ok(())
}

/// `root=` takes a disk's name; the forms a boot loader writes for its own
/// system (the OnePlus 6's `root=PARTUUID=...`) are ignored, so that the
/// kernel goes on to its own self-test there.
pub fn root_names_only_a_disk() -> Result<(), String> {
    let cases = [
        ("/dev/vda", Some("vda")),
        ("vda", Some("vda")),
        ("/dev/sda17", Some("sda17")),
        ("/dev/mmcblk0p1", Some("mmcblk0p1")),
        ("PARTUUID=e7505641-4ac1-cf0a-53c2-f640f90fdd04", None),
        ("PARTLABEL=system_b", None),
        ("UUID=1234-ABCD", None),
        ("LABEL=root", None),
        ("fe00", None),
        ("8:1", None),
        ("/dev/disk/by-uuid/x", None),
        ("", None),
        ("/dev/", None),
    ];
    for (value, expected) in cases {
        let found = rootfs::root_disk(value);
        if found != expected {
            return Err(alloc::format!(
                "root={value}: {found:?}, expected {expected:?}"
            ));
        }
    }
    Ok(())
}
