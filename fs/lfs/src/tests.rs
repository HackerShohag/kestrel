// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests: the file system on a disk in memory, mounted, used,
//! remounted, crashed and filled.

use super::*;
use kestrel_blk::{BLOCK_SIZE, Completion, Device, Operation, Request};
use kestrel_core::sync::SpinLock;

/// A disk in memory. Its image is what survives a power cut: what reached
/// the device, not what the page cache above still holds.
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

fn disk(blocks: u64) -> (Arc<MemoryDisk>, Arc<Disk>) {
    let device = Arc::new(MemoryDisk {
        image: SpinLock::new(alloc::vec![0; blocks as usize * BLOCK_SIZE]),
    });
    let disk = Arc::new(Disk::new(device.clone()));
    format(&disk).unwrap();
    (device, disk)
}

/// A fresh disk holding what `device` holds now.
fn crashed(device: &MemoryDisk) -> Arc<Disk> {
    copy(device).1
}

/// The same, with the device, to see what is written to the copy.
fn copy(device: &MemoryDisk) -> (Arc<MemoryDisk>, Arc<Disk>) {
    let copy = Arc::new(MemoryDisk {
        image: SpinLock::new(device.image.lock().clone()),
    });
    (copy.clone(), Arc::new(Disk::new(copy)))
}

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|index| (index as u8).wrapping_mul(31).wrapping_add(seed))
        .collect()
}

fn file(root: &Arc<dyn Inode>, path: &[&str]) -> Arc<dyn Inode> {
    path.iter()
        .fold(root.clone(), |inode, name| inode.lookup(name).unwrap())
}

fn contents(inode: &Arc<dyn Inode>) -> Vec<u8> {
    let mut bytes = alloc::vec![0; inode.metadata().size as usize];
    assert_eq!(inode.read_at(0, &mut bytes).unwrap(), bytes.len());
    bytes
}

fn names(directory: &Arc<dyn Inode>) -> Vec<String> {
    (0..)
        .map_while(|index| directory.read_dir(index).unwrap())
        .map(|entry| entry.name)
        .collect()
}

const MIB: u64 = 256;

#[test]
fn an_empty_file_system_mounts() {
    let (_, disk) = disk(16 * MIB);
    let fs = Lfs::mount(disk, 64, 4).unwrap();
    let root = fs.root();
    assert_eq!(root.kind(), FileType::Directory);
    assert_eq!(names(&root), [".", ".."]);
    assert_eq!(root.metadata().links, 2);
    assert_eq!(fs.stats().inodes, 1);
    // Not a file system.
    let blank = Arc::new(Disk::new(Arc::new(MemoryDisk {
        image: SpinLock::new(alloc::vec![0; 64 * BLOCK_SIZE * 8]),
    })));
    assert_eq!(Lfs::mount(blank, 16, 1).err(), Some(Errno::EINVAL));
}

#[test]
fn files_directories_and_links() {
    let (_, disk) = disk(16 * MIB);
    let fs = Lfs::mount(disk, 64, 4).unwrap();
    let root = fs.root();
    let a = root.create("a", FileType::Regular, 0o644, (0, 0)).unwrap();
    assert_eq!(a.write_at(0, b"hello").unwrap(), 5);
    assert_eq!(a.write_at(10, b"world").unwrap(), 5);
    assert_eq!(contents(&a), b"hello\0\0\0\0\0world");
    assert_eq!(
        root.create("a", FileType::Regular, 0o644, (0, 0)).err(),
        Some(Errno::EEXIST)
    );
    assert_eq!(
        root.create("x/y", FileType::Regular, 0o644, (0, 0)).err(),
        Some(Errno::EINVAL)
    );
    let sub = root
        .create("sub", FileType::Directory, 0o755, (0, 0))
        .unwrap();
    assert_eq!(root.metadata().links, 3);
    sub.create("inner", FileType::Regular, 0o600, (0, 0))
        .unwrap();
    root.link("again", &a).unwrap();
    assert_eq!(a.metadata().links, 2);
    assert_eq!(root.link("dir", &sub).err(), Some(Errno::EPERM));
    root.symlink("to-a", "a").unwrap();
    assert_eq!(root.lookup("to-a").unwrap().read_link().unwrap(), "a");
    assert_eq!(names(&root), [".", "..", "a", "again", "sub", "to-a"]);
    assert_eq!(names(&sub), [".", "..", "inner"]);
    assert_eq!(
        sub.read_dir(1).unwrap().unwrap().inode,
        root.metadata().inode
    );
    assert_eq!(root.unlink("sub", true).err(), Some(Errno::ENOTEMPTY));
    assert_eq!(root.unlink("a", true).err(), Some(Errno::ENOTDIR));
    assert_eq!(root.unlink("sub", false).err(), Some(Errno::EISDIR));
    sub.unlink("inner", false).unwrap();
    root.unlink("sub", true).unwrap();
    assert_eq!(root.metadata().links, 2);
    root.unlink("a", false).unwrap();
    assert_eq!(a.metadata().links, 1);
    assert_eq!(contents(&root.lookup("again").unwrap()), contents(&a));
    a.truncate(3).unwrap();
    assert_eq!(contents(&a), b"hel");
    a.truncate(6).unwrap();
    assert_eq!(contents(&a), b"hel\0\0\0");
    assert_eq!(root.lookup("missing").err(), Some(Errno::ENOENT));
    assert_eq!(a.lookup("x").err(), Some(Errno::ENOTDIR));
}

#[test]
fn everything_survives_a_remount() {
    let (device, disk) = disk(64 * MIB);
    let big = pattern(6 << 20, 7);
    {
        let fs = Lfs::mount(disk, 256, 4).unwrap();
        let root = fs.root();
        let docs = root
            .create("docs", FileType::Directory, 0o755, (0, 0))
            .unwrap();
        docs.create("note", FileType::Regular, 0o644, (0, 0))
            .unwrap()
            .write_at(0, b"remember")
            .unwrap();
        // Six megabytes reach the double indirect block.
        let large = root
            .create("large", FileType::Regular, 0o644, (0, 0))
            .unwrap();
        for (index, chunk) in big.chunks(100_000).enumerate() {
            large.write_at(index as u64 * 100_000, chunk).unwrap();
        }
        // A hole, then a byte far out.
        let sparse = root
            .create("sparse", FileType::Regular, 0o600, (0, 0))
            .unwrap();
        sparse.write_at(3 << 20, b"!").unwrap();
        root.symlink("link", "docs/note").unwrap();
        root.create("fifo", FileType::Fifo, 0o600, (0, 0)).unwrap();
        fs.sync().unwrap();
    }
    let fs = Lfs::mount(crashed(&device), 64, 2).unwrap();
    let root = fs.root();
    assert_eq!(contents(&file(&root, &["docs", "note"])), b"remember");
    assert!(contents(&file(&root, &["large"])) == big);
    let sparse = file(&root, &["sparse"]);
    let mut bytes = [9u8; 4];
    sparse.read_at(1 << 20, &mut bytes).unwrap();
    assert_eq!(bytes, [0; 4]);
    sparse.read_at((3 << 20) - 1, &mut bytes).unwrap();
    assert_eq!(&bytes[..2], b"\0!");
    assert_eq!(file(&root, &["link"]).read_link().unwrap(), "docs/note");
    assert_eq!(file(&root, &["fifo"]).kind(), FileType::Fifo);
    assert_eq!(file(&root, &["sparse"]).metadata().permissions, 0o600);
    // The root, docs, note, large, sparse, link and fifo.
    assert_eq!(fs.stats().inodes, 7);
}

#[test]
fn a_crash_leaves_the_last_checkpoint() {
    let (device, disk) = disk(16 * MIB);
    let fs = Lfs::mount(disk, 64, 4).unwrap();
    let root = fs.root();
    root.create("kept", FileType::Regular, 0o644, (0, 0))
        .unwrap()
        .write_at(0, b"one")
        .unwrap();
    fs.sync().unwrap();
    root.lookup("kept").unwrap().write_at(0, b"two").unwrap();
    root.create("lost", FileType::Regular, 0o644, (0, 0))
        .unwrap();
    // The power goes before any sync.
    let after = Lfs::mount(crashed(&device), 64, 4).unwrap();
    assert_eq!(contents(&after.root().lookup("kept").unwrap()), b"one");
    assert_eq!(after.root().lookup("lost").err(), Some(Errno::ENOENT));

    // Commit, then tear the new checkpoint: the older one counts.
    fs.sync().unwrap();
    let mut image = device.image.lock().clone();
    let newest = CHECKPOINTS[fs.shared.state.lock().slot] as usize;
    image[newest * BLOCK_SIZE + 100] ^= 0xff;
    let torn = Arc::new(Disk::new(Arc::new(MemoryDisk {
        image: SpinLock::new(image),
    })));
    let older = Lfs::mount(torn, 64, 4).unwrap();
    assert_eq!(contents(&older.root().lookup("kept").unwrap()), b"one");
    // And the untorn image has both changes.
    let newer = Lfs::mount(crashed(&device), 64, 4).unwrap();
    assert_eq!(contents(&newer.root().lookup("kept").unwrap()), b"two");
    assert!(newer.root().lookup("lost").is_ok());
}

#[test]
fn the_cleaner_reuses_space() {
    // Eight segments: 2 MiB of log.
    let (device, disk) = disk(LOG_START + 8 * SEGMENT_BLOCKS);
    let fs = Lfs::mount(disk, 64, 2).unwrap();
    let root = fs.root();
    let f = root.create("f", FileType::Regular, 0o644, (0, 0)).unwrap();
    // 40 rounds of 300 KiB: six times the log, only possible if dead
    // segments come back.
    for round in 0..40u8 {
        let data = pattern(300 << 10, round);
        f.write_at(0, &data).unwrap();
        fs.sync().unwrap();
        assert!(contents(&f) == data, "round {round}");
    }
    let last = pattern(300 << 10, 39);
    let fs = Lfs::mount(crashed(&device), 64, 2).unwrap();
    assert!(contents(&fs.root().lookup("f").unwrap()) == last);

    // Files made and deleted give their space back too.
    let root = fs.root();
    for round in 0..30u8 {
        let name = alloc::format!("t{round}");
        let file = root
            .create(&name, FileType::Regular, 0o644, (0, 0))
            .unwrap();
        file.write_at(0, &pattern(200 << 10, round)).unwrap();
        drop(file);
        root.unlink(&name, false).unwrap();
        fs.sync().unwrap();
    }
    assert!(fs.stats().free_segments >= 2);
}

#[test]
fn the_cleaner_moves_live_blocks() {
    // A file that only grows leaves a little live data in every segment,
    // between the dead blocks of one rewritten over and over: segments
    // come back only if the cleaner moves the live part.
    let (device, disk) = disk(LOG_START + 8 * SEGMENT_BLOCKS);
    let fs = Lfs::mount(disk, 64, 2).unwrap();
    let root = fs.root();
    let churn = root
        .create("churn", FileType::Regular, 0o644, (0, 0))
        .unwrap();
    let keep = root
        .create("keep", FileType::Regular, 0o644, (0, 0))
        .unwrap();
    let mut kept = Vec::new();
    for round in 0..60u8 {
        churn.write_at(0, &pattern(150 << 10, round)).unwrap();
        let piece = pattern(BLOCK_SIZE, round.wrapping_add(100));
        keep.write_at(kept.len() as u64, &piece).unwrap();
        kept.extend_from_slice(&piece);
        fs.sync().unwrap();
    }
    assert!(fs.stats().cleaned > 0, "the cleaner never ran");
    let fs = Lfs::mount(crashed(&device), 64, 2).unwrap();
    let root = fs.root();
    assert!(contents(&root.lookup("keep").unwrap()) == kept);
    assert!(contents(&root.lookup("churn").unwrap()) == pattern(150 << 10, 59));
}

#[test]
fn a_full_disk_says_so_and_recovers() {
    let (_, disk) = disk(LOG_START + 8 * SEGMENT_BLOCKS);
    let fs = Lfs::mount(disk, 64, 2).unwrap();
    let root = fs.root();
    let f = root
        .create("big", FileType::Regular, 0o644, (0, 0))
        .unwrap();
    let chunk = pattern(64 << 10, 1);
    let mut written = 0u64;
    let error = loop {
        match f.write_at(written, &chunk) {
            Ok(len) => written += len as u64,
            Err(error) => break error,
        }
        assert!(written < 4 << 20, "a 2 MiB log took 4 MiB");
    };
    assert_eq!(error, Errno::ENOSPC);
    assert!(written > 512 << 10);
    // Deleting it makes room again.
    drop(f);
    root.unlink("big", false).unwrap();
    fs.sync().unwrap();
    let g = root
        .create("small", FileType::Regular, 0o644, (0, 0))
        .unwrap();
    g.write_at(0, &chunk).unwrap();
    fs.sync().unwrap();
    assert!(contents(&g) == chunk);
}

#[test]
fn rename_and_attributes_survive_a_remount() {
    let (device, disk) = disk(16 * MIB);
    {
        let fs = Lfs::mount(disk, 64, 2).unwrap();
        let root = fs.root();
        let a = root
            .create("a", FileType::Directory, 0o755, (0, 0))
            .unwrap();
        let b = root
            .create("b", FileType::Directory, 0o755, (0, 0))
            .unwrap();
        a.create("f", FileType::Regular, 0o644, (0, 0))
            .unwrap()
            .write_at(0, b"moved")
            .unwrap();
        b.create("old", FileType::Regular, 0o644, (0, 0))
            .unwrap()
            .write_at(0, b"replaced")
            .unwrap();
        a.rename("f", &b, "old").unwrap();
        let sub = a.create("sub", FileType::Directory, 0o700, (0, 0)).unwrap();
        a.rename("sub", &b, "sub").unwrap();
        assert_eq!(sub.read_dir(1).unwrap().unwrap().inode, b.metadata().inode);
        assert_eq!((a.metadata().links, b.metadata().links), (2, 3));
        assert_eq!(b.rename("old", &b, "sub").err(), Some(Errno::EISDIR));
        let file = b.lookup("old").unwrap();
        file.set_attributes(&Change {
            permissions: Some(0o600),
            uid: Some(1000),
            modified: Some(core::time::Duration::new(42, 7)),
            ..Change::default()
        })
        .unwrap();
        assert!(fs.root().statfs().unwrap().free_blocks > 0);
        fs.sync().unwrap();
    }
    let fs = Lfs::mount(crashed(&device), 64, 2).unwrap();
    let b = fs.root().lookup("b").unwrap();
    let file = b.lookup("old").unwrap();
    assert_eq!(contents(&file), b"moved");
    let metadata = file.metadata();
    assert_eq!((metadata.permissions, metadata.uid), (0o600, 1000));
    assert_eq!(metadata.times.modified, core::time::Duration::new(42, 7));
    assert_eq!(names(&fs.root().lookup("a").unwrap()), [".", ".."]);
    assert_eq!(names(&b), [".", "..", "old", "sub"]);
}

#[test]
fn fsync_survives_a_crash_without_a_checkpoint() {
    let (device, disk) = disk(16 * MIB);
    let fs = Lfs::mount(disk, 64, 4).unwrap();
    let root = fs.root();
    let sequence = fs.stats().sequence;
    let a = root.create("a", FileType::Regular, 0o644, (0, 0)).unwrap();
    a.write_at(0, b"first").unwrap();
    a.sync().unwrap();
    // A partial commit: no checkpoint.
    assert_eq!(fs.stats().sequence, sequence);
    assert_eq!(fs.stats().partials, 1);
    // A second one, big enough to cross segments, and a new directory.
    let big = pattern(150 * BLOCK_SIZE, 7);
    let dir = root
        .create("dir", FileType::Directory, 0o755, (0, 0))
        .unwrap();
    let b = dir.create("b", FileType::Regular, 0o600, (0, 0)).unwrap();
    b.write_at(0, &big).unwrap();
    a.write_at(5, b", second").unwrap();
    b.sync().unwrap();
    assert_eq!(fs.stats().partials, 2);
    // Changed after the last fsync: lost in the crash.
    a.write_at(0, b"FIRST").unwrap();
    let after = Lfs::mount(crashed(&device), 64, 4).unwrap();
    let root2 = after.root();
    assert_eq!(contents(&root2.lookup("a").unwrap()), b"first, second");
    assert_eq!(contents(&file(&root2, &["dir", "b"])), big);
    // Mounting rolled forward and wrote a checkpoint of it.
    assert_eq!(after.stats().sequence, sequence + 1);
    assert_eq!(after.stats().partials, 0);
    // So a second crash, right away, loses nothing.
    let again = Lfs::mount(crashed(&device), 64, 4).unwrap();
    assert_eq!(
        contents(&again.root().lookup("a").unwrap()),
        b"first, second"
    );
    // The space the dead headers took comes back.
    drop((root2, after));
    let root3 = again.root();
    root3.lookup("a").unwrap().truncate(0).unwrap();
    again.sync().unwrap();
}

#[test]
fn a_torn_partial_commit_is_left_out() {
    let (device, disk) = disk(16 * MIB);
    let fs = Lfs::mount(disk, 64, 4).unwrap();
    let root = fs.root();
    let a = root.create("a", FileType::Regular, 0o644, (0, 0)).unwrap();
    a.write_at(0, b"kept").unwrap();
    a.sync().unwrap();
    let state = fs.shared.state.lock();
    let first_end = (state.head_segment, state.head_offset);
    drop(state);
    a.write_at(0, b"torn").unwrap();
    a.sync().unwrap();
    // Damage a block of the second partial commit (the one after its
    // header).
    let mut image = device.image.lock().clone();
    let damaged = Superblock::segment_start(first_end.0) + u64::from(first_end.1) + 1;
    image[damaged as usize * BLOCK_SIZE + 10] ^= 0xff;
    let torn = Arc::new(Disk::new(Arc::new(MemoryDisk {
        image: SpinLock::new(image),
    })));
    let after = Lfs::mount(torn, 64, 4).unwrap();
    assert_eq!(contents(&after.root().lookup("a").unwrap()), b"kept");
    // Undamaged, both are there.
    let whole = Lfs::mount(crashed(&device), 64, 4).unwrap();
    assert_eq!(contents(&whole.root().lookup("a").unwrap()), b"torn");
}

#[test]
fn a_full_commit_after_partial_ones_ends_them() {
    let (device, disk) = disk(16 * MIB);
    let fs = Lfs::mount(disk, 64, 4).unwrap();
    let root = fs.root();
    let a = root.create("a", FileType::Regular, 0o644, (0, 0)).unwrap();
    for round in 0..5u8 {
        a.write_at(0, &[b'0' + round; 4]).unwrap();
        a.sync().unwrap();
    }
    assert_eq!(fs.stats().partials, 5);
    let free_before = fs.stats().free_segments;
    fs.sync().unwrap();
    assert_eq!(fs.stats().partials, 0);
    // fsync after the checkpoint starts again from 0, with a new key.
    a.write_at(0, b"next").unwrap();
    a.sync().unwrap();
    assert_eq!(fs.stats().partials, 1);
    let after = Lfs::mount(crashed(&device), 64, 4).unwrap();
    assert_eq!(contents(&after.root().lookup("a").unwrap()), b"next");
    assert!(after.stats().free_segments + 1 >= free_before);
}

#[test]
fn a_partial_commit_header_is_never_read_from_file_data() {
    // A file whose data is a header with everything right (sequence
    // number, key, number), which a full commit writes right after the
    // last partial commit, where the next header would be; the power goes
    // before that commit's checkpoint. The end marker the full commit
    // wrote first keeps the forged header from being read.
    let (device, disk) = disk(16 * MIB);
    let fs = Lfs::mount(disk, 64, 4).unwrap();
    let root = fs.root();
    let a = root.create("a", FileType::Regular, 0o644, (0, 0)).unwrap();
    // Made now, so that its data is all the full commit writes first.
    let b = root.create("b", FileType::Regular, 0o644, (0, 0)).unwrap();
    a.write_at(0, b"real").unwrap();
    a.sync().unwrap();
    let (sequence, key, slot) = {
        let state = fs.shared.state.lock();
        (state.sequence, state.key, state.slot)
    };
    let forged = Roll {
        sequence,
        key,
        counter: 1,
        blocks: 0,
        checksum: format::checksum_blocks(core::iter::empty()),
        next_inode: 100_000,
        entries: Vec::new(),
    };
    b.write_at(0, &forged.encode()).unwrap();
    fs.sync().unwrap();
    // The new checkpoint never made it: the old one is put back.
    let mut image = device.image.lock().clone();
    let new_slot = CHECKPOINTS[1 - slot] as usize * BLOCK_SIZE;
    image[new_slot..new_slot + BLOCK_SIZE].fill(0);
    let torn = Arc::new(Disk::new(Arc::new(MemoryDisk {
        image: SpinLock::new(image),
    })));
    let after = Lfs::mount(torn, 64, 4).unwrap();
    assert_eq!(contents(&after.root().lookup("a").unwrap()), b"real");
    assert!(after.shared.state.lock().next_inode < 100_000);
}

/// Live blocks per segment counted the slow way, from every inode, as
/// mounting without a usage table counts them. Right after a commit it is
/// what the usage table says.
fn recount(fs: &Lfs) -> Vec<u32> {
    let state = fs.shared.state.lock();
    let cache = &fs.shared.cache;
    let mut blocks: Vec<u64> = state
        .imap_blocks
        .iter()
        .chain(&state.usage_blocks)
        .chain(core::iter::once(&state.usage_index))
        .chain(&state.rolled)
        .copied()
        .collect();
    for ino in ROOT..state.imap.len() as u64 {
        let address = state.imap[ino as usize];
        if address == 0 {
            continue;
        }
        let node = state.load(cache, ino, address).unwrap();
        blocks.extend(node.pointers.iter().chain(&node.meta));
        blocks.push(address);
    }
    let mut usage = alloc::vec![0u32; state.superblock.segments as usize];
    for address in blocks {
        if let Some(segment) = state.superblock.segment_of(address) {
            usage[segment as usize] += 1;
        }
    }
    usage
}

fn usage(fs: &Lfs) -> Vec<u32> {
    fs.shared.state.lock().usage.clone()
}

#[test]
fn the_usage_table_matches_the_inodes() {
    let (device, disk) = disk(LOG_START + 24 * SEGMENT_BLOCKS);
    let fs = Lfs::mount(disk, 64, 2).unwrap();
    assert_eq!(usage(&fs), recount(&fs));
    let root = fs.root();
    let docs = root
        .create("docs", FileType::Directory, 0o755, (0, 0))
        .unwrap();
    for index in 0..20u8 {
        let name = alloc::format!("f{index}");
        let file = docs
            .create(&name, FileType::Regular, 0o644, (0, 0))
            .unwrap();
        file.write_at(0, &pattern(usize::from(index) * 3000, index))
            .unwrap();
    }
    // Past the direct blocks.
    let large = root
        .create("large", FileType::Regular, 0o644, (0, 0))
        .unwrap();
    large.write_at(0, &pattern(2 << 20, 1)).unwrap();
    fs.sync().unwrap();
    assert_eq!(usage(&fs), recount(&fs));

    docs.unlink("f3", false).unwrap();
    docs.rename("f4", &root, "moved").unwrap();
    large.truncate(5000).unwrap();
    docs.lookup("f5").unwrap().sync().unwrap();
    fs.sync().unwrap();
    assert_eq!(usage(&fs), recount(&fs));

    // Rewriting makes the cleaner run, which reads every inode; the table
    // stays right and the inodes nobody holds leave memory again.
    // A file that only grows leaves live blocks in every segment between
    // the dead ones of the file rewritten (see the cleaner's tests).
    let keep = root
        .create("keep", FileType::Regular, 0o644, (0, 0))
        .unwrap();
    for round in 0..80u8 {
        large.write_at(0, &pattern(150 << 10, round)).unwrap();
        keep.write_at(u64::from(round) * BLOCK as u64, &pattern(BLOCK, round))
            .unwrap();
        fs.sync().unwrap();
        assert_eq!(usage(&fs), recount(&fs), "round {round}");
    }
    drop(keep);
    assert!(fs.stats().cleaned > 0, "the cleaner never ran");
    let stats = fs.stats();
    assert!(stats.loaded < stats.inodes);
    drop((docs, large, root));

    // Mounting reads the table, and only the root.
    let table = usage(&fs);
    let (device, disk) = copy(&device);
    let after = Lfs::mount(disk, 64, 2).unwrap();
    assert_eq!(usage(&after), table);
    assert_eq!(after.stats().loaded, 1);
    assert_eq!(after.stats().inodes, stats.inodes);
    assert_eq!(after.stats().free_segments, stats.free_segments);
    assert_eq!(
        contents(&file(&after.root(), &["moved"])),
        pattern(4 * 3000, 4)
    );
    assert_eq!(
        after.root().lookup("docs").unwrap().lookup("f3").err(),
        Some(Errno::ENOENT)
    );
    assert_eq!(after.stats().loaded, 3);

    // Partial commits rolled forward are counted too.
    let note = after
        .root()
        .create("note", FileType::Regular, 0o644, (0, 0))
        .unwrap();
    note.write_at(0, &pattern(50_000, 3)).unwrap();
    note.sync().unwrap();
    file(&after.root(), &["moved"]).truncate(10).unwrap();
    file(&after.root(), &["moved"]).sync().unwrap();
    let rolled = Lfs::mount(crashed(&device), 64, 2).unwrap();
    assert_eq!(usage(&rolled), recount(&rolled));
    assert_eq!(
        contents(&file(&rolled.root(), &["note"])),
        pattern(50_000, 3)
    );
    assert_eq!(contents(&file(&rolled.root(), &["moved"])).len(), 10);
}

#[test]
fn open_files_without_a_name_go_after_a_crash() {
    for count in [3, MAX_ORPHANS + 5] {
        let (device, disk) = disk(16 * MIB);
        let fs = Lfs::mount(disk, 64, 2).unwrap();
        let root = fs.root();
        root.create("stays", FileType::Regular, 0o644, (0, 0))
            .unwrap();
        let mut open = Vec::new();
        for index in 0..count {
            let name = alloc::format!("o{index}");
            let file = root
                .create(&name, FileType::Regular, 0o644, (0, 0))
                .unwrap();
            file.write_at(0, &pattern(20_000, index as u8)).unwrap();
            root.unlink(&name, false).unwrap();
            open.push(file);
        }
        fs.sync().unwrap();
        // Still there for whoever has them open.
        assert_eq!(fs.stats().inodes, count + 2);
        assert_eq!(contents(&open[0]), pattern(20_000, 0));

        // The power goes while they are open.
        let (device, disk) = copy(&device);
        let after = Lfs::mount(disk, 64, 2).unwrap();
        assert_eq!(after.stats().inodes, count + 2);
        if count > MAX_ORPHANS {
            // Too many to list: mounting read every inode.
            assert_eq!(after.stats().loaded, count + 2);
        }
        after.sync().unwrap();
        assert_eq!(after.stats().inodes, 2);
        assert_eq!(usage(&after), recount(&after));
        let again = Lfs::mount(crashed(&device), 64, 2).unwrap();
        assert_eq!(again.stats().inodes, 2);
        assert_eq!(again.stats().loaded, 1);
        assert_eq!(names(&again.root()), [".", "..", "stays"]);
    }
}

#[test]
fn a_file_system_without_a_usage_table_still_mounts() {
    let (device, disk) = disk(16 * MIB);
    let fs = Lfs::mount(disk, 64, 2).unwrap();
    let root = fs.root();
    for index in 0..5u8 {
        root.create(
            &alloc::format!("f{index}"),
            FileType::Regular,
            0o644,
            (0, 0),
        )
        .unwrap()
        .write_at(0, &pattern(10_000, index))
        .unwrap();
    }
    fs.sync().unwrap();
    // Take the table out of the newest checkpoint, as one written before
    // there was a table would be.
    {
        let mut image = device.image.lock();
        let superblock = Superblock::decode(&image[..BLOCK_SIZE], 16 * MIB).unwrap();
        let slot = CHECKPOINTS[fs.shared.state.lock().slot] as usize * BLOCK_SIZE;
        let mut checkpoint =
            Checkpoint::decode(&image[slot..slot + BLOCK_SIZE], &superblock).unwrap();
        checkpoint.usage = 0;
        checkpoint.orphans = Some(Vec::new());
        image[slot..slot + BLOCK_SIZE].copy_from_slice(&checkpoint.encode());
    }
    let (device, disk) = copy(&device);
    let old = Lfs::mount(disk, 64, 2).unwrap();
    assert_eq!(old.stats().loaded, 6);
    assert_eq!(contents(&file(&old.root(), &["f4"])), pattern(10_000, 4));
    // The usage table is written with the next checkpoint.
    old.root()
        .create("new", FileType::Regular, 0o644, (0, 0))
        .unwrap();
    old.sync().unwrap();
    assert_eq!(usage(&old), recount(&old));
    let new = Lfs::mount(crashed(&device), 64, 2).unwrap();
    assert_eq!(new.stats().loaded, 1);
    assert_eq!(new.stats().inodes, 7);
    assert_eq!(usage(&new), recount(&new));
}
