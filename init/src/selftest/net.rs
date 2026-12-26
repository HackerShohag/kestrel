// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-test of the network stack with the kernel's own allocator.

use alloc::string::String;
use alloc::vec;
use core::time::Duration;

use kestrel_net::tcp::{Options, RCVBUF_LIMIT, SNDBUF_LIMIT};
use kestrel_net::{Endpoint, Family, Kind, LOOPBACK, Socket};
use kestrel_vfs::Errno;

use super::wait_until;

/// What Ethernet carries. A buffer that doubles from here on goes from
/// 5.7 MiB to 11.3, past the page allocator's largest block; from
/// loopback's own segments it would stop at 8.
const SEGMENT: usize = 1448;

/// The byte at `position` of what is sent; the period is a prime, so that
/// no buffer's size is a multiple of it.
fn byte(position: usize) -> u8 {
    (position % 251) as u8
}

/// As much as fits is sent to a program that does not read: some
/// megabytes, which must not need a block of memory as large.
pub fn a_reader_that_waits_costs_no_large_block() -> Result<(), String> {
    let failed = |what: &str, error: Errno| alloc::format!("{what}: {error:?}");
    let stack = kestrel_linux::socket::stack();
    let socket = || Socket::new(stack.clone(), Family::V4, Kind::Stream);
    let listener = socket();
    listener.set_options(Options {
        rcv_buf: RCVBUF_LIMIT,
        rcv_locked: true,
        max_seg: Some(SEGMENT),
        ..Options::default()
    });
    let here = Endpoint {
        address: LOOPBACK,
        port: 0,
    };
    listener.bind(here).map_err(|error| failed("bind", error))?;
    listener
        .listen(1)
        .map_err(|error| failed("listen", error))?;
    let sender = socket();
    sender.set_options(Options {
        snd_buf: SNDBUF_LIMIT,
        snd_locked: true,
        max_seg: Some(SEGMENT),
        ..Options::default()
    });
    let to = Endpoint {
        port: listener.local().port,
        ..here
    };
    if !wait_until(Duration::from_secs(5), || {
        !matches!(
            sender.connect(to),
            Err(Errno::EINPROGRESS | Errno::EALREADY)
        )
    }) {
        return Err(String::from("no connection"));
    }
    let (reader, _) = listener.accept().map_err(|error| failed("accept", error))?;

    let mut sent = 0;
    let mut buffer = vec![0u8; 64 * 1024];
    let full = RCVBUF_LIMIT + SNDBUF_LIMIT;
    let mut offer = |sent: &mut usize| {
        for (index, slot) in buffer.iter_mut().enumerate() {
            *slot = byte(*sent + index);
        }
        match sender.send(&buffer) {
            Ok(taken) => *sent += taken,
            Err(Errno::EAGAIN) => {}
            Err(error) => return Err(failed("send", error)),
        }
        Ok(())
    };
    // Until both queues are full, give or take a segment's rounding.
    let limit = kestrel_core::time::now() + Duration::from_secs(20);
    while sent + 256 * 1024 < full {
        let before = sent;
        offer(&mut sent)?;
        if sent == before {
            if kestrel_core::time::now() > limit {
                return Err(alloc::format!("stopped after {sent} of {full} bytes"));
            }
            kestrel_sched::sleep(Duration::from_millis(1));
        }
    }

    let mut read = 0;
    let mut buffer = vec![0u8; 100_000];
    while read < sent {
        match reader.recv(&mut buffer, false) {
            Ok(0) => return Err(alloc::format!("ended after {read} of {sent} bytes")),
            Ok(len) => {
                if let Some(index) = (0..len).find(|index| buffer[*index] != byte(read + index)) {
                    return Err(alloc::format!("another byte at {}", read + index));
                }
                read += len;
            }
            Err(Errno::EAGAIN) if kestrel_core::time::now() < limit => {
                kestrel_sched::sleep(Duration::from_millis(1));
            }
            Err(error) => return Err(failed("recv", error)),
        }
    }
    kestrel_core::kprintln!("        ({} KiB waited to be read)", sent / 1024);
    Ok(())
}
