// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-test of e1000e: `xtask` gives QEMU an Intel 82574 as its second
//! network card, on a network of its own (10.0.3.0/24), where the host's
//! HTTP server is at 10.0.3.2. BusyBox configures the interface and moves
//! files through it. Without the card (the phone), the tests say so.

use alloc::string::String;
use alloc::sync::Arc;

use kestrel_linux::file::MemoryDevice;
use kestrel_linux::process::Exit;

use super::busybox;

/// The size of the server's `/big` (`tools/xtask/src/http.rs`).
const BIG: usize = 1 << 20;

/// Give the interface its address and wait for its link: autonegotiation
/// takes a moment.
const UP: &str = "ifconfig eth1 10.0.3.15 netmask 255.255.255.0 up; \
                  for n in $(seq 100); do \
                  ifconfig eth1 | grep -q 'UP .*RUNNING' && break; usleep 50000; done; ";

/// Run `script`, which must print `expected` and end with 6.
fn run(script: &str, expected: &str) -> Result<(), String> {
    let arguments: [&[u8]; 3] = [b"sh", b"-c", script.as_bytes()];
    let (exit, text) = busybox::shell(&arguments, Arc::new(MemoryDevice::null()))?;
    if exit != Exit::Code(6) || text != expected {
        for line in text.lines() {
            kestrel_core::kprintln!("        | {line}");
        }
        return Err(alloc::format!("the script ended with {exit:?}"));
    }
    Ok(())
}

/// Bring the interface up: where the host's HTTP server is behind it.
/// `None` without a card or a server.
pub fn configure() -> Result<Option<String>, String> {
    if kestrel_linux::socket::stack().interface("eth1").is_none() || !busybox::present() {
        return Ok(None);
    }
    let Some((_, port)) = crate::option("selftest.http=").and_then(|it| it.rsplit_once(':')) else {
        return Ok(None);
    };
    let script = alloc::format!("{UP} ifconfig eth1 | grep -o RUNNING; exit 6");
    run(&script, "RUNNING\n")?;
    Ok(Some(alloc::format!("10.0.3.2:{port}")))
}

fn missing() -> Result<(), String> {
    kestrel_core::kprintln!("        (no Intel card or no HTTP server; not exercised)");
    Ok(())
}

pub fn wget_reaches_the_host() -> Result<(), String> {
    let Some(server) = configure()? else {
        return missing();
    };
    let script = alloc::format!(
        "wget -q -T 20 -O - http://{server}/hello; \
         wget -q -T 20 -O /tmp/big http://{server}/big && wc -c < /tmp/big; \
         wget -q -T 20 -O - --post-file=/tmp/big http://{server}/check; \
         grep -q '^10\\.0\\.3\\.2 .* eth1$' /proc/net/arp && echo resolved; \
         rm /tmp/big; exit 6"
    );
    run(
        &script,
        &alloc::format!("hello from the host\n{BIG}\nsame\nresolved\n"),
    )
}

/// Down, the card is quiet and nothing gets through; up again, everything
/// does, also with another address and receive mode.
pub fn the_interface_goes_down_and_up() -> Result<(), String> {
    let Some(server) = configure()? else {
        return missing();
    };
    let script = alloc::format!(
        "for n in 1 2 3; do ifconfig eth1 down; \
         ifconfig eth1 | grep -q RUNNING && echo still running; \
         {UP} wget -q -T 20 -O - http://{server}/hello; done; \
         ifconfig eth1 promisc allmulti hw ether 52:54:00:12:34:59; \
         ifconfig eth1 | grep -q 'HWaddr 52:54:00:12:34:59' && echo moved; \
         arping -q -f -w 5 -I eth1 10.0.3.2 && echo heard; \
         ifconfig eth1 -promisc -allmulti; \
         arping -q -f -w 5 -I eth1 10.0.3.2 && echo filtered; \
         ifconfig eth1 hw ether 52:54:00:12:34:58; \
         wget -q -T 20 -O - http://{server}/hello; exit 6"
    );
    let hello = "hello from the host\n";
    run(
        &script,
        &alloc::format!("{hello}{hello}{hello}moved\nheard\nfiltered\n{hello}"),
    )
}
