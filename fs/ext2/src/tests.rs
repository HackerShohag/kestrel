// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests: images made by `format::make`, mounted, used and mounted
//! again, the counts checked against the bitmaps. Set
//! `KESTREL_EXT2_IMAGE` to a path and the image the big test leaves is
//! written there, for `e2fsck -fn` to look at.

use super::*;
use kestrel_blk::{BLOCK_SIZE, Completion, Device, Operation, Request};

struct MemoryDisk {
    image: SpinLock<Vec<u8>>,
}

impl Device for MemoryDisk {
    fn blocks(&self) -> u64 {
        (self.image.lock().len() / BLOCK_SIZE) as u64
    }

    fn submit(&self, _queue: usize, mut request: Request, done: Completion) {
        let start = request.block as usize * BLOCK_SIZE;
        let mut image = self.image.lock();
        match request.operation {
            Operation::Read => {
                let len = request.data.len();
                request.data.copy_from_slice(&image[start..start + len]);
            }
            Operation::Write => {
                image[start..start + request.data.len()].copy_from_slice(&request.data)
            }
            Operation::Flush | Operation::Discard { .. } | Operation::WriteZeroes { .. } => {}
        }
        drop(image);
        done.complete(Ok(request.data));
    }
}

/// Times as the kernel has them once its clock is set.
fn clock() -> Duration {
    Duration::from_secs(1_700_000_000)
}

fn disk(bytes: usize, block_size: usize) -> (Arc<MemoryDisk>, Arc<Disk>) {
    kestrel_vfs::inode::set_clock(clock);
    let mut image = alloc::vec![0u8; bytes];
    format::make(&mut image, block_size, 1_700_000_000).unwrap();
    let device = Arc::new(MemoryDisk {
        image: SpinLock::new(image),
    });
    let disk = Arc::new(Disk::new(device.clone()));
    (device, disk)
}

fn again(device: &Arc<MemoryDisk>) -> Arc<dyn Inode> {
    mount(Arc::new(Disk::new(device.clone()))).unwrap()
}

fn names(directory: &Arc<dyn Inode>) -> Vec<String> {
    let mut out = Vec::new();
    let mut index = 0;
    while let Some(entry) = directory.read_dir(index).unwrap() {
        out.push(entry.name);
        index += 1;
    }
    out
}

/// What the bitmaps say is free, against the counts.
fn check_counts(device: &Arc<MemoryDisk>) {
    let image = device.image.lock();
    let sb = Superblock::parse(&image[1024..2048]).unwrap();
    let block_size = sb.block_size();
    let table_at = (sb.first_data_block as usize + 1) * block_size;
    let mut free_blocks = 0;
    let mut free_inodes = 0;
    for group in 0..sb.groups() as usize {
        let descriptor = Group::parse(&image[table_at + group * 32..]);
        let bitmap = &image[descriptor.block_bitmap as usize * block_size..][..block_size];
        let first = sb.first_data_block as usize + group * sb.blocks_per_group as usize;
        let in_group = (sb.blocks_count as usize - first).min(sb.blocks_per_group as usize);
        let free = (0..in_group)
            .filter(|&bit| !format::bit(bitmap, bit))
            .count();
        assert_eq!(
            free,
            usize::from(descriptor.free_blocks),
            "group {group} blocks"
        );
        free_blocks += free;
        let inodes = &image[descriptor.inode_bitmap as usize * block_size..][..block_size];
        let free = (0..sb.inodes_per_group as usize)
            .filter(|&bit| !format::bit(inodes, bit))
            .count();
        assert_eq!(
            free,
            usize::from(descriptor.free_inodes),
            "group {group} inodes"
        );
        free_inodes += free;
    }
    assert_eq!(free_blocks as u32, sb.free_blocks);
    assert_eq!(free_inodes as u32, sb.free_inodes);
}

#[test]
fn a_fresh_file_system_mounts() {
    for block_size in [1024, 2048, 4096] {
        let (device, disk) = disk(4 << 20, block_size);
        let root = mount(disk).unwrap();
        assert_eq!(names(&root), [".", "..", "lost+found"]);
        let metadata = root.metadata();
        assert_eq!(metadata.kind, FileType::Directory);
        assert_eq!(metadata.links, 3);
        let stats = root.statfs().unwrap();
        assert_eq!(stats.block_size, block_size as u64);
        check_counts(&device);
    }
    // Not ext2: refused.
    let blank = Arc::new(MemoryDisk {
        image: SpinLock::new(alloc::vec![0u8; 1 << 20]),
    });
    assert_eq!(mount(Arc::new(Disk::new(blank))).err(), Some(Errno::EINVAL));
}

#[test]
fn files_directories_and_links_survive_a_remount() {
    let (device, disk) = disk(8 << 20, 1024);
    let root = mount(disk).unwrap();
    let file = root
        .create("file", FileType::Regular, 0o644, (0, 0))
        .unwrap();
    assert_eq!(file.write_at(0, b"hello").unwrap(), 5);
    // Through every level of indirection with 1 KiB blocks: direct (12),
    // single (256), double, and a hole in between.
    let big = root
        .create("big", FileType::Regular, 0o600, (0, 0))
        .unwrap();
    let chunk: Vec<u8> = (0..4096u32).map(|n| n as u8).collect();
    for at in [0u64, 11 * 1024, 100 * 1024, 300 * 1024, 2 << 20] {
        assert_eq!(big.write_at(at, &chunk).unwrap(), chunk.len());
    }
    let directory = root
        .create("dir", FileType::Directory, 0o755, (0, 0))
        .unwrap();
    directory
        .create("inner", FileType::Regular, 0o600, (0, 0))
        .unwrap();
    root.symlink("short", "file").unwrap();
    let long: String = core::iter::repeat_n('x', 200).collect();
    root.symlink("long", &long).unwrap();
    root.link("hard", &file).unwrap();
    root.create("node", FileType::CharDevice, 0o600, (1, 3))
        .unwrap();
    root.create("wide", FileType::BlockDevice, 0o600, (259, 300))
        .unwrap();
    drop((file, big, directory));
    check_counts(&device);

    let root = again(&device);
    assert_eq!(
        names(&root),
        [
            ".",
            "..",
            "lost+found",
            "file",
            "big",
            "dir",
            "short",
            "long",
            "hard",
            "node",
            "wide"
        ]
    );
    let file = root.lookup("hard").unwrap();
    let mut got = [0u8; 8];
    assert_eq!(file.read_at(0, &mut got).unwrap(), 5);
    assert_eq!(&got[..5], b"hello");
    assert_eq!(file.metadata().links, 2);
    let big = root.lookup("big").unwrap();
    assert_eq!(big.metadata().size, (2 << 20) + 4096);
    let mut back = alloc::vec![0u8; 4096];
    for at in [0u64, 11 * 1024, 100 * 1024, 300 * 1024, 2 << 20] {
        big.read_at(at, &mut back).unwrap();
        assert_eq!(back, chunk, "at {at}");
    }
    // The hole reads as zeros.
    big.read_at(1 << 20, &mut back).unwrap();
    assert!(back.iter().all(|&byte| byte == 0));
    assert_eq!(root.lookup("short").unwrap().read_link().unwrap(), "file");
    assert_eq!(root.lookup("long").unwrap().read_link().unwrap(), long);
    assert_eq!(root.lookup("node").unwrap().metadata().rdev, (1, 3));
    assert_eq!(root.lookup("wide").unwrap().metadata().rdev, (259, 300));
    let directory = root.lookup("dir").unwrap();
    assert_eq!(names(&directory), [".", "..", "inner"]);
    assert_eq!(root.metadata().links, 4);
    if let Ok(path) = std::env::var("KESTREL_EXT2_IMAGE") {
        std::fs::write(path, &*device.image.lock()).unwrap();
    }
}

#[test]
fn truncating_and_removing_give_space_back() {
    let (device, disk) = disk(4 << 20, 1024);
    let root = mount(disk).unwrap();
    let before = root.statfs().unwrap();
    let file = root
        .create("file", FileType::Regular, 0o644, (0, 0))
        .unwrap();
    file.write_at(0, &alloc::vec![7u8; 600 * 1024]).unwrap();
    assert!(root.statfs().unwrap().free_blocks < before.free_blocks - 600);
    // Shrinking keeps what is left, and growing again shows zeros.
    file.truncate(5000).unwrap();
    file.truncate(9000).unwrap();
    let mut back = alloc::vec![0u8; 9000];
    file.read_at(0, &mut back).unwrap();
    assert!(back[..5000].iter().all(|&byte| byte == 7));
    assert!(back[5000..].iter().all(|&byte| byte == 0));
    file.truncate(0).unwrap();
    drop(file);
    root.unlink("file", false).unwrap();
    let after = root.statfs().unwrap();
    assert_eq!(after.free_blocks, before.free_blocks);
    assert_eq!(after.free_files, before.free_files);
    // A directory goes only when empty.
    let directory = root
        .create("dir", FileType::Directory, 0o755, (0, 0))
        .unwrap();
    directory
        .create("x", FileType::Regular, 0o600, (0, 0))
        .unwrap();
    assert_eq!(root.unlink("dir", true), Err(Errno::ENOTEMPTY));
    assert_eq!(root.unlink("dir", false), Err(Errno::EISDIR));
    directory.unlink("x", false).unwrap();
    drop(directory);
    root.unlink("dir", true).unwrap();
    assert_eq!(root.metadata().links, 3);
    assert_eq!(root.statfs().unwrap().free_blocks, before.free_blocks);
    check_counts(&device);
}

#[test]
fn an_open_file_without_a_name_lasts_until_closed() {
    let (device, disk) = disk(4 << 20, 4096);
    let root = mount(disk).unwrap();
    let before = root.statfs().unwrap();
    let file = root
        .create("gone", FileType::Regular, 0o644, (0, 0))
        .unwrap();
    file.write_at(0, &alloc::vec![1u8; 20000]).unwrap();
    root.unlink("gone", false).unwrap();
    assert_eq!(root.lookup("gone").err(), Some(Errno::ENOENT));
    let mut back = alloc::vec![0u8; 20000];
    assert_eq!(file.read_at(0, &mut back).unwrap(), 20000);
    assert!(back.iter().all(|&byte| byte == 1));
    drop(file);
    // The next change frees it.
    root.sync().unwrap();
    let after = root.statfs().unwrap();
    assert_eq!(after.free_blocks, before.free_blocks);
    assert_eq!(after.free_files, before.free_files);
    check_counts(&device);
}

#[test]
fn rename_moves_replaces_and_keeps_links_right() {
    let (device, disk) = disk(4 << 20, 1024);
    let root = mount(disk).unwrap();
    let a = root
        .create("a", FileType::Directory, 0o755, (0, 0))
        .unwrap();
    let b = root
        .create("b", FileType::Directory, 0o755, (0, 0))
        .unwrap();
    a.create("f", FileType::Regular, 0o644, (0, 0))
        .unwrap()
        .write_at(0, b"one")
        .unwrap();
    b.create("g", FileType::Regular, 0o644, (0, 0))
        .unwrap()
        .write_at(0, b"two")
        .unwrap();
    // Over an existing file, across directories.
    a.rename("f", &b, "g").unwrap();
    assert_eq!(names(&a), [".", ".."]);
    let mut got = [0u8; 3];
    b.lookup("g").unwrap().read_at(0, &mut got).unwrap();
    assert_eq!(&got, b"one");
    // A directory moves; `..` and the link counts follow.
    let sub = a.create("sub", FileType::Directory, 0o755, (0, 0)).unwrap();
    assert_eq!(a.metadata().links, 3);
    a.rename("sub", &b, "sub").unwrap();
    assert_eq!(a.metadata().links, 2);
    assert_eq!(b.metadata().links, 3);
    let root2 = again(&device);
    let b2 = root2.lookup("b").unwrap();
    let sub2 = b2.lookup("sub").unwrap();
    // `..` on disk points at the new parent.
    {
        // The numbers first: `metadata` takes the lock taken below.
        let (number, parent_number) = (sub2.metadata().inode as u32, b2.metadata().inode);
        let fs = &sub2.as_any().downcast_ref::<Ext2Inode>().unwrap().fs;
        let mut state = fs.state.lock();
        let mut inode = fs.read_inode(&state, number).unwrap();
        let parent = fs.find(&mut state, &mut inode, "..").unwrap().unwrap();
        assert_eq!(u64::from(parent.inode), parent_number);
    }
    // Not over a directory that has something in it, nor a file over a
    // directory.
    a.create("full", FileType::Directory, 0o755, (0, 0))
        .unwrap()
        .create("x", FileType::Regular, 0o600, (0, 0))
        .unwrap();
    a.create("empty", FileType::Directory, 0o755, (0, 0))
        .unwrap();
    assert_eq!(a.rename("empty", &a, "full"), Err(Errno::ENOTEMPTY));
    a.create("plain", FileType::Regular, 0o600, (0, 0)).unwrap();
    assert_eq!(a.rename("plain", &a, "empty"), Err(Errno::EISDIR));
    a.rename("empty", &a, "renamed").unwrap();
    assert_eq!(names(&a), [".", "..", "full", "plain", "renamed"]);
    drop((sub, sub2));
    check_counts(&device);
}

#[test]
fn directories_grow_past_one_block_and_reuse_space() {
    let (device, disk) = disk(4 << 20, 1024);
    let root = mount(disk).unwrap();
    let directory = root
        .create("many", FileType::Directory, 0o755, (0, 0))
        .unwrap();
    for index in 0..300 {
        let name = alloc::format!("entry-with-a-longish-name-{index}");
        directory
            .create(&name, FileType::Regular, 0o600, (0, 0))
            .unwrap();
    }
    assert!(directory.metadata().size > 1024);
    for index in (0..300).step_by(2) {
        let name = alloc::format!("entry-with-a-longish-name-{index}");
        directory.unlink(&name, false).unwrap();
    }
    let size = directory.metadata().size;
    for index in 0..150 {
        let name = alloc::format!("again-{index}");
        directory
            .create(&name, FileType::Regular, 0o600, (0, 0))
            .unwrap();
    }
    // Freed entries were used again: no new blocks.
    assert_eq!(directory.metadata().size, size);
    assert_eq!(names(&directory).len(), 2 + 300);
    assert_eq!(
        directory
            .create("again-3", FileType::Regular, 0o600, (0, 0))
            .err(),
        Some(Errno::EEXIST)
    );
    let long: String = core::iter::repeat_n('n', 256).collect();
    assert_eq!(
        directory
            .create(&long, FileType::Regular, 0o600, (0, 0))
            .err(),
        Some(Errno::ENAMETOOLONG)
    );
    check_counts(&device);
}

#[test]
fn a_full_disk_says_so() {
    let (device, disk) = disk(1 << 20, 1024);
    let root = mount(disk).unwrap();
    let file = root
        .create("fill", FileType::Regular, 0o644, (0, 0))
        .unwrap();
    let chunk = alloc::vec![9u8; 64 * 1024];
    let mut at = 0u64;
    loop {
        match file.write_at(at, &chunk) {
            Ok(0) => break,
            Ok(wrote) => {
                at += wrote as u64;
                if wrote < chunk.len() {
                    break;
                }
            }
            Err(error) => {
                assert_eq!(error, Errno::ENOSPC);
                break;
            }
        }
    }
    assert_eq!(file.write_at(at, &chunk), Err(Errno::ENOSPC));
    assert_eq!(root.statfs().unwrap().free_blocks, 0);
    file.truncate(0).unwrap();
    check_counts(&device);
}

#[test]
fn attributes_change() {
    let (_device, disk) = disk(1 << 20, 1024);
    let root = mount(disk).unwrap();
    let file = root.create("f", FileType::Regular, 0o644, (0, 0)).unwrap();
    file.set_attributes(&Change {
        permissions: Some(0o4711),
        uid: Some(70000),
        gid: Some(5),
        accessed: Some(Duration::from_secs(1000)),
        modified: Some(Duration::from_secs(2000)),
    })
    .unwrap();
    let metadata = file.metadata();
    assert_eq!(metadata.permissions, 0o4711);
    assert_eq!(metadata.kind, FileType::Regular);
    assert_eq!((metadata.uid, metadata.gid), (70000, 5));
    assert_eq!(metadata.times.accessed, Duration::from_secs(1000));
    assert_eq!(metadata.times.modified, Duration::from_secs(2000));
}

#[test]
fn a_damaged_directory_is_an_error_not_a_panic() {
    let (device, disk) = disk(1 << 20, 1024);
    let root = mount(disk).unwrap();
    // Find the root directory's block and break its first entry.
    let block = {
        let fs = &root.as_any().downcast_ref::<Ext2Inode>().unwrap().fs;
        let state = fs.state.lock();
        fs.read_inode(&state, ROOT).unwrap().block[0]
    };
    drop(root);
    {
        let mut image = device.image.lock();
        let at = block as usize * 1024 + 4;
        image[at..at + 2].copy_from_slice(&3u16.to_le_bytes());
    }
    let root = again(&device);
    assert_eq!(root.lookup("lost+found").err(), Some(Errno::EIO));
    assert_eq!(root.read_dir(0).err(), Some(Errno::EIO));
}

#[test]
fn an_image_another_mkfs_made() {
    // Only with an image to work on: `KESTREL_EXT2_FOREIGN=PATH`, which
    // is changed in place, for `e2fsck -fn PATH` to judge.
    let Ok(path) = std::env::var("KESTREL_EXT2_FOREIGN") else {
        return;
    };
    kestrel_vfs::inode::set_clock(clock);
    let image = std::fs::read(&path).unwrap();
    let device = Arc::new(MemoryDisk {
        image: SpinLock::new(image),
    });
    let root = again(&device);
    let directory = root
        .create("kestrel", FileType::Directory, 0o755, (0, 0))
        .unwrap();
    for index in 0..100 {
        let file = directory
            .create(
                &alloc::format!("file-{index}"),
                FileType::Regular,
                0o644,
                (0, 0),
            )
            .unwrap();
        file.write_at(0, &alloc::vec![index as u8; index * 1000])
            .unwrap();
    }
    for index in (0..100).step_by(3) {
        directory
            .unlink(&alloc::format!("file-{index}"), false)
            .unwrap();
    }
    directory.rename("file-1", &root, "moved").unwrap();
    root.symlink("link", "kestrel/file-2").unwrap();
    let big = root
        .create("big", FileType::Regular, 0o600, (0, 0))
        .unwrap();
    big.write_at(3 << 20, b"far").unwrap();
    drop((directory, big));
    root.sync().unwrap();
    check_counts(&device);
    std::fs::write(&path, &*device.image.lock()).unwrap();
}

#[test]
fn immutable_and_append_only_flags_are_kept_on_disk() {
    use kestrel_vfs::inode::{FS_APPEND_FL, FS_IMMUTABLE_FL};
    let (device, disk) = disk(4 << 20, 1024);
    let root = mount(disk).unwrap();
    let fixed = root
        .create("fixed", FileType::Regular, 0o644, (0, 0))
        .unwrap();
    let log = root
        .create("log", FileType::Regular, 0o644, (0, 0))
        .unwrap();
    log.write_at(0, b"one").unwrap();
    assert_eq!(fixed.set_attribute_flags(0x80), Err(Errno::EOPNOTSUPP));
    fixed.set_attribute_flags(FS_IMMUTABLE_FL).unwrap();
    log.set_attribute_flags(FS_APPEND_FL).unwrap();
    let perm = Err(Errno::EPERM);
    assert_eq!(fixed.write_at(0, b"x"), perm.map(|()| 0));
    assert_eq!(log.write_at(0, b"x"), perm.map(|()| 0));
    assert_eq!(log.write_at(3, b"two"), Ok(3));
    assert_eq!(log.truncate(0), perm);
    assert_eq!(root.unlink("fixed", false), perm);
    assert_eq!(root.unlink("log", false), perm);
    assert_eq!(root.link("again", &fixed), perm);
    // Kept on disk: still there after a remount.
    let root = again(&device);
    let fixed = root.lookup("fixed").unwrap();
    assert_eq!(fixed.attribute_flags(), Some(FS_IMMUTABLE_FL));
    assert_eq!(
        root.lookup("log").unwrap().attribute_flags(),
        Some(FS_APPEND_FL)
    );
    fixed.set_attribute_flags(0).unwrap();
    assert!(root.unlink("fixed", false).is_ok());
    check_counts(&device);
}
