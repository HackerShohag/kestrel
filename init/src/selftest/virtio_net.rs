// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-test of virtio-net: `xtask` gives QEMU a network card
//! (`virtio-net-pci` behind the IOMMU) on its user network, configures it
//! with Linux's `ip=` and runs an HTTP server on the host, which it names
//! with `selftest.http=ADDRESS:PORT`. BusyBox's `ifconfig` and `route`
//! see what `ip=` set, and its `wget` fetches from the server and sends
//! back what it fetched, which the server compares. Without a card (the
//! phone) or a server, it says so.

use alloc::string::String;
use alloc::sync::Arc;

use kestrel_linux::file::MemoryDevice;
use kestrel_linux::process::Exit;

use super::busybox;

/// The size of the server's `/big` (`tools/xtask/src/http.rs`).
const BIG: usize = 1 << 20;

fn script(server: &str) -> String {
    alloc::format!(
        "ifconfig eth0 | grep -q 'inet addr:10.0.2.15 .*Mask:255.255.255.0' && echo addressed; \
         ifconfig eth0 | grep -q 'UP .*RUNNING' && echo running; \
         route -n | grep -q '^0\\.0\\.0\\.0 *10\\.0\\.2\\.2 .*UG.*eth0$' && echo routed; \
         wget -q -T 20 -O - http://{server}/hello; \
         wget -q -T 20 -O /tmp/big http://{server}/big && wc -c < /tmp/big; \
         wget -q -T 20 -O - --post-file=/tmp/big http://{server}/check; \
         grep -q '^10\\.0\\.2\\.2 .* eth0$' /proc/net/arp && echo resolved; \
         rm /tmp/big; exit 6"
    )
}

pub fn wget_reaches_the_host() -> Result<(), String> {
    let Some(interface) = kestrel_linux::socket::stack().interface("eth0") else {
        kestrel_core::kprintln!("        (no network card on this machine; not exercised)");
        return Ok(());
    };
    let Some(server) = crate::option("selftest.http=") else {
        kestrel_core::kprintln!(
            "        (no HTTP server named on the command line; not exercised)"
        );
        return Ok(());
    };
    if !busybox::present() {
        return Ok(());
    }
    let script = script(server);
    let arguments: [&[u8]; 3] = [b"sh", b"-c", script.as_bytes()];
    let (exit, text) = busybox::shell(&arguments, Arc::new(MemoryDevice::null()))?;
    let expected =
        alloc::format!("addressed\nrunning\nrouted\nhello from the host\n{BIG}\nsame\nresolved\n");
    if exit != Exit::Code(6) || text != expected {
        for line in text.lines() {
            kestrel_core::kprintln!("        | {line}");
        }
        return Err(alloc::format!("the script ended with {exit:?}"));
    }
    let received = interface
        .stats
        .rx_bytes
        .load(core::sync::atomic::Ordering::Relaxed);
    kestrel_core::kprintln!("        ({} KiB in through eth0)", received / 1024);
    Ok(())
}
