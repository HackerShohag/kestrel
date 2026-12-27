// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Linux's `ip=` boot option (`net/ipv4/ipconfig.c`, described in
//! `Documentation/admin-guide/nfs/nfsroot.rst`):
//!
//! ```text
//! ip=<client-ip>:<server-ip>:<gw-ip>:<netmask>:<hostname>:<device>:<autoconf>:<dns0-ip>:<dns1-ip>:<ntp0-ip>
//! ```
//!
//! Fields may be empty or missing; `ip=off` and `ip=none` turn it off. As
//! in Linux, a client address makes the configuration static, whatever
//! `autoconf` says; without one, `autoconf` (or the whole value) names a
//! protocol (`dhcp`, `bootp`, `rarp`, `both`, `on`, `any`). Of these
//! Kestrel speaks DHCP ([`crate::dhcp`]), also when any will do.

use alloc::string::{String, ToString};
use alloc::sync::Arc;
use alloc::vec::Vec;

use kestrel_vfs::Errno;

use crate::Stack;
use crate::dhcp::Lease;
use crate::iface::{IfAddress, Interface, Route, class_prefix, prefix_of};

/// What `ip=` asks for.
#[derive(Debug, PartialEq, Eq)]
pub enum Config {
    /// Nothing.
    Off,
    /// An address from a server.
    Dynamic(Dynamic),
    Static(Static),
}

/// What to ask a server for, and where.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Dynamic {
    /// The protocol's name; `any` if there was none.
    pub protocol: String,
    /// What was given besides: the interface and the host's name.
    pub given: Static,
}

impl Dynamic {
    /// Whether DHCP is among what it names.
    pub fn is_dhcp(&self) -> bool {
        matches!(self.protocol.as_str(), "on" | "any") || self.protocol.starts_with("dhcp")
    }

    /// The configuration that `lease` makes of it. As in Linux, what the
    /// command line says of the host's name stays.
    pub fn with(self, lease: Lease) -> Static {
        let given = self.given;
        Static {
            address: lease.address,
            server: Some(lease.server),
            gateway: lease.gateway,
            netmask: lease.netmask,
            hostname: given.hostname.or(lease.hostname),
            domain: given.domain.or(lease.domain),
            device: given.device,
            nameservers: lease.nameservers,
        }
    }
}

/// Linux's `/proc/net/pnp`: how the address was got (`protocol`, or `None`
/// for by hand), the domain, the name servers and the boot server.
pub fn summary(protocol: Option<&str>, config: &Static) -> String {
    let dotted = |a: &[u8; 4]| alloc::format!("{}.{}.{}.{}", a[0], a[1], a[2], a[3]);
    let mut text = match protocol {
        Some(protocol) => alloc::format!("#PROTO: {protocol}\n"),
        None => "#MANUAL\n".to_string(),
    };
    if let Some(domain) = &config.domain {
        text += &alloc::format!("domain {domain}\n");
    }
    for server in &config.nameservers {
        text += &alloc::format!("nameserver {}\n", dotted(server));
    }
    if let Some(server) = &config.server {
        text += &alloc::format!("bootserver {}\n", dotted(server));
    }
    text
}

/// A static configuration.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Static {
    pub address: [u8; 4],
    /// The boot server's address, for NFS roots; recorded only.
    pub server: Option<[u8; 4]>,
    pub gateway: Option<[u8; 4]>,
    pub netmask: Option<[u8; 4]>,
    /// The host's name and the domain after its first dot.
    pub hostname: Option<String>,
    pub domain: Option<String>,
    /// The interface; the first one other than loopback when not given.
    pub device: Option<String>,
    pub nameservers: Vec<[u8; 4]>,
}

/// Whether `name` is one of Linux's protocols (`ic_proto_name`).
fn protocol(name: &str) -> bool {
    matches!(name, "on" | "any" | "bootp" | "rarp" | "both") || name.starts_with("dhcp")
}

/// A dotted IPv4 address; `None` for `0.0.0.0` (Linux's `ANY`, taken as
/// not given) and for what is not an address.
fn address(text: &str) -> Option<[u8; 4]> {
    let mut parts = text.split('.');
    let mut address = [0u8; 4];
    for byte in &mut address {
        *byte = parts.next()?.parse().ok()?;
    }
    (parts.next().is_none() && address != [0; 4]).then_some(address)
}

/// Decode the value of `ip=`.
pub fn parse(value: &str) -> Config {
    let dynamic = |protocol: &str, given: Static| {
        Config::Dynamic(Dynamic {
            protocol: protocol.to_string(),
            given,
        })
    };
    if protocol(value) {
        return dynamic(value, Static::default());
    }
    if value.is_empty() || value == "off" || value == "none" {
        return Config::Off;
    }
    let mut config = Static::default();
    let mut client = None;
    let mut autoconf = None;
    for (number, field) in value.split(':').enumerate() {
        if field.is_empty() {
            continue;
        }
        match number {
            0 => client = address(field),
            1 => config.server = address(field),
            2 => config.gateway = address(field),
            3 => config.netmask = address(field),
            4 => match field.split_once('.') {
                Some((host, domain)) => {
                    config.hostname = Some(host.to_string());
                    config.domain = Some(domain.to_string());
                }
                None => config.hostname = Some(field.to_string()),
            },
            5 => config.device = Some(field.to_string()),
            6 => autoconf = Some(field),
            7 | 8 => config.nameservers.extend(address(field)),
            _ => {}
        }
    }
    match client {
        Some(client) => {
            config.address = client;
            Config::Static(config)
        }
        None => match autoconf {
            Some(name) if protocol(name) => dynamic(name, config),
            Some(_) => Config::Off,
            // Linux tries every protocol it has.
            None => dynamic("any", config),
        },
    }
}

/// Why a static configuration could not be made.
#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// No interface of that name, or none at all.
    NoDevice,
    /// The netmask is not contiguous, or the address has no class.
    BadNetmask,
    /// The gateway is not on the interface's subnet.
    GatewayNotOnLink,
    /// The interface's driver could not start it.
    Link(Errno),
}

/// The interface `config` is for.
pub fn interface(stack: &Stack, config: &Static) -> Result<Arc<Interface>, Error> {
    match &config.device {
        Some(name) => stack.interface(name),
        None => stack.interfaces().into_iter().next(),
    }
    .ok_or(Error::NoDevice)
}

/// Give `config`'s interface on `stack` its address, bring it up and add
/// the default route through the gateway (Linux's `ic_setup_if` and
/// `ic_setup_routes`). The interface it configured.
pub fn apply(stack: &Stack, config: &Static) -> Result<Arc<Interface>, Error> {
    let interface = interface(stack, config)?;
    let prefix = match config.netmask {
        Some(mask) => prefix_of(mask),
        None => class_prefix(config.address),
    }
    .ok_or(Error::BadNetmask)?;
    let own = IfAddress {
        address: config.address,
        prefix,
    };
    if let Some(gateway) = config.gateway
        && !own.contains(gateway)
    {
        return Err(Error::GatewayNotOnLink);
    }
    stack.set_address(&interface, Some(own));
    interface.set_up(true).map_err(Error::Link)?;
    if let Some(gateway) = config.gateway {
        // A default route left from before stays.
        let _ = stack.add_route(Route {
            destination: [0; 4],
            prefix: 0,
            gateway: Some(gateway),
            interface: interface.index(),
            metric: 0,
        });
    }
    Ok(interface)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::iface::{Link, Via};
    use crate::{Hooks, mapped};
    use core::time::Duration;

    struct Quiet;

    impl Link for Quiet {
        fn transmit(&self, _frame: Vec<u8>) {}
        fn mac(&self) -> crate::ether::Mac {
            [2, 0, 0, 0, 0, 1]
        }
    }

    /// A stack with one interface, `eth0`, down and without an address.
    fn host() -> (Arc<Stack>, Arc<Interface>) {
        fn nothing() {}
        fn now() -> Duration {
            Duration::ZERO
        }
        let stack = Stack::new(
            1,
            Hooks {
                now,
                changed: |_| {},
                timer_armed: nothing,
            },
        );
        let interface = stack.attach("eth0", Arc::new(Quiet));
        (stack, interface)
    }

    fn fixed(address: [u8; 4]) -> Static {
        Static {
            address,
            ..Static::default()
        }
    }

    #[test]
    fn values_decode_as_linux_reads_them() {
        assert_eq!(parse("off"), Config::Off);
        assert_eq!(parse("none"), Config::Off);
        assert_eq!(parse(""), Config::Off);
        assert_eq!(parse("dhcp"), dynamic("dhcp", None));
        assert_eq!(parse("on"), dynamic("on", None));
        assert_eq!(parse("::::::dhcp"), dynamic("dhcp", None));
        assert_eq!(parse(":::::eth0:off"), Config::Off);
        assert_eq!(parse(":::::eth0"), dynamic("any", Some("eth0")));
        assert_eq!(
            parse("10.0.2.15:10.0.2.4:10.0.2.2:255.255.255.0:box.example.org:eth0:off:10.0.2.3"),
            Config::Static(Static {
                address: [10, 0, 2, 15],
                server: Some([10, 0, 2, 4]),
                gateway: Some([10, 0, 2, 2]),
                netmask: Some([255, 255, 255, 0]),
                hostname: Some("box".into()),
                domain: Some("example.org".into()),
                device: Some("eth0".into()),
                nameservers: alloc::vec![[10, 0, 2, 3]],
            })
        );
        // An address wins over a protocol; 0.0.0.0 and junk count as not
        // given.
        assert_eq!(
            parse("192.168.1.9::::::dhcp"),
            Config::Static(fixed([192, 168, 1, 9]))
        );
        assert_eq!(
            parse("192.168.1.9:0.0.0.0:x"),
            Config::Static(fixed([192, 168, 1, 9]))
        );
        assert_eq!(parse("1.2.3:::::eth0:off"), Config::Off);
        assert_eq!(parse("1.2.3.4.5"), dynamic("any", None));
    }

    fn dynamic(protocol: &str, device: Option<&str>) -> Config {
        Config::Dynamic(Dynamic {
            protocol: protocol.into(),
            given: Static {
                device: device.map(Into::into),
                ..Static::default()
            },
        })
    }

    #[test]
    fn a_lease_fills_in_what_was_not_given() {
        let Config::Dynamic(dynamic) = parse("::::box:eth0:dhcp") else {
            panic!("a dynamic configuration");
        };
        assert!(dynamic.is_dhcp());
        let lease = Lease {
            address: [10, 0, 0, 7],
            netmask: Some([255, 255, 255, 0]),
            nameservers: alloc::vec![[10, 0, 0, 1], [10, 0, 0, 2]],
            hostname: Some("theirs".into()),
            domain: Some("lan".into()),
            server: [10, 0, 0, 1],
            ..Lease::default()
        };
        let config = dynamic.with(lease);
        assert_eq!(config.hostname.as_deref(), Some("box"));
        assert_eq!(config.device.as_deref(), Some("eth0"));
        assert_eq!(config.address, [10, 0, 0, 7]);
        assert_eq!(
            summary(Some("DHCP"), &config),
            "#PROTO: DHCP\ndomain lan\nnameserver 10.0.0.1\nnameserver 10.0.0.2\n\
             bootserver 10.0.0.1\n"
        );
        assert_eq!(summary(None, &Static::default()), "#MANUAL\n");
        for (value, dhcp) in [
            ("on", true),
            ("dhcp4", true),
            ("bootp", false),
            ("both", false),
        ] {
            let Config::Dynamic(dynamic) = parse(value) else {
                panic!("a dynamic configuration");
            };
            assert_eq!(dynamic.is_dhcp(), dhcp, "{value}");
        }
    }

    #[test]
    fn a_static_configuration_brings_the_interface_up_with_a_route() {
        let (stack, interface) = host();
        let Config::Static(config) = parse("10.0.0.1::10.0.0.2:255.255.255.0") else {
            panic!("a static configuration");
        };
        let configured = apply(&stack, &config).unwrap();
        assert_eq!(configured.index(), interface.index());
        assert!(interface.is_up());
        assert_eq!(
            interface.address(),
            Some(IfAddress {
                address: [10, 0, 0, 1],
                prefix: 24
            })
        );
        // Applied twice, the default route is there once.
        apply(&stack, &config).unwrap();
        let defaults: Vec<Route> = stack
            .routes()
            .into_iter()
            .filter(|route| route.prefix == 0)
            .collect();
        assert_eq!(defaults.len(), 1);
        assert_eq!(defaults[0].gateway, Some([10, 0, 0, 2]));
        // Beyond the subnet goes through the gateway.
        match stack.route(mapped([10, 9, 9, 9]), 0) {
            Some(Via::Out {
                next_hop, source, ..
            }) => {
                assert_eq!((next_hop, source), ([10, 0, 0, 2], [10, 0, 0, 1]))
            }
            _ => panic!("no route through the gateway"),
        }
    }

    #[test]
    fn a_bad_configuration_changes_nothing() {
        let (stack, interface) = host();
        let mut config = fixed([10, 0, 0, 7]);
        config.device = Some("eth9".into());
        assert_eq!(apply(&stack, &config).err(), Some(Error::NoDevice));
        config.device = None;
        config.netmask = Some([255, 0, 255, 0]);
        assert_eq!(apply(&stack, &config).err(), Some(Error::BadNetmask));
        assert!(!interface.is_up() && interface.address().is_none());
        // Without a netmask, the class's: a /8, with 10.1.0.1 on the link.
        config.netmask = None;
        config.gateway = Some([10, 1, 0, 1]);
        apply(&stack, &config).unwrap();
        assert_eq!(interface.address().map(|own| own.prefix), Some(8));
        config.netmask = Some([255, 255, 255, 0]);
        assert_eq!(apply(&stack, &config).err(), Some(Error::GatewayNotOnLink));
        assert_eq!(interface.address().map(|own| own.prefix), Some(8));
        assert!(
            apply(
                &Stack::new(
                    1,
                    Hooks {
                        now: || Duration::ZERO,
                        changed: |_| {},
                        timer_armed: || {}
                    }
                ),
                &config
            )
            .is_err()
        );
    }
}
