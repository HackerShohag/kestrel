// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for the file system: the initramfs `xtask` builds arrived,
//! and the VFS works in the kernel as on the host.

use alloc::string::String;
use alloc::vec::Vec;

use kestrel_vfs::{Errno, FileType, OpenOptions, Whence};

use crate::rootfs;

pub fn the_initramfs_is_unpacked() -> Result<(), String> {
    let vfs = rootfs::root();
    let root = vfs.root();
    if kestrel_core::boot::initrd().is_none() {
        kestrel_core::kprintln!("        (booted without an initramfs; not exercised)");
        return Ok(());
    }
    if vfs.stat(&root, "/etc/hostname", true).is_err() {
        kestrel_core::kprintln!("        (not the self-test's initramfs; not exercised)");
        return Ok(());
    }
    let read = OpenOptions {
        read: true,
        ..OpenOptions::default()
    };
    let file = vfs
        .open(&root, "/usr/test/link", read)
        .map_err(|error| alloc::format!("opening /usr/test/link: {error:?}"))?;
    let mut text = [0; 16];
    let len = file
        .read(&mut text)
        .map_err(|error| alloc::format!("{error:?}"))?;
    check!(
        &text[..len] == b"kestrel\n",
        "/usr/test/link reads {:?}",
        &text[..len]
    );
    let console = vfs
        .stat(&root, "/dev/console", true)
        .map_err(|error| alloc::format!("{error:?}"))?;
    check!(
        console.kind == FileType::CharDevice && console.rdev == (5, 1),
        "/dev/console is {:?}",
        console
    );
    let init = vfs
        .stat(&root, "/init", true)
        .map_err(|error| alloc::format!("{error:?}"))?;
    check!(
        init.permissions == 0o755,
        "/init has permissions {:o}",
        init.permissions
    );
    Ok(())
}

pub fn files_work_in_the_kernel() -> Result<(), String> {
    let vfs = rootfs::root();
    let root = vfs.root();
    let error = |what: &'static str| move |error: Errno| alloc::format!("{what}: {error:?}");
    vfs.make_node(&root, "/tmp-selftest", FileType::Directory, 0o755, (0, 0))
        .map_err(error("mkdir"))?;
    let options = OpenOptions {
        read: true,
        write: true,
        create: true,
        permissions: 0o644,
        ..OpenOptions::default()
    };
    let file = vfs
        .open(&root, "/tmp-selftest/big", options)
        .map_err(error("create"))?;
    let block: Vec<u8> = (0..4096u32).map(|index| index as u8).collect();
    for _ in 0..256 {
        file.write(&block).map_err(error("write"))?;
    }
    check!(
        vfs.stat(&root, "/tmp-selftest/big", true)
            .map(|metadata| metadata.size)
            == Ok(1 << 20),
        "the file is not 1 MiB"
    );
    file.seek(4096 * 100 + 7, Whence::Start)
        .map_err(error("seek"))?;
    let mut back = [0; 3];
    file.read(&mut back).map_err(error("read"))?;
    check!(back == [7, 8, 9], "read back {:?}", back);
    vfs.unlink(&root, "/tmp-selftest/big", false)
        .map_err(error("unlink"))?;
    vfs.unlink(&root, "/tmp-selftest", true)
        .map_err(error("rmdir"))?;
    check!(
        vfs.stat(&root, "/tmp-selftest", true).err() == Some(Errno::ENOENT),
        "the directory is still there"
    );
    Ok(())
}
