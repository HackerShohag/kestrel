// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The root file system: a RAM file system with the initramfs the boot
//! loader brought unpacked into it, as in Linux. And `/data`: Kestrel's
//! log-structured file system on a RAM disk, until there are real disks
//! (Stage 5).

use alloc::sync::Arc;

use kestrel_blk::Disk;
use kestrel_blk::ramdisk::RamDisk;
use kestrel_core::sync::Once;
use kestrel_core::{boot, cpu, info, warn};
use kestrel_lfs::Lfs;
use kestrel_vfs::{FileType, Vfs, cpio, ramfs};

static ROOT: Once<Vfs> = Once::new();
static DATA: Once<Lfs> = Once::new();

/// The RAM disk behind `/data`: 32 MiB. Memory is taken only as it is
/// written.
const DATA_BLOCKS: u64 = 8192;
/// Page cache blocks for `/data`: 4 MiB.
const DATA_CACHE: usize = 1024;

/// Make the root file system and unpack the initramfs into it. A damaged
/// archive leaves what was unpacked before the damage.
pub fn mount() {
    let vfs = ROOT.call_once(|| Vfs::new(ramfs::new()));
    let Some(archive) = boot::initrd() else {
        info!("root file system: empty (no initramfs)");
        return;
    };
    match cpio::unpack(vfs, &vfs.root(), archive) {
        Ok(members) => info!(
            "root file system: initramfs of {} KiB, {} members",
            archive.len().div_ceil(1024),
            members
        ),
        Err(error) => warn!("root file system: the initramfs is damaged ({error:?})"),
    }
}

/// Make a RAM disk, put a new file system on it and mount it at `/data`.
pub fn mount_data() {
    let vfs = root();
    let disk = Arc::new(Disk::new(Arc::new(RamDisk::new(DATA_BLOCKS))));
    let mounted = kestrel_lfs::format(&disk)
        .and_then(|()| Lfs::mount(disk, DATA_CACHE, cpu::present_count()))
        .and_then(|fs| {
            if vfs.stat(&vfs.root(), "/data", true).is_err() {
                vfs.make_node(&vfs.root(), "/data", FileType::Directory, 0o755, (0, 0))?;
            }
            vfs.mount(&vfs.root(), "/data", fs.root())?;
            Ok(fs)
        });
    match mounted {
        Ok(fs) => {
            let stats = fs.stats();
            DATA.call_once(|| fs);
            info!(
                "/data: log-structured file system on a {} MiB RAM disk, {} segments",
                (DATA_BLOCKS * 4096) >> 20,
                stats.segments
            );
        }
        Err(error) => warn!("/data: not mounted ({error:?})"),
    }
}

/// The file system at `/data`, if it was mounted.
pub fn data() -> Option<&'static Lfs> {
    DATA.get()
}

/// The root file system. Panics before [`mount`].
pub fn root() -> &'static Vfs {
    ROOT.get().expect("the root file system is mounted at boot")
}
