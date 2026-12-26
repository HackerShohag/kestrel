// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the shell: a driver over a byte array that holds requests,
//! refuses them and dies on demand.

use super::*;
use crate::{BLOCK_SIZE, Disk, genhd};
use kestrel_core::mm::pinned::PinnedPages;

/// The disk behind the driver, which survives it.
type Image = Arc<SpinLock<Vec<u8>>>;

struct Driver {
    image: Image,
    state: SpinLock<State>,
}

#[derive(Default)]
struct State {
    dead: bool,
    /// Keep requests for [`Driver::finish`] instead of doing them at once.
    hold: bool,
    /// Hand back what is read in place instead of putting it there.
    copy: bool,
    /// Refuse this many requests for now.
    busy: u32,
    held: Vec<(Parcel, Ticket)>,
    /// Blocks in the order they were issued.
    seen: Vec<u64>,
}

impl Driver {
    fn new(image: &Image) -> Arc<Driver> {
        Arc::new(Driver {
            image: image.clone(),
            state: SpinLock::new(State::default()),
        })
    }

    fn perform(&self, parcel: &Parcel) -> Option<Data> {
        let at = parcel.block as usize * BLOCK_SIZE;
        let mut image = self.image.lock();
        if let Some(span) = &parcel.span {
            let bytes = &mut image[at..at + parcel.len];
            let copy = self.state.lock().copy;
            return span.try_with(|span| match parcel.operation {
                Operation::Write => {
                    span.read(0, bytes);
                    None
                }
                _ if copy => Some(Data::from(bytes.to_vec())),
                _ => {
                    span.write(0, bytes);
                    None
                }
            })?;
        }
        match parcel.operation {
            Operation::Write => {
                parcel
                    .data
                    .as_ref()
                    .expect("a write has data")
                    .try_with(|data| image[at..at + data.len()].copy_from_slice(data));
                None
            }
            Operation::Read => Some(Data::from(image[at..at + parcel.len].to_vec())),
            _ => None,
        }
    }

    /// Finish what it holds, the newest first.
    fn finish(&self) {
        let held = core::mem::take(&mut self.state.lock().held);
        for (parcel, ticket) in held.into_iter().rev() {
            let data = self.perform(&parcel);
            ticket.complete(Ok(data));
        }
    }

    /// Fail as a driver in a domain does: whatever it has is lost.
    fn die(&self, shell: &Arc<Shell>, epoch: u64) -> Vec<(Parcel, Ticket)> {
        let held = {
            let mut state = self.state.lock();
            state.dead = true;
            core::mem::take(&mut state.held)
        };
        shell.detach(epoch);
        held
    }
}

impl Backend for Arc<Driver> {
    fn issue(&self, _queue: usize, parcel: Parcel, ticket: Ticket) -> Option<Issue> {
        {
            let mut state = self.state.lock();
            if state.dead {
                return None;
            }
            if state.busy > 0 {
                state.busy -= 1;
                return Some(Issue::Again);
            }
            state.seen.push(parcel.block);
            if state.hold {
                state.held.push((parcel, ticket));
                return Some(Issue::Taken);
            }
        }
        let data = self.perform(&parcel);
        ticket.complete(Ok(data));
        Some(Issue::Taken)
    }
}

const BLOCKS: u64 = 64;

fn geometry() -> Geometry {
    Geometry {
        blocks: BLOCKS,
        queues: 1,
        depth: 8,
        logical_block_size: 512,
        max_blocks: 16,
        max_blocks_in_place: 4,
        read_only: false,
        write_cache: true,
        max_discard_sectors: 0,
        discard_granularity: 512,
        max_write_zeroes_sectors: 0,
    }
}

fn image() -> Image {
    Arc::new(SpinLock::new(alloc::vec![0; BLOCKS as usize * BLOCK_SIZE]))
}

/// Attach `driver` as `name` of domain `home`: the shell and the number of
/// the attachment.
fn attached(home: u64, name: &str, driver: &Arc<Driver>) -> Result<(Arc<Shell>, u64)> {
    let mut got = None;
    attach(
        Some(home),
        name,
        geometry(),
        Arc::new(driver.clone()),
        |shell, epoch| got = Some((shell, epoch)),
    )?;
    Ok(got.expect("the watcher was called"))
}

fn write(block: u64, byte: u8) -> Request {
    Request {
        operation: Operation::Write,
        block,
        data: alloc::vec![byte; BLOCK_SIZE],
    }
}

fn read(block: u64) -> Request {
    Request {
        operation: Operation::Read,
        block,
        data: alloc::vec![0; BLOCK_SIZE],
    }
}

fn disk(name: &str) -> Disk {
    Disk::new(genhd::find(name).expect("listed").device)
}

#[test]
fn requests_outlive_the_driver() {
    let image = image();
    let first = Driver::new(&image);
    let (shell, epoch) = attached(1001, "shell-a", &first).unwrap();
    let disk = disk("shell-a");
    first.state.lock().hold = true;
    let pending: Vec<Completion> = [write(3, 0x33), write(1, 0x11), read(2)]
        .into_iter()
        .map(|request| disk.submit(request).unwrap())
        .collect();
    let lost = first.die(&shell, epoch);
    // What comes while there is no driver waits as well.
    let late = disk.submit(write(2, 0x22)).unwrap();
    assert!(pending.iter().chain([&late]).all(|done| !done.is_done()));
    // What the dead driver still does counts for nothing.
    for (_, ticket) in lost {
        ticket.complete(Err(Errno::EIO));
    }
    assert!(pending.iter().all(|done| !done.is_done()));

    let second = Driver::new(&image);
    let (again, _) = attached(1001, "shell-a", &second).unwrap();
    assert!(Arc::ptr_eq(&again, &shell), "the disk is the one it was");
    assert_eq!(second.state.lock().seen, [3, 1, 2, 2], "in their order");
    assert_eq!(shell.replayed(), 3);
    let mut results: Vec<Vec<u8>> = pending.into_iter().map(|p| p.wait().unwrap()).collect();
    // A write gives its buffer back, and the read came before the write.
    assert_eq!(results.remove(0), alloc::vec![0x33; BLOCK_SIZE]);
    assert_eq!(results.remove(1), alloc::vec![0; BLOCK_SIZE]);
    late.wait().unwrap();
    let bytes = disk.submit(read(2)).unwrap().wait().unwrap();
    assert_eq!(bytes, alloc::vec![0x22; BLOCK_SIZE]);
    unlist(Some(1001), "shell-a");
    assert!(genhd::find("shell-a").is_none());
}

#[test]
fn a_driver_that_never_comes_back_fails_its_requests() {
    let image = image();
    let driver = Driver::new(&image);
    let (shell, epoch) = attached(1002, "shell-b", &driver).unwrap();
    let disk = disk("shell-b");
    driver.state.lock().hold = true;
    let pending = disk.submit(read(0)).unwrap();
    driver.die(&shell, epoch);
    assert!(!pending.is_done());
    abandon(1002);
    assert_eq!(pending.wait().unwrap_err(), Errno::EIO);
    assert_eq!(
        disk.submit(read(0)).unwrap().wait().unwrap_err(),
        Errno::EIO
    );
    // Unless it does after all.
    attached(1002, "shell-b", &Driver::new(&image)).unwrap();
    assert!(disk.submit(read(0)).unwrap().wait().is_ok());
    unlist(Some(1002), "shell-b");
    assert_eq!(
        disk.submit(read(0)).unwrap().wait().unwrap_err(),
        Errno::ENXIO
    );
}

#[test]
fn a_request_that_kills_every_driver_fails() {
    let image = image();
    let mut driver = Driver::new(&image);
    let (shell, mut epoch) = attached(1003, "shell-c", &driver).unwrap();
    let disk = disk("shell-c");
    driver.state.lock().hold = true;
    let poison = disk.submit(read(7)).unwrap();
    for round in 1..=MAX_ISSUES {
        assert!(!poison.is_done(), "round {round}");
        driver.die(&shell, epoch);
        driver = Driver::new(&image);
        driver.state.lock().hold = true;
        epoch = attached(1003, "shell-c", &driver).unwrap().1;
    }
    assert_eq!(poison.wait().unwrap_err(), Errno::EIO);
    assert!(driver.state.lock().seen.is_empty(), "it is not asked again");
    unlist(Some(1003), "shell-c");
}

#[test]
fn a_driver_that_dies_while_its_disk_is_scanned_has_no_disk() {
    /// Dies at the first request.
    struct Mortal(SpinLock<Option<(Arc<Shell>, u64)>>);
    impl Backend for Arc<Mortal> {
        fn issue(&self, _: usize, _: Parcel, _: Ticket) -> Option<Issue> {
            let watched = self.0.lock().take();
            if let Some((shell, epoch)) = watched {
                shell.detach(epoch);
            }
            None
        }
    }
    let mortal = Arc::new(Mortal(SpinLock::new(None)));
    let result = attach(
        Some(1004),
        "shell-d",
        geometry(),
        Arc::new(mortal.clone()),
        |shell, epoch| *mortal.0.lock() = Some((shell, epoch)),
    );
    assert_eq!(result.unwrap_err(), Errno::EIO);
    assert!(genhd::find("shell-d").is_none() && of(1004).is_empty());
    // The next one starts from nothing.
    attached(1004, "shell-d", &Driver::new(&image())).unwrap();
    unlist(Some(1004), "shell-d");
}

#[test]
fn a_disk_of_another_size_is_another_disk() {
    let image = image();
    let driver = Driver::new(&image);
    let (shell, epoch) = attached(1005, "shell-e", &driver).unwrap();
    let old = disk("shell-e");
    driver.state.lock().hold = true;
    let pending = old.submit(read(0)).unwrap();
    driver.die(&shell, epoch);
    let mut other = geometry();
    other.blocks -= 1;
    let mut new = None;
    attach(
        Some(1005),
        "shell-e",
        other,
        Arc::new(Driver::new(&image)),
        |shell, _| new = Some(shell),
    )
    .unwrap();
    assert!(!Arc::ptr_eq(&new.unwrap(), &shell));
    assert_eq!(pending.wait().unwrap_err(), Errno::ENXIO);
    assert_eq!(
        old.submit(read(0)).unwrap().wait().unwrap_err(),
        Errno::ENXIO
    );
    assert_eq!(disk("shell-e").blocks(), BLOCKS - 1);
    unlist(Some(1005), "shell-e");
}

#[test]
fn an_unlisted_disk_lets_its_driver_finish_and_then_goes() {
    let image = image();
    let driver = Driver::new(&image);
    let (shell, _) = attached(1006, "shell-f", &driver).unwrap();
    let disk = disk("shell-f");
    driver.state.lock().hold = true;
    let pending = disk.submit(write(5, 0x55)).unwrap();
    unlist(Some(1006), "shell-f");
    assert_eq!(
        disk.submit(read(0)).unwrap().wait().unwrap_err(),
        Errno::ENXIO
    );
    assert!(!pending.is_done());
    driver.finish();
    pending.wait().unwrap();
    assert_eq!(image.lock()[5 * BLOCK_SIZE], 0x55);
    drop(disk);
    assert_eq!(Arc::strong_count(&shell), 1, "nothing else holds the shell");
}

#[test]
fn a_busy_driver_is_asked_again() {
    let driver = Driver::new(&image());
    attached(1007, "shell-g", &driver).unwrap();
    let disk = disk("shell-g");
    driver.state.lock().busy = 3;
    let (before, shell) = (driver.state.lock().seen.len(), of(1007).remove(0));
    disk.submit(write(1, 1)).unwrap().wait().unwrap();
    assert_eq!(driver.state.lock().seen.len(), before + 1);
    assert_eq!(shell.replayed(), 0, "that is no replay");
    unlist(Some(1007), "shell-g");
}

/// Drivers that die at random moments, some having done requests that they
/// never finished: what is read is what was written last.
#[test]
fn contents_survive_drivers_that_die_at_random() {
    let mut random = 0x2545_F491_4F6C_DD1D_u64;
    let mut next = |below: u64| {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        random % below
    };
    let image = image();
    let mut model = alloc::vec![0u8; BLOCKS as usize];
    let mut driver = Driver::new(&image);
    let (shell, mut epoch) = attached(1008, "shell-h", &driver).unwrap();
    let disk = disk("shell-h");
    for round in 0..500u32 {
        driver.state.lock().hold = true;
        // Different blocks, as nobody writes one twice at a time.
        let first = next(BLOCKS - 8);
        let writes: Vec<(u64, u8)> = (0..1 + next(6))
            .map(|i| (first + i, next(256) as u8))
            .collect();
        let pending: Vec<Completion> = writes
            .iter()
            .map(|&(block, byte)| disk.submit(write(block, byte)).unwrap())
            .collect();
        for _ in 0..next(3) {
            let lost = driver.die(&shell, epoch);
            // The device may have done some of them, only nobody was told.
            for (parcel, ticket) in lost {
                if next(2) == 0 {
                    driver.perform(&parcel);
                    ticket.complete(Ok(None));
                }
            }
            driver = Driver::new(&image);
            driver.state.lock().hold = true;
            epoch = attached(1008, "shell-h", &driver).unwrap().1;
        }
        driver.finish();
        for done in pending {
            assert!(done.is_done(), "round {round}");
            done.wait().unwrap();
        }
        for (block, byte) in writes {
            model[block as usize] = byte;
        }
        driver.state.lock().hold = false;
        let block = next(BLOCKS);
        let bytes = disk.submit(read(block)).unwrap().wait().unwrap();
        assert_eq!(bytes, alloc::vec![model[block as usize]; BLOCK_SIZE]);
    }
    assert!(shell.replayed() > 500);
    unlist(Some(1008), "shell-h");
}

#[test]
fn a_transfer_in_place_outlives_the_driver_and_keeps_its_memory() {
    let image = image();
    let first = Driver::new(&image);
    let (shell, epoch) = attached(90, "place", &first).unwrap();
    let whole = PinnedPages::from_bytes(alloc::vec![7; 2 * BLOCK_SIZE], true);
    let span = Span::new(whole.clone(), 0, 2 * BLOCK_SIZE).unwrap();
    first.state.lock().hold = true;
    let done = Completion::new();
    shell.submit_in_place(
        0,
        Transfer {
            write: true,
            block: 5,
            span: span.clone(),
        },
        done.clone(),
    );
    let lost = first.die(&shell, epoch);
    assert!(!done.is_done(), "it waits for the next driver");
    let second = Driver::new(&image);
    attached(90, "place", &second).unwrap();
    assert!(done.is_done());
    done.wait_data().unwrap();
    assert!(
        image.lock()[5 * BLOCK_SIZE..7 * BLOCK_SIZE]
            .iter()
            .all(|&byte| byte == 7)
    );
    // The dead driver's names for the memory are worth nothing.
    let (parcel, _) = &lost[0];
    assert!(
        parcel
            .span
            .as_ref()
            .is_some_and(|span| span.try_with(|_| ()).is_none())
    );
    drop(span);
    assert_eq!(Arc::strong_count(&whole), 1, "nobody holds the pages");

    // Longer than the driver takes at once, and handed back by it instead
    // of put in place: the block layer does that.
    second.state.lock().copy = true;
    for block in 0..6u8 {
        image.lock()[block as usize * BLOCK_SIZE..][..BLOCK_SIZE].fill(block);
    }
    let whole = PinnedPages::from_bytes(alloc::vec![0xff; 7 * BLOCK_SIZE], true);
    let span = Span::new(whole.clone(), 100, 6 * BLOCK_SIZE).unwrap();
    disk("place").transfer(false, 0, &span).unwrap();
    let mut got = alloc::vec![0; 7 * BLOCK_SIZE];
    whole.read(0, &mut got);
    assert!(got[..100].iter().all(|&byte| byte == 0xff));
    for block in 0..6 {
        assert!(
            got[100 + block * BLOCK_SIZE..][..BLOCK_SIZE]
                .iter()
                .all(|&byte| byte == block as u8)
        );
    }
    assert!(got[100 + 6 * BLOCK_SIZE..].iter().all(|&byte| byte == 0xff));
    unlist(Some(90), "place");
}
