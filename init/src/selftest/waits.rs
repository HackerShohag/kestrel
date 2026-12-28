// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-tests for waiting on files: a wait hears of the changes of its own
//! files, all of them, and is left alone by those of others.

use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use core::time::Duration;

use kestrel_core::{task, time};
use kestrel_linux::events::EventFd;
use kestrel_linux::file::File;
use kestrel_linux::pipe::open_fifo;
use kestrel_linux::poll;
use kestrel_linux::socket::{self, SocketFile};
use kestrel_net::{Endpoint, Family, Kind, LOOPBACK};
use kestrel_vfs::{FileType, ramfs};

/// How long a wait that should end soon goes on.
const LIMIT: Duration = Duration::from_secs(10);

fn text(error: kestrel_vfs::Errno) -> String {
    alloc::format!("{error:?}")
}

/// A datagram socket on loopback, and where it is.
fn datagram_socket() -> Result<(Arc<SocketFile>, Endpoint), String> {
    let file = SocketFile::new(socket::stack().clone(), Family::V4, Kind::Datagram);
    file.socket()
        .bind(Endpoint {
            address: LOOPBACK,
            port: 0,
        })
        .map_err(text)?;
    let local = file.socket().local();
    Ok((Arc::new(file), local))
}

pub fn traffic_of_others_wakes_nobody() -> Result<(), String> {
    const PACKETS: usize = 2000;
    let (quiet, _) = datagram_socket()?;
    let (busy, busy_at) = datagram_socket()?;
    let looks = Arc::new(AtomicUsize::new(0));
    let stop = Arc::new(AtomicBool::new(false));
    let waiter = {
        let (quiet, looks, stop) = (quiet.clone(), looks.clone(), stop.clone());
        kestrel_sched::spawn("quiet", move || {
            poll::wait_on(&[quiet.wait_key()], Some(LIMIT), || {
                looks.fetch_add(1, Ordering::SeqCst);
                quiet.readiness().readable || stop.load(Ordering::SeqCst)
            });
        })
        .ok_or("out of memory")?
    };
    while looks.load(Ordering::SeqCst) == 0 {
        kestrel_sched::sleep(Duration::from_millis(1));
    }
    kestrel_sched::sleep(Duration::from_millis(5));
    let before = looks.load(Ordering::SeqCst);
    let mut buffer = [0u8; 16];
    let mut result = Ok(());
    for _ in 0..PACKETS {
        result = busy
            .socket()
            .send_to(b"traffic", Some(busy_at), false)
            .and_then(|_| busy.try_read(&mut buffer))
            .map(|_| ())
            .map_err(text);
        if result.is_err() {
            break;
        }
    }
    let woken = looks.load(Ordering::SeqCst) - before;
    stop.store(true, Ordering::SeqCst);
    poll::notify();
    waiter.join();
    result?;
    // Signals and the like wake every wait; there are few of them.
    check!(
        woken < PACKETS / 50,
        "{PACKETS} packets for another socket woke a wait {woken} times"
    );
    Ok(())
}

/// Two tasks that wait for each other, by `there` and `back`, many times: a
/// lost wake-up stops them.
fn ping_pong(
    what: &str,
    there: impl Fn() -> Result<(), String> + Send + 'static,
    back: impl Fn() -> Result<(), String>,
) -> Result<(), String> {
    const ROUNDS: usize = 3000;
    let failed = Arc::new(AtomicBool::new(false));
    let done = Arc::new(AtomicUsize::new(0));
    let other = {
        let (failed, done) = (failed.clone(), done.clone());
        kestrel_sched::spawn("pong", move || {
            for _ in 0..ROUNDS {
                if there().is_err() {
                    failed.store(true, Ordering::SeqCst);
                    return;
                }
                done.fetch_add(1, Ordering::SeqCst);
            }
        })
        .ok_or("out of memory")?
    };
    for round in 0..ROUNDS {
        back().map_err(|error| alloc::format!("{what}, round {round}: {error}"))?;
    }
    other.join();
    check!(
        !failed.load(Ordering::SeqCst),
        "{what}: the other end failed"
    );
    check!(done.load(Ordering::SeqCst) == ROUNDS, "{what}: rounds lost");
    Ok(())
}

/// Wait for `file` to be readable, and read it. That it is readable after
/// [`LIMIT`], but nobody said so, is an error.
fn read(file: &dyn File) -> Result<(), String> {
    let start = time::now();
    poll::wait_on(&[file.wait_key()], Some(LIMIT), || {
        file.readiness().readable
    });
    check!(time::now() - start < LIMIT, "a wake-up was lost");
    let mut buffer = [0u8; 16];
    file.try_read(&mut buffer).map(|_| ()).map_err(text)
}

pub fn no_wake_up_is_lost() -> Result<(), String> {
    let (a, b) = (
        Arc::new(EventFd::new(0, false)),
        Arc::new(EventFd::new(0, false)),
    );
    let one = 1u64.to_le_bytes();
    let (c, d) = (a.clone(), b.clone());
    ping_pong(
        "event counters",
        move || {
            read(&*c)?;
            d.write(&one).map(|_| ()).map_err(text)
        },
        || {
            a.write(&one).map_err(text)?;
            read(&*b)
        },
    )?;

    let (a, a_at) = datagram_socket()?;
    let (b, b_at) = datagram_socket()?;
    let (c, d) = (a.clone(), b.clone());
    let send = |file: &SocketFile, to| {
        file.socket()
            .send_to(b"ball", Some(to), false)
            .map(|_| ())
            .map_err(text)
    };
    ping_pong(
        "datagram sockets",
        move || {
            read(&*c)?;
            send(&c, b_at)
        },
        || {
            send(&d, a_at)?;
            read(&*b)
        },
    )
}

/// A reader waiting for a FIFO's other end goes on when a writer came, also
/// one that has written and closed before the reader could look.
pub fn a_brief_writer_is_noticed() -> Result<(), String> {
    const ROUNDS: usize = 20_000;
    let fifo = ramfs::new()
        .create("fifo", FileType::Fifo, 0o600, (0, 0))
        .map_err(text)?;
    // How many rounds the reader and the writer have done.
    let rounds = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
    let stop = Arc::new(AtomicBool::new(false));

    let (node, done, end) = (fifo.clone(), rounds.clone(), stop.clone());
    let reader = kestrel_sched::spawn("fifo reader", move || {
        while done[0].load(Ordering::Acquire) < ROUNDS && !end.load(Ordering::Acquire) {
            let mut byte = [0u8; 1];
            let read =
                open_fifo(node.clone(), true, false, false).and_then(|file| file.read(&mut byte));
            if read != Ok(1) {
                break;
            }
            done[0].fetch_add(1, Ordering::AcqRel);
            while done[1].load(Ordering::Acquire) < done[0].load(Ordering::Acquire) {
                task::yield_now();
            }
        }
    });
    let (node, done, end) = (fifo.clone(), rounds.clone(), stop.clone());
    let writer = kestrel_sched::spawn("fifo writer", move || {
        while done[1].load(Ordering::Acquire) < ROUNDS && !end.load(Ordering::Acquire) {
            // Not waiting, it gets in as soon as the reader counts.
            let Ok(file) = open_fifo(node.clone(), false, true, true) else {
                task::yield_now();
                continue;
            };
            let _ = file.try_write(b"x");
            drop(file);
            done[1].fetch_add(1, Ordering::AcqRel);
            while done[0].load(Ordering::Acquire) < done[1].load(Ordering::Acquire)
                && !end.load(Ordering::Acquire)
            {
                task::yield_now();
            }
        }
    });
    let (Some(reader), Some(writer)) = (reader, writer) else {
        return Err("out of memory".into());
    };

    let mut last = (0, time::now());
    let stuck = loop {
        let now = rounds[0].load(Ordering::Acquire);
        if now == ROUNDS {
            break false;
        }
        if now != last.0 {
            last = (now, time::now());
        } else if time::now() - last.1 > LIMIT {
            break true;
        }
        kestrel_sched::sleep(Duration::from_millis(1));
    };
    stop.store(true, Ordering::Release);
    if stuck {
        // Both ends at once let the reader go.
        drop(open_fifo(fifo, true, true, false));
    }
    reader.join();
    writer.join();
    check!(
        !stuck,
        "the reader waits for a writer that has been there, round {}",
        last.0
    );
    Ok(())
}
