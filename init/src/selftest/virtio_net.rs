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

/// BusyBox's `ifconfig` sets the card's receive mode and hardware
/// address, which the driver sends to it through its control queue, and
/// `/proc/net/dev_mcast` lists all hosts' group, joined while the
/// interface is up. All is put back as it was.
const MODES: &str = "ifconfig eth0 promisc allmulti; \
                     ifconfig eth0 | grep -q 'RUNNING PROMISC ALLMULTI' && echo promisc; \
                     cat /proc/net/dev_mcast; \
                     ifconfig eth0 hw ether 52:54:00:12:34:57; \
                     ifconfig eth0 | grep -q 'HWaddr 52:54:00:12:34:57' && echo moved; \
                     ifconfig eth0 hw ether 52:54:00:12:34:56; \
                     ifconfig eth0 -promisc -allmulti; \
                     ifconfig eth0 | grep -q PROMISC || echo back; exit 7";

pub fn the_card_takes_receive_modes_and_addresses() -> Result<(), String> {
    if kestrel_linux::socket::stack().interface("eth0").is_none() {
        kestrel_core::kprintln!("        (no network card on this machine; not exercised)");
        return Ok(());
    }
    if !busybox::present() {
        return Ok(());
    }
    let arguments: [&[u8]; 3] = [b"sh", b"-c", MODES.as_bytes()];
    let (exit, text) = busybox::shell(&arguments, Arc::new(MemoryDevice::null()))?;
    let expected = "promisc\n2    eth0            1     0     01005e000001\nmoved\nback\n";
    if exit != Exit::Code(7) || text != expected {
        for line in text.lines() {
            kestrel_core::kprintln!("        | {line}");
        }
        return Err(alloc::format!("the script ended with {exit:?}"));
    }
    Ok(())
}

/// The address goes, and BusyBox's DHCP client gets it again from QEMU's
/// server: it asks through a packet socket, looks with ARP whether another
/// host has the address, and tells the script what it was given. `arping`
/// asks for the gateway through another, and a ping sent by the interface
/// comes back.
const DHCP: &str = "cat > /tmp/dhcp.sh <<'END'
#!/bin/sh
[ $1 = bound ] || exit 0
echo $interface $ip $subnet $router $dns
ifconfig $interface $ip netmask $subnet
route add default gw $router
END
chmod +x /tmp/dhcp.sh
ifconfig eth0 0.0.0.0
ifconfig eth0 | grep -q 'inet addr' || echo no address
udhcpc -f -q -n -a500 -i eth0 -s /tmp/dhcp.sh 2>/tmp/dhcp.log || cat /tmp/dhcp.log
rm /tmp/dhcp.sh /tmp/dhcp.log
arping -q -f -w 5 -I eth0 10.0.2.2 && echo gateway
ping -q -c 1 -W 5 -I eth0 10.0.2.2 | grep -o '1 packets received'
exit 8";

pub fn a_dhcp_client_gets_an_address() -> Result<(), String> {
    if kestrel_linux::socket::stack().interface("eth0").is_none() {
        kestrel_core::kprintln!("        (no network card on this machine; not exercised)");
        return Ok(());
    }
    if !busybox::present() {
        return Ok(());
    }
    let arguments: [&[u8]; 3] = [b"sh", b"-c", DHCP.as_bytes()];
    let (exit, text) = busybox::shell(&arguments, Arc::new(MemoryDevice::null()))?;
    let expected = "no address\neth0 10.0.2.15 255.255.255.0 10.0.2.2 10.0.2.3\ngateway\n\
                    1 packets received\n";
    if exit != Exit::Code(8) || text != expected {
        for line in text.lines() {
            kestrel_core::kprintln!("        | {line}");
        }
        return Err(alloc::format!("the script ended with {exit:?}"));
    }
    Ok(())
}
