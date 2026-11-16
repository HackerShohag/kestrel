// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The root file system: a RAM file system with the initramfs the boot
//! loader brought unpacked into it, as in Linux.

use kestrel_core::sync::Once;
use kestrel_core::{boot, info, warn};
use kestrel_vfs::{Vfs, cpio, ramfs};

static ROOT: Once<Vfs> = Once::new();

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

/// The root file system. Panics before [`mount`].
pub fn root() -> &'static Vfs {
    ROOT.get().expect("the root file system is mounted at boot")
}
