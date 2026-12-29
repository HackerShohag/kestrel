// SPDX-License-Identifier: GPL-2.0-only

// (C) Copyright 1999 Linus Torvalds
// (C) Copyright 1999 Johannes Erdfelt
// (C) Copyright 1999 Gregory P. Smith
// (C) Copyright 2001 Brad Hards (bhards@bigpond.net.au)

// Translated in part from Linux 7.3.5's drivers/usb/core/hub.c
// (GPL-2.0-only).

//! Hubs: noticing that a device was plugged in or out, and setting it up.
//!
//! A controller's own ports make two hubs without a device, one for USB 2
//! and one for SuperSpeed, as in Linux. The hubs that are plugged in are the
//! core's too, not a driver's. All that happens to them is done by one task,
//! the hub queue, one thing after the other: only one device at a time may
//! listen to address 0.

use rust_alloc::collections::{BTreeMap, BTreeSet};
use rust_alloc::format;
use rust_alloc::string::{String, ToString};
use rust_alloc::sync::{Arc, Weak};
use rust_alloc::vec::Vec;

use super::ch9::{
    DeviceDescriptor, Speed, USB_DEVICE_SELF_POWERED, USB_DT_DEVICE, USB_ENDPOINT_XFER_INT,
    USB_RECIP_DEVICE, USB_REQ_CLEAR_FEATURE, USB_REQ_GET_DESCRIPTOR, USB_REQ_GET_STATUS,
    USB_REQ_SET_FEATURE, USB_TYPE_CLASS,
};
use super::config::{HostConfig, HostEndpoint};
use super::device::{UsbDevice, choose};
use super::driver::{Interfaces, publish};
use super::hcd::{self, Buffer, Hcd, Outcome, Place, PortStatus, Translator, change};
use crate::error::{
    EAGAIN, EBUSY, EINVAL, EMSGSIZE, ENODEV, ENOTCONN, EPIPE, EPROTO, ETIMEDOUT, Error, Result,
};
use crate::sync::{Mutex, SpinLock};
use crate::time::delay::msleep;
use crate::workqueue::Queue;

#[cfg(test)]
mod tests;

const PORT_RESET_TRIES: u32 = 5;
const PORT_INIT_TRIES: u32 = 4;
const GET_DESCRIPTOR_TRIES: u32 = 2;
const SET_ADDRESS_TRIES: u32 = 2;
/// How much of the device descriptor is asked for first, as Windows does.
const FIRST_READ: u16 = 64;

/// In milliseconds.
const ROOT_RESET_TIME: u32 = 60;
const SHORT_RESET_TIME: u32 = 10;
const WARM_RESET_TIME: u32 = 50;
const LONG_RESET_TIME: u32 = 200;
const RESET_TIMEOUT: u32 = 800;
const DEBOUNCE_TIMEOUT: u32 = 2000;
const DEBOUNCE_STEP: u32 = 25;
const DEBOUNCE_STABLE: u32 = 100;
/// `USB_TP_TRANSMISSION_DELAY`, in ns: what a hub adds to the delay it names.
const PACKET_DELAY: u16 = 40;
/// `USB_DT_DEVICE_QUALIFIER`, and how long it is.
const DT_DEVICE_QUALIFIER: u8 = 6;
const QUALIFIER_LEN: u16 = 10;
/// `USB_REQ_SET_ISOCH_DELAY`.
const SET_ISOCH_DELAY: u8 = 0x31;

/// Hubs in a row, the root hub included: what a route has room for.
const MAX_LEVEL: u8 = 6;
/// `USB_CLASS_HUB`.
const CLASS_HUB: u8 = 9;
/// How often the interrupt endpoint of a hub may fail in a row.
const MAX_ERRORS: u32 = 10;

/// The two hubs that a controller is.
const USB2_ROOT: u32 = 0;
const SUPER_ROOT: u32 = 1;

/// Where hubs are looked after (`hub_wq`).
pub static HUB_WQ: Queue = Queue::new("usb_hub_wq");

/// What a hub does for its ports, which count from 1.
trait Ports: Send + Sync {
    fn count(&self) -> u8;
    fn is_super_speed(&self) -> bool;
    fn status(&self, port: u8) -> Result<PortStatus>;
    fn acknowledge(&self, port: u8, changes: u16) -> Result;
    fn set_power(&self, port: u8, on: bool) -> Result;
    fn reset(&self, port: u8, warm: bool) -> Result;
    fn disable(&self, port: u8) -> Result;
    /// Milliseconds until the power is good after it was turned on.
    fn power_delay(&self) -> u32;
    /// What a device at a port may draw, in mA.
    fn current(&self) -> u32;
    /// How long a packet takes from the controller to here, in ns
    /// (`hub_delay`).
    fn packet_delay(&self) -> u16;
    /// Where a device at a port is.
    fn place(&self, port: u8, speed: Speed) -> Place;
}

fn full_load(super_speed: bool) -> u32 {
    if super_speed { 900 } else { 500 }
}

fn unit_load(super_speed: bool) -> u32 {
    if super_speed { 150 } else { 100 }
}

/// The ports of the controller that are of one kind.
struct Root {
    hcd: Arc<Hcd>,
    super_speed: bool,
    /// What the controller calls them.
    ports: Vec<u8>,
}

impl Root {
    fn port(&self, port: u8) -> Result<u8> {
        let at = usize::from(port).checked_sub(1).ok_or(EINVAL)?;
        self.ports.get(at).copied().ok_or(EINVAL)
    }
}

impl Ports for Root {
    fn count(&self) -> u8 {
        self.ports.len() as u8
    }

    fn is_super_speed(&self) -> bool {
        self.super_speed
    }

    fn status(&self, port: u8) -> Result<PortStatus> {
        let port = self.port(port)?;
        self.hcd.ask(move |ops| ops.port_status(port))?
    }

    fn acknowledge(&self, port: u8, changes: u16) -> Result {
        let port = self.port(port)?;
        self.hcd.ask(move |ops| ops.acknowledge(port, changes))?
    }

    fn set_power(&self, port: u8, on: bool) -> Result {
        let port = self.port(port)?;
        self.hcd.ask(move |ops| ops.set_power(port, on))?
    }

    fn reset(&self, port: u8, warm: bool) -> Result {
        let port = self.port(port)?;
        self.hcd.ask(move |ops| ops.reset_port(port, warm))?
    }

    fn disable(&self, port: u8) -> Result {
        let port = self.port(port)?;
        self.hcd.ask(move |ops| ops.disable_port(port))?
    }

    fn power_delay(&self) -> u32 {
        // `xhci_common_hub_descriptor`: 10 times 2 ms, but Linux waits 100
        // at least.
        100
    }

    fn current(&self) -> u32 {
        full_load(self.super_speed)
    }

    fn packet_delay(&self) -> u16 {
        PACKET_DELAY
    }

    fn place(&self, port: u8, speed: Speed) -> Place {
        Place {
            speed,
            root_port: self.port(port).unwrap_or(0),
            route: 0,
            translator: None,
        }
    }
}

/// `USB_RT_HUB` and `USB_RT_PORT`.
const TO_HUB: u8 = USB_TYPE_CLASS | USB_RECIP_DEVICE;
const TO_PORT: u8 = USB_TYPE_CLASS | 3;
/// `USB_DT_HUB` and `USB_DT_SS_HUB`.
const DT_HUB: u8 = USB_TYPE_CLASS | 0x09;
const DT_SS_HUB: u8 = USB_TYPE_CLASS | 0x0a;
/// `HUB_SET_DEPTH`.
const SET_DEPTH: u8 = 12;
/// The link state of a SuperSpeed port that is off, as far as it can be.
const LINK_U3: u16 = 3;

/// `USB_PORT_FEAT_*`.
mod feature {
    pub const ENABLE: u16 = 1;
    pub const RESET: u16 = 4;
    pub const LINK_STATE: u16 = 5;
    pub const POWER: u16 = 8;
    pub const WARM_RESET: u16 = 28;
    /// `C_HUB_LOCAL_POWER` and `C_HUB_OVER_CURRENT`, of the hub itself.
    pub const HUB_CHANGES: [u16; 2] = [0, 1];
}

/// What each bit of [`change`] is called to be cleared.
const CHANGES: [(u16, u16); 7] = [
    (change::CONNECTION, 16),
    (change::ENABLE, 17),
    (change::OVER_CURRENT, 19),
    (change::RESET, 20),
    (change::LINK_STATE, 25),
    (change::CONFIG_ERROR, 26),
    (change::WARM_RESET, 29),
];

/// What a hub says about itself (`struct usb_hub_descriptor`).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct HubDescriptor {
    ports: u8,
    characteristics: u16,
    /// In units of 2 ms.
    power_delay: u8,
    /// How long a SuperSpeed hub takes to pass a packet on, in ns.
    packet_delay: u16,
}

impl HubDescriptor {
    fn read(device: &UsbDevice, super_speed: bool) -> Result<HubDescriptor> {
        let (kind, len, least) = if super_speed {
            (DT_SS_HUB, 12, 12)
        } else {
            // Two bits for each of the 31 ports it may have at most.
            (DT_HUB, 15, 7)
        };
        let value = u16::from(kind) << 8;
        let bytes = device.control_in(TO_HUB, USB_REQ_GET_DESCRIPTOR, value, 0, len)?;
        if bytes.len() < least || bytes[1] != kind {
            return Err(EMSGSIZE);
        }
        Ok(HubDescriptor {
            ports: bytes[2],
            characteristics: u16::from_le_bytes([bytes[3], bytes[4]]),
            power_delay: bytes[5],
            packet_delay: if super_speed {
                u16::from_le_bytes([bytes[8], bytes[9]])
            } else {
                0
            },
        })
    }

    /// How long its translator thinks, in the controller's units.
    fn think_time(&self) -> u8 {
        (self.characteristics >> 5 & 3) as u8
    }
}

/// The ports of a hub that is plugged in.
struct External {
    device: Arc<UsbDevice>,
    descriptor: HubDescriptor,
    /// It translates for slow devices, and has a translator for each port.
    translates: bool,
    multi: bool,
    current: u32,
    packet_delay: u16,
}

impl External {
    fn set(&self, on: bool, feature: u16, index: u16) -> Result {
        let request = if on {
            USB_REQ_SET_FEATURE
        } else {
            USB_REQ_CLEAR_FEATURE
        };
        self.device
            .control_out(TO_PORT, request, feature, index, &[])
    }
}

/// What a port of a plugged hub means with its four bytes
/// (`wPortStatus` and `wPortChange`).
fn port_status(bytes: &[u8], super_speed: bool) -> Result<PortStatus> {
    let bytes: &[u8; 4] = bytes.first_chunk().ok_or(EMSGSIZE)?;
    let status = u16::from_le_bytes([bytes[0], bytes[1]]);
    let changes = u16::from_le_bytes([bytes[2], bytes[3]]);
    let has = |bit: u32| status & 1 << bit != 0;
    let speed = if super_speed {
        Speed::Super
    } else if has(9) {
        Speed::Low
    } else if has(10) {
        Speed::High
    } else {
        Speed::Full
    };
    // `USB_SS_PORT_LS_SS_INACTIVE` and `USB_SS_PORT_LS_COMP_MOD`.
    let stuck = matches!(status >> 5 & 0xf, 6 | 10);
    Ok(PortStatus {
        device: has(0).then_some(speed),
        enabled: has(1),
        resetting: has(4),
        powered: has(if super_speed { 9 } else { 8 }),
        over_current: has(3),
        needs_warm_reset: super_speed && stuck,
        changes,
    })
}

impl Ports for External {
    fn count(&self) -> u8 {
        self.descriptor.ports
    }

    fn is_super_speed(&self) -> bool {
        self.device.speed() >= Speed::Super
    }

    fn status(&self, port: u8) -> Result<PortStatus> {
        let bytes = self
            .device
            .control_in(TO_PORT, USB_REQ_GET_STATUS, 0, port.into(), 4)?;
        port_status(&bytes, self.is_super_speed())
    }

    fn acknowledge(&self, port: u8, changes: u16) -> Result {
        for (bit, feature) in CHANGES {
            if changes & bit != 0 {
                self.set(false, feature, port.into())?;
            }
        }
        Ok(())
    }

    fn set_power(&self, port: u8, on: bool) -> Result {
        self.set(on, feature::POWER, port.into())
    }

    fn reset(&self, port: u8, warm: bool) -> Result {
        let feature = if warm {
            feature::WARM_RESET
        } else {
            feature::RESET
        };
        self.set(true, feature, port.into())
    }

    fn disable(&self, port: u8) -> Result {
        if self.is_super_speed() {
            let index = LINK_U3 << 8 | u16::from(port);
            self.set(true, feature::LINK_STATE, index)
        } else {
            self.set(false, feature::ENABLE, port.into())
        }
    }

    fn power_delay(&self) -> u32 {
        (u32::from(self.descriptor.power_delay) * 2).max(100)
    }

    fn current(&self) -> u32 {
        self.current
    }

    fn packet_delay(&self) -> u16 {
        self.packet_delay
    }

    fn place(&self, port: u8, speed: Speed) -> Place {
        let above = &self.device.place;
        let shift = u32::from(self.device.level - 1) * 4;
        let translator = above.translator.or_else(|| {
            let slow = matches!(speed, Speed::Low | Speed::Full);
            (slow && self.translates).then_some(Translator {
                slot: self.device.slot,
                port,
                multi: self.multi,
            })
        });
        Place {
            speed,
            root_port: above.root_port,
            route: above.route | u32::from(port.min(15)) << shift,
            translator,
        }
    }
}

/// The interrupt endpoint of a hub, which tells what ports have changed.
struct Poll {
    endpoint: u8,
    buffer: Buffer,
    len: u32,
    last: Arc<SpinLock<Option<Outcome>>>,
    /// Failures in a row.
    errors: u32,
}

/// A hub that is in use (`struct usb_hub`).
struct Hub {
    ports: Arc<dyn Ports>,
    /// `None`: it is the controller itself.
    device: Option<Arc<UsbDevice>>,
    /// The start of the names of the devices at it.
    prefix: String,
    children: BTreeMap<u8, Child>,
    poll: Option<Poll>,
}

/// A device at a port.
struct Child {
    device: Arc<UsbDevice>,
    /// It is this hub.
    hub: Option<u32>,
    /// What it is to drivers, if it is no hub.
    interfaces: Option<Interfaces>,
}

/// What has happened and was not looked at yet.
#[derive(Default)]
struct Events {
    /// The queue is on it.
    queued: bool,
    start: bool,
    gone: bool,
    /// Ports of the controller, by its numbers.
    roots: BTreeSet<u8>,
    /// Ports of plugged hubs; 0 for the hub itself.
    ports: BTreeSet<(u32, u8)>,
}

/// The devices of a controller.
#[derive(Default)]
struct Tree {
    hubs: BTreeMap<u32, Hub>,
    next: u32,
}

/// A controller with all that is plugged into it.
pub struct Controller {
    hcd: Weak<Hcd>,
    events: SpinLock<Events>,
    tree: Mutex<Tree>,
}

/// Buses that have a number.
static BUSES: crate::ida::Ida = crate::ida::Ida::new();

impl Controller {
    pub fn new(hcd: Weak<Hcd>) -> Arc<Controller> {
        Arc::new(Controller {
            hcd,
            events: SpinLock::__new(Events::default()),
            tree: Mutex::__new(Tree::default()),
        })
    }

    /// The controller runs: look for devices.
    pub fn start(self: &Arc<Self>) {
        self.kick(|events| events.start = true);
    }

    /// Something changed at a port of the controller. Must not wait.
    pub fn port_changed(self: &Arc<Self>, port: u8) {
        self.kick(|events| {
            events.roots.insert(port);
        });
    }

    /// The controller is gone, and all its devices with it.
    pub fn leave(self: &Arc<Self>) {
        self.kick(|events| events.gone = true);
    }

    fn kick(self: &Arc<Self>, note: impl FnOnce(&mut Events)) {
        {
            let mut events = self.events.lock();
            note(&mut events);
            if core::mem::replace(&mut events.queued, true) {
                return;
            }
        }
        let this = self.clone();
        if HUB_WQ
            .push(rust_alloc::boxed::Box::new(move || this.run()))
            .is_err()
        {
            // The next one tries again.
            self.events.lock().queued = false;
        }
    }

    /// `hub_event`, for all hubs.
    fn run(self: &Arc<Self>) {
        loop {
            let events = {
                let mut events = self.events.lock();
                let quiet = events.roots.is_empty() && events.ports.is_empty();
                if quiet && !events.start && !events.gone {
                    events.queued = false;
                    return;
                }
                let taken = core::mem::take(&mut *events);
                events.queued = true;
                taken
            };
            let mut tree = self.tree.lock();
            if events.gone || self.hcd.upgrade().is_none_or(|hcd| hcd.is_gone()) {
                for root in [USB2_ROOT, SUPER_ROOT] {
                    tree.remove(root);
                }
                continue;
            }
            if events.start {
                self.add_roots(&mut tree);
            }
            for port in events.roots {
                if let Some((hub, port)) = tree.root_port(port) {
                    self.port_event(&mut tree, hub, port);
                }
            }
            for (hub, port) in events.ports {
                if port == 0 {
                    self.polled(&mut tree, hub);
                } else {
                    self.port_event(&mut tree, hub, port);
                }
            }
        }
    }

    fn add_roots(self: &Arc<Self>, tree: &mut Tree) {
        let Some(hcd) = self.hcd.upgrade() else {
            return;
        };
        let kinds = hcd.ask(|ops| {
            let mut kinds = [None; u8::MAX as usize];
            for (port, kind) in (1..=ops.ports()).zip(&mut kinds) {
                *kind = ops.is_super_speed(port);
            }
            kinds
        });
        let Ok(kinds) = kinds else {
            return;
        };
        tree.next = 2;
        for (id, super_speed) in [(USB2_ROOT, false), (SUPER_ROOT, true)] {
            let ports: Vec<u8> = (1..=u8::MAX)
                .zip(&kinds)
                .filter(|(_, kind)| **kind == Some(super_speed))
                .map(|(port, _)| port)
                .collect();
            if ports.is_empty() {
                continue;
            }
            let Ok(bus) = BUSES.alloc() else {
                continue;
            };
            let count = ports.len();
            crate::dev_info!(
                hcd.dev(),
                "new USB bus registered, assigned bus number {}, {} port{}\n",
                bus + 1,
                count,
                if count == 1 { "" } else { "s" }
            );
            let ports = Arc::new(Root {
                hcd: hcd.clone(),
                super_speed,
                ports,
            });
            let hub = Hub {
                ports,
                device: None,
                prefix: format!("{}-", bus + 1),
                children: BTreeMap::new(),
                poll: None,
            };
            tree.hubs.insert(id, hub);
            self.activate(tree, id);
        }
    }

    /// Turn the ports of a hub on, and see what is there (`hub_activate`).
    fn activate(self: &Arc<Self>, tree: &mut Tree, id: u32) {
        let Some(hub) = tree.hubs.get(&id) else {
            return;
        };
        let ports = hub.ports.clone();
        for port in 1..=ports.count() {
            // One that has no switch is on.
            let _ = ports.set_power(port, true);
        }
        msleep(ports.power_delay());
        let mut look = Vec::new();
        let mut changed = false;
        for port in 1..=ports.count() {
            let Ok(now) = ports.status(port) else {
                continue;
            };
            if now.enabled && !ports.is_super_speed() {
                let _ = ports.disable(port);
            }
            let seen = change::CONNECTION | change::ENABLE | change::RESET | change::WARM_RESET;
            if now.changes & seen != 0 {
                changed = true;
                let _ = ports.acknowledge(port, now.changes & seen);
            }
            let current = now.over_current || now.changes & change::OVER_CURRENT != 0;
            if now.device.is_some() || now.changes & change::CONNECTION != 0 || current {
                look.push(port);
            }
        }
        // They settle all at once, rather than one after the other.
        if changed || !look.is_empty() {
            msleep(DEBOUNCE_STABLE);
        }
        for port in look {
            self.connect(tree, id, port, true);
        }
    }

    /// `port_event`.
    fn port_event(self: &Arc<Self>, tree: &mut Tree, id: u32, port: u8) {
        let Some(hub) = tree.hubs.get(&id) else {
            return;
        };
        let ports = hub.ports.clone();
        let known = hub.children.contains_key(&port);
        let Ok(mut now) = ports.status(port) else {
            return;
        };
        let changed = |bit: u16| now.changes & bit != 0;
        let mut connect = changed(change::CONNECTION);
        if now.changes != 0 {
            let _ = ports.acknowledge(port, now.changes);
        }
        let name = format!("{}{}", hub.prefix, port);
        if changed(change::ENABLE) && !now.enabled && !connect && known {
            crate::pr_err!("usb {}: disabled by hub (EMI?), re-enabling...\n", name);
            connect = true;
        }
        if changed(change::OVER_CURRENT) {
            // Let it cool down.
            msleep(100);
            let _ = ports.set_power(port, true);
            msleep(ports.power_delay());
            if ports.status(port).is_ok_and(|now| now.over_current) {
                crate::pr_err!("usb {}: over-current condition\n", name);
            }
        }
        if changed(change::CONFIG_ERROR) {
            crate::pr_warn!("usb {}: config error\n", name);
        }
        if now.needs_warm_reset {
            // It gets there for a moment when a device is unplugged.
            for _ in 0..5 {
                if !known || !now.needs_warm_reset {
                    break;
                }
                msleep(20);
                let Ok(next) = ports.status(port) else {
                    return;
                };
                now = next;
            }
            if now.needs_warm_reset {
                // A device that was there has to be set up again.
                connect |= known;
                match reset(&*ports, port, WARM_RESET_TIME, true) {
                    Err(ENOTCONN) if !known => connect = false,
                    Err(_) => {
                        let _ = ports.disable(port);
                    }
                    Ok(_) => connect = true,
                }
            }
        }
        if connect {
            self.connect(tree, id, port, false);
        }
    }

    /// `hub_port_connect_change` and `hub_port_connect`. A port that is
    /// `settled` was given time to, and needs more only if it changed since.
    fn connect(self: &Arc<Self>, tree: &mut Tree, id: u32, port: u8, settled: bool) {
        tree.unplug(id, port);
        let Some(hub) = tree.hubs.get(&id) else {
            return;
        };
        let ports = hub.ports.clone();
        let level = hub.device.as_ref().map_or(0, |device| device.level) + 1;
        let path = format!("{}{}", hub.prefix, port);
        let mut now = if settled {
            ports.status(port)
        } else {
            Err(EAGAIN)
        };
        if !now.is_ok_and(|now| now.changes & change::CONNECTION == 0) {
            now = debounce(&*ports, port);
        }
        let now = match now {
            Ok(now) => now,
            Err(ENODEV) => return,
            Err(_) => {
                crate::pr_err!("usb {}: connect-debounce failed\n", path);
                let _ = ports.disable(port);
                return;
            }
        };
        if now.device.is_none() {
            if !now.powered {
                let _ = ports.set_power(port, true);
            }
            if now.enabled {
                let _ = ports.disable(port);
            }
            return;
        }
        let mut last = ENODEV;
        for attempt in 0..PORT_INIT_TRIES {
            let Some(hcd) = self.hcd.upgrade().filter(|hcd| !hcd.is_gone()) else {
                return;
            };
            let result = set_up(&hcd, &*ports, port, &path, level, attempt)
                .and_then(|(device, about)| self.new_device(tree, id, port, device, about));
            match result {
                Ok(()) => return,
                Err(error) => last = error,
            }
            let _ = ports.disable(port);
            if last == ENOTCONN || last == ENODEV {
                break;
            }
            if attempt == (PORT_INIT_TRIES - 1) / 2 {
                crate::pr_info!("usb {}: attempt power cycle\n", path);
                let _ = ports.set_power(port, false);
                msleep(2 * ports.power_delay());
                let _ = ports.set_power(port, true);
                msleep(ports.power_delay());
            }
        }
        if last != ENOTCONN && last != ENODEV {
            crate::pr_err!("usb {}: unable to enumerate USB device\n", path);
        }
    }

    /// A device that has an address: read the rest and put it to use
    /// (`usb_new_device`).
    fn new_device(
        self: &Arc<Self>,
        tree: &mut Tree,
        id: u32,
        port: u8,
        device: Slot,
        about: DeviceDescriptor,
    ) -> Result {
        let ports = tree.hubs.get(&id).ok_or(ENODEV)?.ports.clone();
        let current = ports.current();
        let is_hub = about.bDeviceClass == CLASS_HUB;
        if is_hub && current <= unit_load(ports.is_super_speed()) {
            let status = device.status(USB_RECIP_DEVICE, 0)?;
            if status & 1 << USB_DEVICE_SELF_POWERED == 0 {
                crate::pr_err!(
                    "usb {}: can't connect bus-powered hub to this port\n",
                    device.path
                );
                return Err(ENOTCONN);
            }
        }
        let mut configs = Vec::new();
        for number in 0..about.bNumConfigurations.min(8) {
            configs.push(device.configuration(number)?);
        }
        let strings = device.strings(&about);
        crate::pr_info!(
            "usb {}: New USB device found, idVendor={:04x}, idProduct={:04x}, bcdDevice={:2x}.{:02x}\n",
            device.path,
            about.idVendor,
            about.idProduct,
            about.bcdDevice >> 8,
            about.bcdDevice & 0xff
        );
        for (what, text) in [
            ("Product", &strings.product),
            ("Manufacturer", &strings.manufacturer),
            ("SerialNumber", &strings.serial),
        ] {
            if let Some(text) = text {
                crate::pr_info!("usb {}: {}: {}\n", device.path, what, text);
            }
        }
        let config = choose(&configs, device.speed(), current).cloned();
        match &config {
            Some(config) => device.configure(config)?,
            None => crate::pr_warn!(
                "usb {}: no configuration chosen from {} choice{}\n",
                device.path,
                configs.len(),
                if configs.len() == 1 { "" } else { "s" }
            ),
        }
        let device = device.keep();
        let mut child = Child {
            device: device.clone(),
            hub: None,
            interfaces: None,
        };
        let mut new = None;
        if let (true, Some(config)) = (is_hub, &config) {
            match self.new_hub(&device, &about, config, &*ports) {
                Ok(hub) => {
                    new = Some(tree.next);
                    child.hub = new;
                    tree.hubs.insert(tree.next, hub);
                    tree.next += 1;
                }
                Err(error) => {
                    crate::pr_err!("hub {}: config failed, {:?}\n", device.path, error)
                }
            }
        }
        if let (false, Some(config)) = (is_hub, &config) {
            match publish(&device, about, strings, config) {
                Ok(interfaces) => child.interfaces = Some(interfaces),
                Err(error) => crate::pr_err!("usb {}: no interfaces, {:?}\n", device.path, error),
            }
        }
        let hub = tree.hubs.get_mut(&id).ok_or(ENODEV)?;
        hub.children.insert(port, child);
        if let Some(new) = new {
            self.poll(tree, new);
            self.activate(tree, new);
        }
        Ok(())
    }

    /// Get a plugged hub going (`hub_configure`).
    fn new_hub(
        &self,
        device: &Arc<UsbDevice>,
        about: &DeviceDescriptor,
        config: &HostConfig,
        above: &dyn Ports,
    ) -> Result<Hub> {
        if device.level >= MAX_LEVEL {
            crate::pr_err!(
                "hub {}: Unsupported bus topology: hub nested too deep\n",
                device.path
            );
            return Err(crate::error::E2BIG);
        }
        let super_speed = device.speed() >= Speed::Super;
        let settings = config.interfaces.first().ok_or(ENODEV)?;
        let single = |setting: &super::config::HostInterface| -> Option<HostEndpoint> {
            let [endpoint] = setting.endpoints[..] else {
                return None;
            };
            let good = endpoint.desc.dir_in() && endpoint.desc.xfer_type() == USB_ENDPOINT_XFER_INT;
            good.then_some(endpoint)
        };
        let mut endpoint = single(&settings[0]).ok_or(ENODEV)?;
        let descriptor = HubDescriptor::read(device, super_speed)?;
        let most = if super_speed { 15 } else { 31 };
        if !(1..=most).contains(&descriptor.ports) {
            crate::pr_err!("hub {}: hub has {} ports!\n", device.path, descriptor.ports);
            return Err(ENODEV);
        }
        // `USB_HUB_PR_HS_SINGLE_TT` and `USB_HUB_PR_HS_MULTI_TT`.
        let translates = device.speed() == Speed::High && matches!(about.bDeviceProtocol, 1 | 2);
        let mut multi = false;
        if translates && about.bDeviceProtocol == 2 {
            let other = settings.iter().find(|at| at.desc.bAlternateSetting == 1);
            if let Some(other) = other.and_then(single)
                && device.set_interface(0, settings, 1).is_ok()
            {
                multi = true;
                endpoint = other;
            } else {
                crate::pr_err!("hub {}: Using single TT\n", device.path);
            }
        }
        let own = device.status(USB_RECIP_DEVICE, 0)? & 1 << USB_DEVICE_SELF_POWERED != 0;
        let what = hcd::Hub {
            ports: descriptor.ports,
            multi,
            think_time: if translates {
                descriptor.think_time()
            } else {
                0
            },
        };
        // Its power and over-current, which are not acted on, but a hub that
        // cannot say is none.
        if device
            .control_in(TO_HUB, USB_REQ_GET_STATUS, 0, 0, 4)?
            .len()
            != 4
        {
            return Err(EMSGSIZE);
        }
        let slot = device.slot;
        device.hcd.ask(move |ops| ops.set_hub(slot, what))??;
        if super_speed {
            let depth = u16::from(device.level) - 1;
            device.control_out(TO_HUB, SET_DEPTH, depth, 0, &[])?;
        }
        let count = descriptor.ports;
        crate::pr_info!(
            "hub {}: {} port{} detected\n",
            device.path,
            count,
            if count == 1 { "" } else { "s" }
        );
        let len = u32::from(endpoint.desc.maxp()).max(1);
        Ok(Hub {
            prefix: format!("{}.", device.path),
            children: BTreeMap::new(),
            poll: Some(Poll {
                endpoint: endpoint.desc.bEndpointAddress,
                buffer: device.hcd.buffer(len as usize)?,
                len,
                last: Arc::new(SpinLock::__new(None)),
                errors: 0,
            }),
            ports: Arc::new(External {
                device: device.clone(),
                descriptor,
                translates,
                multi,
                current: if own {
                    full_load(super_speed)
                } else {
                    unit_load(super_speed).min(above.current())
                },
                packet_delay: above
                    .packet_delay()
                    .saturating_add(descriptor.packet_delay)
                    .saturating_add(PACKET_DELAY),
            }),
            device: Some(device.clone()),
        })
    }

    /// Ask a plugged hub to tell of the next change (`hub_resubmit_irq_urb`).
    fn poll(self: &Arc<Self>, tree: &Tree, id: u32) {
        let hub = tree.hubs.get(&id);
        let Some((device, poll)) = hub.and_then(|hub| hub.device.as_ref().zip(hub.poll.as_ref()))
        else {
            return;
        };
        let last = poll.last.clone();
        let this = Arc::downgrade(self);
        let done = move |outcome: Outcome| {
            *last.lock() = Some(outcome);
            if let Some(this) = this.upgrade() {
                this.kick(|events| {
                    events.ports.insert((id, 0));
                });
            }
        };
        let started = device.hcd.submit(
            device.slot,
            poll.endpoint,
            None,
            Some((&poll.buffer, poll.len)),
            rust_alloc::boxed::Box::new(done),
        );
        if let Err(error) = started
            && !device.is_gone()
        {
            crate::pr_err!("hub {}: cannot be polled, {:?}\n", device.path, error);
        }
    }

    /// The interrupt endpoint of a hub has answered (`hub_irq`).
    fn polled(self: &Arc<Self>, tree: &mut Tree, id: u32) {
        let Some(hub) = tree.hubs.get_mut(&id) else {
            return;
        };
        let (Some(device), Some(poll)) = (hub.device.clone(), hub.poll.as_mut()) else {
            return;
        };
        let Some(outcome) = poll.last.lock().take() else {
            return;
        };
        if device.is_gone() {
            return;
        }
        let mut changed = Vec::new();
        match outcome.status {
            Ok(()) => {
                poll.errors = 0;
                let mut bits = rust_alloc::vec![0; outcome.actual.min(poll.len) as usize];
                let _ = poll.buffer.read_slice(0, &mut bits);
                let has = |port: &u8| {
                    let byte = bits.get(usize::from(port / 8)).copied().unwrap_or(0);
                    byte & 1 << (port % 8) != 0
                };
                changed.extend((0..=hub.ports.count()).filter(has));
            }
            Err(error) => {
                poll.errors += 1;
                if poll.errors >= MAX_ERRORS {
                    crate::pr_err!("hub {}: does not answer any more\n", device.path);
                    return;
                }
                if error == EPIPE {
                    let _ = device.clear_halt(poll.endpoint);
                }
                // Whoever was unplugged fails too; its hub will tell.
                msleep(LONG_RESET_TIME);
            }
        }
        for port in changed {
            if port == 0 {
                self.hub_status(&device, tree, id);
            } else {
                self.port_event(tree, id, port);
            }
        }
        self.poll(tree, id);
    }

    /// Something about the hub as a whole.
    fn hub_status(&self, device: &UsbDevice, tree: &Tree, id: u32) {
        let Ok(bytes) = device.control_in(TO_HUB, USB_REQ_GET_STATUS, 0, 0, 4) else {
            return;
        };
        let Some(changes) = bytes.get(2) else {
            return;
        };
        for feature in feature::HUB_CHANGES {
            if changes & 1 << feature != 0 {
                let _ = device.control_out(TO_HUB, USB_REQ_CLEAR_FEATURE, feature, 0, &[]);
            }
        }
        if let (Some(hub), true) = (tree.hubs.get(&id), changes & 2 != 0) {
            crate::pr_err!("hub {}: over-current change\n", device.path);
            msleep(500);
            for port in 1..=hub.ports.count() {
                let _ = hub.ports.set_power(port, true);
            }
            msleep(hub.ports.power_delay());
        }
    }
}

impl Tree {
    /// The hub and its port for port `port` of the controller.
    fn root_port(&self, port: u8) -> Option<(u32, u8)> {
        [USB2_ROOT, SUPER_ROOT].into_iter().find_map(|id| {
            let ports = &self.hubs.get(&id)?.ports;
            let at = (1..=ports.count())
                .find(|at| ports.place(*at, Speed::Unknown).root_port == port)?;
            Some((id, at))
        })
    }

    /// The device at a port is gone (`usb_disconnect`).
    fn unplug(&mut self, id: u32, port: u8) {
        let hub = self.hubs.get_mut(&id);
        let Some(child) = hub.and_then(|hub| hub.children.remove(&port)) else {
            return;
        };
        crate::pr_info!("usb {}: USB disconnect\n", child.device.path);
        child.device.leave();
        // The farthest first.
        if let Some(hub) = child.hub {
            self.remove(hub);
        }
        drop(child.interfaces);
        let slot = child.device.slot;
        let _ = child.device.hcd.ask(move |ops| ops.release(slot));
    }

    fn remove(&mut self, id: u32) {
        let ports: Vec<u8> = match self.hubs.get(&id) {
            Some(hub) => hub.children.keys().copied().collect(),
            None => return,
        };
        for port in ports {
            self.unplug(id, port);
        }
        let hub = self.hubs.remove(&id);
        if let Some(hub) = hub
            && hub.device.is_none()
            && let Ok(bus) = hub.prefix.trim_end_matches('-').parse::<u32>()
        {
            BUSES.free(bus - 1);
        }
    }
}

/// A device being set up. Its slot is given back unless it is kept.
struct Slot(Option<Arc<UsbDevice>>);

impl Slot {
    fn keep(mut self) -> Arc<UsbDevice> {
        self.0.take().expect("a slot is kept once")
    }
}

impl core::ops::Deref for Slot {
    type Target = UsbDevice;

    fn deref(&self) -> &UsbDevice {
        self.0.as_ref().expect("a slot is kept once")
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(device) = self.0.take() {
            device.leave();
            let slot = device.slot;
            let _ = device.hcd.ask(move |ops| ops.release(slot));
        }
    }
}

/// Wait until the connection has been the same for a while
/// (`hub_port_debounce`).
fn debounce(ports: &dyn Ports, port: u8) -> Result<PortStatus> {
    let mut stable = 0;
    let mut connected = None;
    let mut total = 0;
    loop {
        let now = ports.status(port)?;
        let changed = now.changes & change::CONNECTION != 0;
        let is = now.device.is_some();
        if !changed && connected == Some(is) {
            stable += DEBOUNCE_STEP;
            if stable >= DEBOUNCE_STABLE {
                return Ok(now);
            }
        } else {
            stable = 0;
            connected = Some(is);
        }
        if changed {
            ports.acknowledge(port, change::CONNECTION)?;
        }
        if total >= DEBOUNCE_TIMEOUT {
            return Err(ETIMEDOUT);
        }
        msleep(DEBOUNCE_STEP);
        total += DEBOUNCE_STEP;
    }
}

/// Reset a port: the speed of the device there (`hub_port_reset`).
fn reset(ports: &dyn Ports, port: u8, delay: u32, warm: bool) -> Result<Speed> {
    let super_speed = ports.is_super_speed();
    let mut warm = warm || super_speed && ports.status(port)?.needs_warm_reset;
    let mut delay = delay;
    let mut result = Err(EBUSY);
    for attempt in 0..PORT_RESET_TRIES {
        result = match ports.reset(port, warm) {
            Ok(()) => wait_reset(ports, port, delay),
            Err(error) => Err(error),
        };
        let settled = matches!(result, Ok(_) | Err(ENOTCONN | ENODEV));
        if settled || result == Err(EBUSY) && attempt == PORT_RESET_TRIES - 1 {
            let mut seen = change::RESET;
            if super_speed {
                seen |= change::WARM_RESET | change::LINK_STATE | change::CONNECTION;
            }
            let _ = ports.acknowledge(port, seen);
            let stuck = super_speed && ports.status(port).is_ok_and(|now| now.needs_warm_reset);
            if !stuck {
                break;
            }
            warm = true;
        }
        delay = LONG_RESET_TIME;
    }
    if result.is_ok() {
        // `TRSTRCY`, and some more.
        msleep(10 + 40);
    }
    result
}

/// `hub_port_wait_reset`.
fn wait_reset(ports: &dyn Ports, port: u8, delay: u32) -> Result<Speed> {
    let mut delay = delay;
    let mut waited = 0;
    let now = loop {
        msleep(delay);
        let now = ports.status(port)?;
        if !now.resetting && now.device.is_some() {
            break now;
        }
        if waited >= 2 * SHORT_RESET_TIME {
            delay = LONG_RESET_TIME;
        }
        waited += delay;
        if waited >= RESET_TIMEOUT {
            break now;
        }
    };
    if now.resetting {
        return Err(EBUSY);
    }
    let speed = now.device.ok_or(ENOTCONN)?;
    if now.needs_warm_reset {
        return Err(ENOTCONN);
    }
    if !ports.is_super_speed() && now.changes & change::CONNECTION != 0 {
        ports.acknowledge(port, change::CONNECTION)?;
        return Err(EAGAIN);
    }
    if !now.enabled {
        return Err(EBUSY);
    }
    Ok(speed)
}

/// The size of the control endpoint's packets that a device names, if it
/// can be. `named` is `bMaxPacketSize0`.
fn packet_size(speed: Speed, named: u8) -> Result<u16> {
    match (speed, named) {
        (Speed::Super, 9) => Ok(512),
        (Speed::Low, 8) => Ok(8),
        (Speed::Full | Speed::High, 8 | 16 | 32 | 64) => Ok(named.into()),
        _ => Err(EMSGSIZE),
    }
}

/// Give the device at a port an address and read its descriptor
/// (`hub_port_init`).
fn set_up(
    hcd: &Arc<Hcd>,
    ports: &dyn Ports,
    port: u8,
    path: &str,
    level: u8,
    attempt: u32,
) -> Result<(Slot, DeviceDescriptor)> {
    let delay = if level == 1 {
        ROOT_RESET_TIME
    } else {
        SHORT_RESET_TIME
    };
    let speed = reset(ports, port, delay, false)?;
    let place = ports.place(port, speed);
    let slot = hcd.ask(move |ops| ops.enable(place))??;
    let device = UsbDevice::new(hcd.clone(), slot, place, path.to_string(), level);
    let device = Slot(Some(Arc::new(device)));
    crate::pr_info!(
        "usb {}: new {} USB device using {}\n",
        path,
        speed.name(),
        "xhci_hcd"
    );
    // What the driver begins with (`xhci_setup_addressable_virt_dev`).
    let guess = match speed {
        Speed::Super => 512,
        Speed::Low => 8,
        _ => 64,
    };
    // As Windows does it, which most devices were tried with; then the way
    // the standard has it.
    let windows = speed < Speed::Super && attempt < PORT_INIT_TRIES.div_ceil(2);
    let mut result = Err(ENODEV);
    for retry in 0..GET_DESCRIPTOR_TRIES {
        if retry != 0 {
            msleep(100);
        }
        result = first_contact(&device, ports, port, delay, windows);
        match result {
            Err(EAGAIN) => result = Err(EPROTO),
            _ => break,
        }
    }
    let packet = packet_size(speed, result?).inspect_err(|_| {
        crate::pr_err!("usb {}: Invalid ep0 maxpacket\n", path);
    })?;
    if packet != guess {
        hcd.ask(move |ops| ops.set_packet(slot, packet))??;
    }
    let about = device.device_descriptor().inspect_err(|error| {
        crate::pr_err!(
            "usb {}: device descriptor read/all, error {:?}\n",
            path,
            error
        );
    })?;
    if speed >= Speed::Super && about.bcdUSB < 0x0300 {
        crate::pr_err!(
            "usb {}: got a wrong device descriptor, warm reset device\n",
            path
        );
        let _ = reset(ports, port, WARM_RESET_TIME, true);
        return Err(EINVAL);
    }
    // It could be faster if it says what it would be then
    // (`check_highspeed`).
    if speed == Speed::Full
        && about.bcdUSB >= 0x0200
        && let Ok(other) = device.descriptor(DT_DEVICE_QUALIFIER, 0, 0, QUALIFIER_LEN)
        && other.len() == usize::from(QUALIFIER_LEN)
    {
        crate::pr_info!(
            "usb {}: not running at top speed; connect to a high speed hub\n",
            path
        );
    }
    Ok((device, about))
}

/// Have the device take an address, and read what size of packets it wants:
/// `bMaxPacketSize0`. `EAGAIN`: it may work the next time.
fn first_contact(
    device: &UsbDevice,
    ports: &dyn Ports,
    port: u8,
    delay: u32,
    windows: bool,
) -> Result<u8> {
    let slot = device.slot;
    let read = |len: u16| -> Result<u8> {
        let bytes = device.descriptor(USB_DT_DEVICE, 0, 0, len);
        let size = match bytes.as_deref() {
            Ok([_, USB_DT_DEVICE, _, _, _, _, _, size, ..]) => *size,
            _ => 0,
        };
        match bytes {
            Ok(_) if size != 0 => Ok(size),
            Err(ENODEV) => Err(ENODEV),
            other => {
                let error = other.err().unwrap_or(EPROTO);
                crate::pr_err!(
                    "usb {}: device descriptor read/{}, error {:?}\n",
                    device.path,
                    len,
                    error
                );
                Err(EAGAIN)
            }
        }
    };
    let mut size = None;
    if windows {
        device.hcd.ask(move |ops| ops.address(slot, false))??;
        let first = read(FIRST_READ);
        if reset(ports, port, delay, false)? != device.speed() {
            return Err(ENODEV);
        }
        // The controller may think that it was reset already.
        let _ = device.hcd.ask(move |ops| ops.reset_device(slot))?;
        size = Some(first?);
    }
    let mut addressed: Result<u8, Error> = Err(ENODEV);
    for attempt in 0..SET_ADDRESS_TRIES {
        if attempt != 0 {
            msleep(200);
        }
        addressed = device.hcd.ask(move |ops| ops.address(slot, true))?;
        // After `EPROTO` it needs another slot.
        if !matches!(addressed, Err(error) if error != EPROTO && error != ENODEV) {
            break;
        }
    }
    if let Err(error) = addressed {
        crate::pr_err!(
            "usb {}: device not accepting address, error {:?}\n",
            device.path,
            error
        );
        return Err(error);
    }
    // Some need a while to get used to it.
    msleep(10);
    match size {
        Some(size) => Ok(size),
        None => {
            let size = read(8)?;
            if device.speed() >= Speed::Super {
                // For isochronous transfers; it need not know.
                let delay = ports.packet_delay();
                let _ = device.control_out(USB_RECIP_DEVICE, SET_ISOCH_DELAY, delay, 0, &[]);
            }
            Ok(size)
        }
    }
}
