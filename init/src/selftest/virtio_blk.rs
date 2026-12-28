// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-test of the disk drivers for PCI, virtio-blk and NVMe: `xtask`
//! gives QEMU a disk of each kind (behind the IOMMU) holding a
//! log-structured file system with BusyBox on it. The test mounts it, and
//! the initramfs's shell reads the disk through its node in `/dev`, then
//! runs the disk's own BusyBox in a `chroot`, which writes, syncs and reads
//! back a file there. Without the disk (the phone) it says so.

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

/// Blocks the disk's cache holds.
const CACHE: usize = 1024;

/// The file systems, kept mounted after the tests.
static VDA_MOUNTED: Once<Lfs> = Once::new();
static NVME_MOUNTED: Once<Lfs> = Once::new();

/// The disk is listed, its first block is the file system's superblock, a
/// read of blocks nothing has read yet (so it waits for the device) comes
/// back whole, reads longer than the kernel's 1 MiB buffer come back
/// whole from the disk and from a file on it (BusyBox is 1.2 or 2 MiB), and
/// the disk's BusyBox reads its marker, writes, syncs and reads back.
/// `@` stands for the disk's name.
const SCRIPT: &str = "grep -q ' @$' /proc/partitions && echo listed; \
                      dd if=/dev/@ bs=512 count=1 2>/dev/null | head -c 8; echo; \
                      dd if=/dev/@ bs=65536 count=1 skip=200 2>/dev/null | wc -c; \
                      dd if=/dev/@ bs=2097152 count=1 2>/dev/null | wc -c; \
                      [ $(dd if=/mnt/@/bin/busybox bs=4194304 count=1 2>/dev/null | wc -c) \
                      = $(wc -c < /mnt/@/bin/busybox) ] && echo whole; \
                      chroot /mnt/@ /bin/sh -c 'cat /etc/kestrel-disk; \
                      echo written > /tmp/vda-test && sync && cat /tmp/vda-test; \
                      rm /tmp/vda-test; ls /bin/busybox'; exit 5";
const EXPECTED: &str =
    "listed\nKESTRLFS\n65536\n2097152\nwhole\nKESTREL-DISK\nwritten\n/bin/busybox\n";

/// BusyBox runs from a virtio disk.
pub fn busybox_runs_from_a_virtio_disk() -> Result<(), String> {
    busybox_runs_from("vda", Some(&VDA_MOUNTED))
}

/// BusyBox runs from an NVMe disk.
pub fn busybox_runs_from_an_nvme_disk() -> Result<(), String> {
    busybox_runs_from("nvme0n1", Some(&NVME_MOUNTED))
}

/// BusyBox runs from a USB stick.
pub fn busybox_runs_from_a_usb_stick() -> Result<(), String> {
    match super::usb_host::stick()? {
        Some(name) => busybox_runs_from(&name, None),
        None => Ok(()),
    }
}

/// BusyBox runs from the disk `name`, whose file system is kept in
/// `mounted`; without that it is unmounted afterwards.
fn busybox_runs_from(name: &str, mounted: Option<&Once<Lfs>>) -> Result<(), String> {
    let Some(entry) = kestrel_blk::genhd::find(name) else {
        kestrel_core::kprintln!("        (no {name} on this machine; not exercised)");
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
    .map_err(|error| fail("mounting it", error))?;
    let vfs = rootfs::root();
    let top = vfs.root();
    let point = alloc::format!("/mnt/{name}");
    for directory in ["/mnt", &point] {
        if vfs.stat(&top, directory, true).is_err() {
            vfs.make_node(&top, directory, FileType::Directory, 0o755, (0, 0))
                .map_err(|error| fail(directory, error))?;
        }
    }
    vfs.mount(&top, &point, fs.root())
        .map_err(|error| fail(&point, error))?;
    let stats = fs.stats();
    let fs = match mounted {
        Some(mounted) => {
            mounted.call_once(|| fs);
            None
        }
        None => Some(fs),
    };
    let script = SCRIPT.replace('@', name);
    let arguments: [&[u8]; 3] = [b"sh", b"-c", script.as_bytes()];
    let (exit, text) = busybox::shell(&arguments, Arc::new(MemoryDevice::null()))?;
    if exit != Exit::Code(5) || text != EXPECTED {
        for line in text.lines() {
            kestrel_core::kprintln!("        | {line}");
        }
        return Err(alloc::format!("the script ended with {exit:?}"));
    }
    kestrel_core::kprintln!(
        "        ({name}: {} segments, BusyBox ran from it)",
        stats.segments
    );
    if let Some(fs) = fs {
        fs.sync().map_err(|error| fail("syncing it", error))?;
        let how = kestrel_vfs::vfs::Unmount {
            detach: true,
            ..Default::default()
        };
        vfs.unmount_with(&kestrel_vfs::permission::ROOT, &top, &point, how)
            .map_err(|error| fail("unmounting it", error))?;
    }
    Ok(())
}

/// Fill 16 KiB at byte `$2` of disk `$1` with a pattern, zero its first
/// three 4 KiB blocks each its own way (`BLKZEROOUT`, then `fallocate`'s
/// `ZERO_RANGE` and `PUNCH_HOLE`), count what is left, discard all 16 KiB,
/// and try a discard that does not start on a sector.
const ZERO: &str = "fill() { yes | head -c 16384 | dd of=$1 bs=4096 seek=$(($2 / 4096)) \
                    conv=notrunc 2>/dev/null; }; \
                    left() { dd if=$1 bs=4096 skip=$(($2 / 4096)) count=4 2>/dev/null \
                    | tr -d '\\000' | wc -c; }; \
                    t() { fill $1 $2; \
                    /usr/test/linux zero $1 $2 4096 zeroout; \
                    /usr/test/linux zero $1 $(($2 + 4096)) 4096 zero-range; \
                    /usr/test/linux zero $1 $(($2 + 8192)) 4096 punch; \
                    left $1 $2; \
                    blkdiscard -o $2 -l 16384 $1 && echo discarded; \
                    blkdiscard -o $(($2 + 1)) -l 4096 $1 2>/dev/null || echo refused; }; ";

/// The RAM disk zeroes by writing zeros, so it cannot zero without
/// keeping the space (`PUNCH_HOLE` is `EOPNOTSUPP`), and frees what it
/// discards, which then reads as zeros, as Linux's `brd`.
const RAM: &str = "t /dev/ram0 314572800; left /dev/ram0 314572800";
const RAM_EXPECTED: &str = "zero: ok\nzero: ok\nzero: error 95\n8192\ndiscarded\nrefused\n0\n";

/// The virtio and NVMe disks have write zeroes: all three ways zero.
/// `xtask` leaves
/// 1 MiB after the file system for this; zeroing past the disk's end is
/// refused.
const VDA: &str = "t /dev/vda 67108864; /usr/test/linux zero /dev/vda 68157440 4096 zeroout";
const NVME: &str =
    "t /dev/nvme0n1 67108864; /usr/test/linux zero /dev/nvme0n1 68157440 4096 zeroout";
const VDA_EXPECTED: &str =
    "zero: ok\nzero: ok\nzero: ok\n4096\ndiscarded\nrefused\nzero: error 22\n";

/// Disks discard and zero ranges for programs, as on Linux.
pub fn disks_discard_and_zero() -> Result<(), String> {
    if !busybox::present() {
        return Ok(());
    }
    let vfs = rootfs::root();
    if vfs.stat(&vfs.root(), "/usr/test/linux", true).is_err() {
        kestrel_core::kprintln!("        (no /usr/test/linux in the initramfs; not exercised)");
        return Ok(());
    }
    let mut cases = alloc::vec![("ram0", RAM, RAM_EXPECTED)];
    if kestrel_blk::genhd::find("vda").is_some() {
        cases.push(("vda", VDA, VDA_EXPECTED));
    }
    if kestrel_blk::genhd::find("nvme0n1").is_some() {
        cases.push(("nvme0n1", NVME, VDA_EXPECTED));
    }
    for (name, script, expected) in cases {
        let script = alloc::format!("{ZERO}{script}; exit 5");
        let arguments: [&[u8]; 3] = [b"sh", b"-c", script.as_bytes()];
        let (exit, text) = busybox::shell(&arguments, Arc::new(MemoryDevice::null()))?;
        if exit != Exit::Code(5) || text != expected {
            for line in text.lines() {
                kestrel_core::kprintln!("        | {line}");
            }
            return Err(alloc::format!("{name}: the script ended with {exit:?}"));
        }
    }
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
