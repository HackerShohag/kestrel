// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the block drivers: `virtio_blk` against a simulated
//! virtio block device (`kernel::virtio::fake`) over a byte array, used
//! through Kestrel's block layer.

use std::sync::{Arc, Mutex, Once};

use kernel::dma;
use kernel::sync::SpinLock;
use kernel::virtio::{self, fake};
use kestrel_blk::{BLOCK_SIZE, Disk, Span, genhd};
use kestrel_core::mm::pinned::PinnedPages;

/// The simulated devices and disk names are shared: one test at a time.
static SERIAL: Mutex<()> = Mutex::new(());

fn start() -> std::sync::MutexGuard<'static, ()> {
    static START: Once = Once::new();
    START.call_once(|| crate::virtio_blk::THIS_MODULE.init());
    SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// What the simulated disk saw and holds.
struct Image {
    bytes: Vec<u8>,
    /// Requests by (queue, type, sector, data bytes).
    requests: Vec<(u16, u32, u64, usize)>,
    /// Status to answer with instead of success.
    fail: Option<u8>,
    /// Answer without a status at all.
    silent: bool,
    /// Discard and write-zeroes ranges by (type, sector, sectors, flags).
    ranges: Vec<(u32, u64, u32, u32)>,
}

const F_SIZE_MAX: u64 = 1 << 1;
const F_SEG_MAX: u64 = 1 << 2;
const F_RO: u64 = 1 << 5;
const F_BLK_SIZE: u64 = 1 << 6;
const F_FLUSH: u64 = 1 << 9;
const F_MQ: u64 = 1 << 12;
const F_DISCARD: u64 = 1 << 13;
const F_WRITE_ZEROES: u64 = 1 << 14;

/// A `sectors`-sector device with `features`, `queues` queues of 16
/// entries and at most `seg_max` data segments.
fn device(
    sectors: u64,
    features: u64,
    queues: u16,
    seg_max: u32,
) -> (Arc<fake::Fake>, Arc<SpinLock<Image>>) {
    device_with_rings(sectors, features, queues, seg_max, 0)
}

/// As [`device`], offering the transport features `ring` too.
fn device_with_rings(
    sectors: u64,
    features: u64,
    queues: u16,
    seg_max: u32,
    ring: u64,
) -> (Arc<fake::Fake>, Arc<SpinLock<Image>>) {
    let image = Arc::new(SpinLock::__new(Image {
        bytes: vec![0; sectors as usize * 512],
        requests: Vec::new(),
        fail: None,
        silent: false,
        ranges: Vec::new(),
    }));
    let mut config = vec![0u8; 64];
    config[0..8].copy_from_slice(&sectors.to_le_bytes());
    config[12..16].copy_from_slice(&seg_max.to_le_bytes());
    // A segment is at most a page, where SIZE_MAX is offered.
    config[8..12].copy_from_slice(&4096u32.to_le_bytes());
    config[20..24].copy_from_slice(&512u32.to_le_bytes());
    config[34..36].copy_from_slice(&queues.to_le_bytes());
    // Discard at most 64 sectors in one range, at any sector; zero at
    // most 32.
    config[36..40].copy_from_slice(&64u32.to_le_bytes());
    config[40..44].copy_from_slice(&1u32.to_le_bytes());
    config[44..48].copy_from_slice(&1u32.to_le_bytes());
    config[48..52].copy_from_slice(&32u32.to_le_bytes());
    let served = image.clone();
    let fake = fake::add(fake::Description {
        device_type: virtio::id::BLOCK,
        features,
        config,
        queue_size: 16,
        ring_features: ring,
        serve: Box::new(move |queue, read, room| {
            let kind = u32::from_le_bytes(read[0..4].try_into().unwrap());
            let sector = u64::from_le_bytes(read[8..16].try_into().unwrap());
            let mut image = served.lock();
            let at = sector as usize * 512;
            let (reply, len) = match kind {
                0 => {
                    let len = room - 1;
                    (image.bytes[at..at + len].to_vec(), len)
                }
                1 => {
                    let data = &read[16..];
                    image.bytes[at..at + data.len()].copy_from_slice(data);
                    (Vec::new(), data.len())
                }
                11 | 13 => {
                    let range = &read[16..];
                    assert_eq!(range.len(), 16, "one range");
                    let at = u64::from_le_bytes(range[0..8].try_into().unwrap());
                    let sectors = u32::from_le_bytes(range[8..12].try_into().unwrap());
                    let flags = u32::from_le_bytes(range[12..16].try_into().unwrap());
                    let from = at as usize * 512;
                    image.bytes[from..from + sectors as usize * 512].fill(0);
                    image.ranges.push((kind, at, sectors, flags));
                    (Vec::new(), 0)
                }
                _ => (Vec::new(), 0),
            };
            image.requests.push((queue, kind, sector, len));
            let mut reply = reply;
            if !image.silent {
                reply.push(image.fail.unwrap_or(0));
            }
            Some(reply)
        }),
    });
    (fake, image)
}

fn disk(name: &str) -> Disk {
    Disk::new(genhd::find(name).expect("listed").device)
}

#[test]
fn a_virtio_disk_is_read_written_and_flushed() {
    let _serial = start();
    let (fake, image) = device(256, F_SEG_MAX | F_BLK_SIZE | F_FLUSH, 1, 8);
    assert_eq!(
        fake.status() & virtio::status::DRIVER_OK,
        virtio::status::DRIVER_OK
    );
    let disk = disk("vda");
    assert_eq!(disk.blocks(), 256 * 512 / BLOCK_SIZE as u64);
    image.lock().requests.clear();

    disk.write(3, vec![0xa5; 2 * BLOCK_SIZE]).unwrap();
    let start = 3 * BLOCK_SIZE;
    assert!(
        image.lock().bytes[start..start + 2 * BLOCK_SIZE]
            .iter()
            .all(|&b| b == 0xa5)
    );
    image.lock().bytes[7 * BLOCK_SIZE..8 * BLOCK_SIZE].fill(0x3c);
    assert_eq!(disk.read(7, 1).unwrap(), vec![0x3c; BLOCK_SIZE]);
    disk.flush().unwrap();
    assert_eq!(
        image.lock().requests,
        [
            (0, 1, 24, 2 * BLOCK_SIZE),
            (0, 0, 56, BLOCK_SIZE),
            (0, 4, 0, 0)
        ],
        "a write, a read and a flush, at 512-byte sectors"
    );

    image.lock().fail = Some(1);
    assert_eq!(
        disk.read(0, 1),
        Err(kestrel_vfs::Errno::EIO),
        "VIRTIO_BLK_S_IOERR"
    );
    image.lock().fail = Some(2);
    assert_eq!(
        disk.read(0, 1),
        Err(kestrel_vfs::Errno::EOPNOTSUPP),
        "VIRTIO_BLK_S_UNSUPP"
    );
    image.lock().fail = None;
    // Buffers are kept for later requests, with the last one's status in
    // them: without a status of its own a request has failed.
    image.lock().silent = true;
    assert_eq!(disk.read(7, 1), Err(kestrel_vfs::Errno::EIO), "no status");
    image.lock().silent = false;

    // A read's data stays in its DMA buffer until the reader lets go, and
    // no later request has the buffer meanwhile.
    let held = disk.read_data(7, 1).unwrap();
    disk.write(7, vec![0x5a; BLOCK_SIZE]).unwrap();
    for _ in 0..4 {
        assert_eq!(disk.read(7, 1).unwrap(), vec![0x5a; BLOCK_SIZE]);
    }
    let mut out = vec![0; BLOCK_SIZE];
    held.copy_to(0, &mut out).unwrap();
    assert_eq!(out, vec![0x3c; BLOCK_SIZE], "the held read kept its data");
    drop(held);
    assert_eq!(disk.read(7, 1).unwrap(), vec![0x5a; BLOCK_SIZE]);

    fake.remove();
    assert!(
        genhd::find("vda").is_none(),
        "unlisted when the device goes"
    );
    assert!(fake.resets() > 0, "the device was reset");
    assert_eq!(
        fake.status(),
        virtio::status::ACKNOWLEDGE,
        "and has no driver"
    );
    assert_eq!(disk.read(0, 1), Err(kestrel_vfs::Errno::ENXIO));
}

#[test]
fn requests_go_through_indirect_tables_and_packed_rings() {
    let _serial = start();
    let indirect = 1 << virtio::feature::RING_F_INDIRECT_DESC;
    let packed = 1 << virtio::feature::RING_PACKED;
    for (n, ring) in [indirect, packed, packed | indirect]
        .into_iter()
        .enumerate()
    {
        let (fake, image) = device_with_rings(2048, F_SEG_MAX | F_FLUSH, 1, 8, ring);
        assert_eq!(fake.accepted() & (indirect | packed), ring, "ring {n}");
        let disk = disk("vda");
        // More requests than the 16 entries of the queue, so that the
        // packed ring wraps (twice, for chains of three descriptors), of
        // several segments each.
        for round in 0..40u64 {
            let blocks = 1 + (round % 4) as usize;
            let block = round * 4;
            let data: Vec<u8> = (0..blocks * BLOCK_SIZE)
                .map(|i| (i as u64 + round) as u8)
                .collect();
            disk.write(block, data.clone()).unwrap();
            assert_eq!(
                disk.read(block, blocks).unwrap(),
                data,
                "ring {n} round {round}"
            );
        }
        disk.flush().unwrap();
        assert_eq!(image.lock().requests.last().map(|r| r.1), Some(4));
        // Every request is a chain of a header, data and a status: with
        // indirect descriptors each took a table.
        let chains = image.lock().requests.len() as u32;
        let tables = if ring & indirect != 0 { chains } else { 0 };
        assert_eq!(fake.indirect_chains(), tables, "ring {n}");
        fake.remove();
    }
}

#[test]
fn requests_go_to_the_queue_of_their_cpu_and_are_split_to_the_limits() {
    let _serial = start();
    let (fake, image) = device(64, F_SEG_MAX | F_MQ, 2, 1);
    assert_eq!(
        fake.queues(),
        1,
        "one queue per CPU at most: the host has one"
    );
    let name = genhd::disks()
        .into_iter()
        .rev()
        .find(|entry| entry.name.starts_with("vd") && entry.parent.is_none())
        .unwrap()
        .name;
    let disk = disk(&name);
    disk.read(1, 1).unwrap();
    assert_eq!(image.lock().requests.last().unwrap().0, 0);
    // A page is a segment, as in Linux: with seg_max = 1 the block layer
    // sends four pages as four requests.
    image.lock().requests.clear();
    disk.read(0, 4).unwrap();
    let sectors: Vec<u64> = image.lock().requests.iter().map(|r| r.2).collect();
    assert_eq!(sectors, [0, 8, 16, 24]);
    fake.remove();

    let (fake, image) = device(64, F_SEG_MAX | F_SIZE_MAX, 1, 2);
    let name = genhd::disks()
        .into_iter()
        .rev()
        .find(|entry| entry.name.starts_with("vd") && entry.parent.is_none())
        .unwrap()
        .name;
    let disk = self::disk(&name);
    image.lock().requests.clear();
    disk.read(0, 3).unwrap();
    let pieces: Vec<(u64, usize)> = image.lock().requests.iter().map(|r| (r.2, r.3)).collect();
    assert_eq!(
        pieces,
        [(0, 2 * 4096), (16, 4096)],
        "three pages are three segments, one more than the device takes"
    );
    fake.remove();
}

#[test]
fn a_read_only_device_makes_a_read_only_disk_and_flushes_only_reach_a_write_cache() {
    let _serial = start();
    let (fake, image) = device(64, F_RO, 1, 0);
    let name = genhd::disks()
        .into_iter()
        .rev()
        .find(|entry| entry.name.starts_with("vd") && entry.parent.is_none())
        .unwrap()
        .name;
    let disk = disk(&name);
    assert!(disk.read_only());
    assert_eq!(
        disk.write(0, vec![1; BLOCK_SIZE]),
        Err(kestrel_vfs::Errno::EROFS)
    );
    image.lock().requests.clear();
    disk.flush().unwrap();
    assert!(
        image.lock().requests.is_empty(),
        "no FLUSH feature, no flush request"
    );
    fake.remove();
}

#[test]
fn disks_are_named_as_linux_names_them() {
    let _serial = start();
    let (first, _) = device(8, 0, 1, 0);
    let (second, _) = device(8, 0, 1, 0);
    let names: Vec<String> = genhd::disks()
        .into_iter()
        .filter(|entry| entry.name.starts_with("vd"))
        .map(|entry| entry.name)
        .collect();
    assert!(
        names.contains(&"vda".into()) && names.contains(&"vdb".into()),
        "{names:?}"
    );
    first.remove();
    let (third, _) = device(8, 0, 1, 0);
    assert!(genhd::find("vda").is_some(), "a freed index is used again");
    second.remove();
    third.remove();
}

/// What a read of the configfs file gives.
fn show(directory: &std::sync::Arc<dyn kestrel_vfs::Inode>, name: &str) -> String {
    let mut buffer = [0u8; 4096];
    let file = directory.lookup(name).expect("an attribute");
    let len = file.read_at(0, &mut buffer).unwrap();
    String::from_utf8(buffer[..len].to_vec()).unwrap()
}

/// Write `text` to the configfs file, as `echo` does.
fn store(
    directory: &std::sync::Arc<dyn kestrel_vfs::Inode>,
    name: &str,
    text: &str,
) -> kestrel_vfs::Result<usize> {
    let file = directory.lookup(name).expect("an attribute");
    file.truncate(0)?;
    file.write_at(0, text.as_bytes())
}

/// Linux's rnull, as its users drive it: `mkdir` a device under
/// `/sys/kernel/config/rnull`, set its size, block size and interrupt
/// mode, power it on, and a disk of that name appears that completes
/// every request; settings refuse changes while it is on; powered off or
/// removed, the disk goes.
#[test]
fn rnull_makes_disks_through_configfs() {
    use kestrel_vfs::{Errno, FileType};
    let _serial = start();
    crate::rnull::THIS_MODULE.start().unwrap();
    let rnull = kernel::configfs::root().lookup("rnull").unwrap();
    assert_eq!(
        show(&rnull, "features"),
        "blocksize,size,rotational,irqmode\n"
    );

    for (name, irqmode) in [("nullb0", "0"), ("nullb1", "1")] {
        let device = rnull
            .create(name, FileType::Directory, 0o755, (0, 0))
            .unwrap();
        assert_eq!(show(&device, "power"), "0\n");
        assert_eq!(show(&device, "blocksize"), "4096\n");
        assert_eq!(show(&device, "size"), "4096\n");
        store(&device, "size", "16\n").unwrap();
        assert_eq!(store(&device, "blocksize", "1000\n"), Err(Errno::EINVAL));
        store(&device, "blocksize", "512\n").unwrap();
        assert_eq!(store(&device, "irqmode", "2\n"), Err(Errno::EINVAL));
        store(&device, "irqmode", irqmode).unwrap();
        assert_eq!(store(&device, "power", "maybe"), Err(Errno::EINVAL));
        store(&device, "power", "1\n").unwrap();
        assert_eq!(show(&device, "power"), "1\n");
        assert_eq!(store(&device, "size", "32\n"), Err(Errno::EBUSY));
        assert_eq!(show(&device, "irqmode"), format!("{irqmode}\n"));

        let entry = genhd::find(name).expect("powered on, the disk is listed");
        assert_eq!(entry.device.logical_block_size(), 512);
        let disk = Disk::new(entry.device);
        assert_eq!(disk.blocks(), (16 << 20) / BLOCK_SIZE as u64);
        disk.write(5, vec![0x5a; BLOCK_SIZE]).unwrap();
        assert_eq!(disk.read(5, 2).unwrap().len(), 2 * BLOCK_SIZE);
        disk.flush().unwrap();
    }

    let nullb0 = rnull.lookup("nullb0").unwrap();
    store(&nullb0, "power", "off").unwrap();
    assert!(genhd::find("nullb0").is_none(), "powered off, it goes");
    store(&nullb0, "size", "8").unwrap();
    store(&nullb0, "power", "on").unwrap();
    assert_eq!(
        Disk::new(genhd::find("nullb0").unwrap().device).blocks(),
        (8 << 20) / BLOCK_SIZE as u64
    );
    // Taking the device away takes the disk with it (once nothing holds
    // its directory, as an open descriptor would).
    drop(nullb0);
    rnull.unlink("nullb0", true).unwrap();
    assert!(genhd::find("nullb0").is_none());
    assert!(genhd::find("nullb1").is_some());
    crate::rnull::THIS_MODULE.exit();
    assert!(
        genhd::find("nullb1").is_none(),
        "the module ends, its disks go"
    );
    assert!(kernel::configfs::root().lookup("rnull").is_err());
}

#[test]
fn discards_and_write_zeroes_go_to_the_device_as_ranges() {
    let _serial = start();
    let (fake, image) = device(
        512,
        F_SEG_MAX | F_BLK_SIZE | F_DISCARD | F_WRITE_ZEROES,
        1,
        8,
    );
    assert_eq!(
        fake.accepted() & (F_DISCARD | F_WRITE_ZEROES),
        F_DISCARD | F_WRITE_ZEROES
    );
    let vda = disk("vda");
    assert_eq!(
        (vda.max_discard_sectors(), vda.max_write_zeroes_sectors()),
        (64, 32)
    );
    image.lock().bytes.fill(0x5a);
    image.lock().requests.clear();
    vda.issue_discard(8, 100).unwrap();
    let flags = |nounmap| kestrel_blk::ZeroFlags {
        nounmap,
        nofallback: false,
    };
    vda.issue_zeroout(200, 40, flags(true)).unwrap();
    vda.issue_zeroout(300, 8, flags(false)).unwrap();
    let image = image.lock();
    assert_eq!(
        image.ranges,
        [
            (11, 8, 64, 0),
            (11, 72, 36, 0),
            (13, 200, 32, 0),
            (13, 232, 8, 0),
            (13, 300, 8, 1)
        ],
        "split to the device's limits, unmapping only when allowed"
    );
    // The header's sector is 0 for both, as Linux sends them.
    assert!(image.requests.iter().all(|&(_, _, sector, _)| sector == 0));
    assert!(image.bytes[8 * 512..108 * 512].iter().all(|&b| b == 0));
    assert_eq!(image.bytes[108 * 512], 0x5a);
    drop(image);
    fake.remove();

    // A device without them gets none: zeros are written instead.
    let (fake, image) = device(512, F_SEG_MAX | F_BLK_SIZE, 1, 8);
    let plain = disk("vda");
    assert_eq!(plain.max_discard_sectors(), 0);
    image.lock().bytes.fill(0x5a);
    plain.issue_zeroout(16, 8, flags(false)).unwrap();
    assert!(image.lock().ranges.is_empty());
    assert!(
        image.lock().bytes[16 * 512..24 * 512]
            .iter()
            .all(|&b| b == 0)
    );
    fake.remove();
}

/// Pages of a program's, filled with `byte`, that a device may write if
/// `written`.
fn program(pages: usize, byte: u8, written: bool) -> Arc<PinnedPages> {
    PinnedPages::from_bytes(vec![byte; pages * BLOCK_SIZE], written)
}

fn bytes_of(pages: &PinnedPages) -> Vec<u8> {
    let mut bytes = vec![0; pages.len()];
    pages.read(0, &mut bytes);
    bytes
}

#[test]
fn a_transfer_in_place_moves_a_programs_memory_itself() {
    let _serial = start();
    let (fake, image) = device(2048, F_SEG_MAX | F_BLK_SIZE, 1, 40);
    let disk = disk("vda");
    assert_eq!(disk.max_blocks_in_place(), 40, "a page a segment");
    image.lock().requests.clear();
    const LEN: usize = 16 * BLOCK_SIZE;

    // Unaligned within its pages, as a program's buffer may be.
    let source = program(17, 0x11, false);
    let from = Span::new(source.clone(), 512, LEN).unwrap();
    let (made, before) = (dma::fake::allocations(), dma::fake::mapped_in_place());
    disk.transfer(true, 2, &from).unwrap();
    assert!(
        image.lock().bytes[2 * BLOCK_SIZE..18 * BLOCK_SIZE]
            .iter()
            .all(|&byte| byte == 0x11)
    );
    let target = program(17, 0xee, true);
    let to = Span::new(target.clone(), 1024, LEN).unwrap();
    disk.transfer(false, 3, &to).unwrap();
    let got = bytes_of(&target);
    let is = |range: core::ops::Range<usize>, value| got[range].iter().all(|&b| b == value);
    assert!(is(0..1024, 0xee), "before it");
    assert!(is(1024..1024 + 15 * BLOCK_SIZE, 0x11));
    assert!(is(1024 + 15 * BLOCK_SIZE..1024 + LEN, 0), "never written");
    assert!(is(1024 + LEN..17 * BLOCK_SIZE, 0xee), "after it");
    assert_eq!(
        image.lock().requests,
        [(0, 1, 16, LEN), (0, 0, 24, LEN)],
        "each in one request"
    );
    assert!(dma::fake::allocations() >= made + 2, "both were mapped");
    assert_eq!(
        dma::fake::mapped_in_place(),
        before,
        "and no mapping is left"
    );

    // A failure is the submitter's to hear of, and leaves no mapping.
    image.lock().fail = Some(1);
    assert_eq!(disk.transfer(false, 0, &to), Err(kestrel_vfs::Errno::EIO));
    image.lock().fail = None;
    assert_eq!(dma::fake::mapped_in_place(), before);

    // Less than is worth a mapping is copied, and comes to the same.
    let little = Span::new(target.clone(), 100, 2 * BLOCK_SIZE).unwrap();
    disk.transfer(false, 17, &little).unwrap();
    let got = bytes_of(&target);
    let is = |range: core::ops::Range<usize>, value| got[range].iter().all(|&b| b == value);
    assert!(is(100..100 + BLOCK_SIZE, 0x11));
    assert!(is(100 + BLOCK_SIZE..100 + 2 * BLOCK_SIZE, 0));
    let little = Span::new(source.clone(), 100, BLOCK_SIZE).unwrap();
    disk.transfer(true, 40, &little).unwrap();
    assert!(
        image.lock().bytes[40 * BLOCK_SIZE..41 * BLOCK_SIZE]
            .iter()
            .all(|&byte| byte == 0x11)
    );

    // Memory not held for writing takes no read; what is outside the disk
    // is refused.
    assert_eq!(
        disk.transfer(false, 0, &from),
        Err(kestrel_vfs::Errno::EINVAL)
    );
    assert_eq!(
        disk.transfer(false, disk.blocks() - 3, &to),
        Err(kestrel_vfs::Errno::EIO)
    );
    fake.remove();
}

#[test]
fn a_transfer_in_place_is_split_to_the_segments_the_device_takes() {
    let _serial = start();
    // Segments of a page, two of them.
    let (fake, image) = device(64, F_SEG_MAX | F_SIZE_MAX, 1, 2);
    let name = genhd::disks()
        .into_iter()
        .rev()
        .find(|entry| entry.name.starts_with("vd") && entry.parent.is_none())
        .unwrap()
        .name;
    let disk = disk(&name);
    for (block, chunk) in image.lock().bytes.chunks_mut(BLOCK_SIZE).enumerate() {
        chunk.fill(block as u8 + 1);
    }
    image.lock().requests.clear();
    let target = program(5, 0, true);
    disk.transfer(
        false,
        1,
        &Span::new(target.clone(), 0, 5 * BLOCK_SIZE).unwrap(),
    )
    .unwrap();
    let pieces: Vec<(u64, usize)> = image.lock().requests.iter().map(|r| (r.2, r.3)).collect();
    assert_eq!(pieces, [(8, 2 * 4096), (24, 2 * 4096), (40, 4096)]);
    for (page, bytes) in bytes_of(&target).chunks(BLOCK_SIZE).enumerate() {
        assert!(bytes.iter().all(|&byte| byte == page as u8 + 2));
    }
    fake.remove();
}
