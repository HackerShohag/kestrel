// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Tests of the hubs with a simulated controller, into which simulated
//! devices and hubs are plugged.

use std::sync::{Mutex as StdMutex, MutexGuard, PoisonError};

use super::*;
use crate::dma::fake::{self, device_write};
use crate::error::ENOENT;
use crate::usb::ch9::{CtrlRequest, USB_DT_CONFIG, USB_DT_STRING};
use crate::usb::hcd::{HostOps, Registration, Transfer};
use crate::usb::{self, DeviceId, Interface, Urb};

/// The hub queue is one for all.
static SERIAL: StdMutex<()> = StdMutex::new(());

/// A kind of device.
#[derive(Clone)]
struct Model {
    speed: Speed,
    about: DeviceDescriptor,
    /// All of the configuration.
    config: Vec<u8>,
    strings: Vec<&'static str>,
    ports: u8,
    self_powered: bool,
    /// How often it does not answer the first read, or its address.
    mute: u32,
    deaf: u32,
}

#[derive(Clone, Default)]
struct Port {
    device: Option<usize>,
    enabled: bool,
    powered: bool,
    stuck: bool,
    changes: u16,
    resets: u32,
    /// How often the connection flickers: when a change was seen, and
    /// during a reset.
    bounces: u32,
    flickers: u32,
}

struct Device {
    model: Model,
    ports: Vec<Port>,
    /// A read of its interrupt endpoint that waits: number and memory.
    poll: Option<(u64, u64, u32)>,
    setting: u16,
}

#[derive(Default)]
struct World {
    roots: Vec<Port>,
    devices: Vec<Device>,
    /// Where the device of a slot is, and whether it has an address.
    slots: BTreeMap<u8, (Place, bool)>,
    log: Vec<String>,
    /// Nothing is cancelled.
    forgetful: bool,
    /// How often the state of one of its own ports was asked for.
    looks: u32,
}

/// USB 2 on ports 1 and 2, SuperSpeed on 3 and 4, and one of no use.
const KINDS: [Option<bool>; 5] = [Some(false), Some(false), Some(true), Some(true), None];

impl World {
    fn port(&mut self, at: &[u8]) -> &mut Port {
        let mut index = usize::from(at[0]) - 1;
        let mut device = None;
        for port in &at[1..] {
            device = match device {
                None => self.roots[index].device,
                Some(hub) => {
                    let hub: &Device = &self.devices[hub];
                    hub.ports[index].device
                }
            };
            index = usize::from(*port) - 1;
        }
        match device {
            None => &mut self.roots[index],
            Some(hub) => &mut self.devices[hub].ports[index],
        }
    }

    /// The device that hears what is sent to `place`.
    fn at(&self, place: &Place) -> Option<usize> {
        let mut port = self.roots.get(usize::from(place.root_port) - 1)?;
        let mut route = place.route;
        while route != 0 {
            let hub = &self.devices[port.device?];
            port = hub.ports.get((route & 15) as usize - 1)?;
            route >>= 4;
        }
        port.device.filter(|_| port.enabled)
    }

    fn status(&self, port: &Port) -> PortStatus {
        PortStatus {
            device: port
                .device
                .filter(|_| port.powered)
                .map(|at| self.devices[at].model.speed),
            enabled: port.enabled,
            resetting: false,
            powered: port.powered,
            over_current: false,
            needs_warm_reset: port.stuck,
            changes: port.changes,
        }
    }

    /// Answer a control request to device `at`: what it sends, if any.
    fn control(&mut self, at: usize, request: CtrlRequest) -> Result<Vec<u8>> {
        let value = request.wValue;
        let index = usize::from(request.wIndex & 0xff);
        let kind = (value >> 8) as u8;
        let device = &mut self.devices[at];
        let model = &device.model;
        let super_speed = model.speed == Speed::Super;
        let mut bytes = match (request.bRequestType, request.bRequest) {
            (0x80, 6) if kind == USB_DT_DEVICE => model.about.to_bytes().to_vec(),
            (0x80, 6) if kind == USB_DT_CONFIG => model.config.clone(),
            (0x80, 6) if kind == USB_DT_STRING && value & 0xff == 0 => vec![4, 3, 7, 4],
            (0x80, 6) if kind == USB_DT_STRING => {
                assert_eq!(request.wIndex, 0x0407, "its own language");
                let text = model.strings.get(usize::from(value & 0xff) - 1);
                let units = text.ok_or(EPIPE)?.encode_utf16().flat_map(u16::to_le_bytes);
                let text: Vec<u8> = units.collect();
                [&[text.len() as u8 + 2, 3][..], &text].concat()
            }
            (0x80, 0) => vec![model.self_powered.into(), 0],
            (0x00, 9) => {
                self.log.push(format!("configure {at} {value}"));
                vec![]
            }
            (0x00, 0x31) => {
                self.log.push(format!("delay {at} {value}"));
                vec![]
            }
            (0x01, 11) if index != 0 => return Err(EPIPE),
            (0x01, 11) => {
                device.setting = value;
                vec![]
            }
            (0xa0, 6) => {
                assert_eq!(kind, if super_speed { 0x2a } else { 0x29 });
                let mut bytes = vec![9, kind, model.ports, 0x20, 0, 10, 0, 0, 0];
                bytes.resize(if super_speed { 12 } else { 9 }, 0);
                if super_speed {
                    bytes[8] = 100;
                }
                bytes
            }
            (0x20, 12) => {
                self.log.push(format!("depth {at} {value}"));
                vec![]
            }
            (0xa0, 0) => vec![0; 4],
            (0xa3, 0) => {
                let port = &self.devices[at].ports[index - 1];
                let now = self.status(port);
                let mut status = u16::from(now.device.is_some()) | u16::from(now.enabled) << 1;
                status |= u16::from(now.powered) << if super_speed { 9 } else { 8 };
                match now.device {
                    Some(Speed::Low) => status |= 1 << 9,
                    Some(Speed::High) => status |= 1 << 10,
                    _ => {}
                }
                [status.to_le_bytes(), port.changes.to_le_bytes()].concat()
            }
            (0x23, 1 | 3) => {
                let on = request.bRequest == 3;
                let port = &mut device.ports[index - 1];
                match value {
                    1 if !on => port.enabled = false,
                    4 | 28 if on => reset_port(port),
                    5 if on => port.enabled = request.wIndex >> 8 != 3,
                    8 => port.powered = on,
                    16..=20 if !on => port.changes &= !(1 << (value - 16)),
                    25 | 26 if !on => port.changes &= !(1 << (value - 19)),
                    29 if !on => port.changes &= !(1 << 5),
                    _ => return Err(EPIPE),
                }
                vec![]
            }
            _ => return Err(EPIPE),
        };
        bytes.truncate(request.wLength.into());
        Ok(bytes)
    }
}

fn reset_port(port: &mut Port) {
    port.resets += 1;
    port.enabled = port.device.is_some();
    if port.stuck {
        port.changes |= change::WARM_RESET | change::LINK_STATE;
    }
    if port.flickers > 0 {
        port.flickers -= 1;
        port.changes |= change::CONNECTION;
    }
    port.stuck = false;
    port.changes |= change::RESET;
}

/// The controller's driver.
struct Driver {
    world: SpinLock<World>,
    core: SpinLock<Option<Arc<Registration>>>,
}

impl Driver {
    fn complete(&self, id: u64, status: Result, actual: u32) {
        let core = self.core.lock().clone();
        let _ = core.unwrap().complete(id, status, actual);
    }

    fn root<R>(&self, port: u8, action: impl FnOnce(&mut Port) -> R) -> Result<R> {
        let mut world = self.world.lock();
        let kind = KINDS[usize::from(port) - 1];
        assert!(kind.is_some(), "a port of no use");
        Ok(action(&mut world.roots[usize::from(port) - 1]))
    }

    fn note(&self, what: String) {
        self.world.lock().log.push(what);
    }
}

impl HostOps for Driver {
    fn ports(&self) -> u8 {
        KINDS.len() as u8
    }
    fn is_super_speed(&self, port: u8) -> Option<bool> {
        KINDS[usize::from(port) - 1]
    }
    fn port_status(&self, port: u8) -> Result<PortStatus> {
        self.world.lock().looks += 1;
        let world = self.world.lock();
        Ok(world.status(&world.roots[usize::from(port) - 1]))
    }
    fn acknowledge(&self, port: u8, changes: u16) -> Result {
        self.root(port, |port| {
            port.changes &= !changes;
            if changes & change::CONNECTION != 0 && port.bounces > 0 {
                port.bounces -= 1;
                port.changes |= change::CONNECTION;
            }
        })
    }
    fn set_power(&self, port: u8, on: bool) -> Result {
        self.root(port, |port| port.powered = on)
    }
    fn reset_port(&self, port: u8, warm: bool) -> Result {
        self.note(format!("reset {port}{}", if warm { " warm" } else { "" }));
        self.root(port, reset_port)
    }
    fn disable_port(&self, port: u8) -> Result {
        self.note(format!("disable {port}"));
        self.root(port, |port| port.enabled = false)
    }
    fn enable(&self, place: Place) -> Result<u8> {
        let mut world = self.world.lock();
        let slot = (1..).find(|slot| !world.slots.contains_key(slot)).unwrap();
        world.slots.insert(slot, (place, false));
        Ok(slot)
    }
    fn address(&self, slot: u8, assign: bool) -> Result<u8> {
        self.note(format!("address {slot} {assign}"));
        let mut world = self.world.lock();
        let place = world.slots[&slot].0;
        let at = world.at(&place).ok_or(EPROTO)?;
        if assign {
            let device = &mut world.devices[at];
            if device.model.deaf > 0 {
                device.model.deaf -= 1;
                return Err(EPROTO);
            }
            world.slots.get_mut(&slot).unwrap().1 = true;
        }
        Ok(slot)
    }
    fn set_packet(&self, slot: u8, bytes: u16) -> Result {
        self.note(format!("packet {slot} {bytes}"));
        Ok(())
    }
    fn configure(&self, slot: u8, drop: &[u8], add: &[HostEndpoint]) -> Result {
        let add: Vec<u8> = add.iter().map(|at| at.desc.bEndpointAddress).collect();
        self.note(format!("endpoints {slot} -{drop:x?} +{add:x?}"));
        Ok(())
    }
    fn set_hub(&self, slot: u8, hub: hcd::Hub) -> Result {
        let hcd::Hub {
            ports,
            multi,
            think_time,
        } = hub;
        self.note(format!("hub {slot} {ports} {multi} {think_time}"));
        Ok(())
    }
    fn reset_device(&self, slot: u8) -> Result {
        self.note(format!("reset device {slot}"));
        Ok(())
    }
    fn release(&self, slot: u8) {
        self.note(format!("release {slot}"));
        self.world.lock().slots.remove(&slot);
    }
    fn submit(&self, transfer: Transfer) -> Result {
        let id = transfer.id;
        let answer = {
            let mut world = self.world.lock();
            let (place, addressed) = world.slots[&transfer.slot];
            let at = world.at(&place);
            match (at, transfer.request) {
                (None, _) => Err(EPROTO),
                (Some(at), None) => {
                    let (address, len) = transfer.data[0];
                    let old = world.devices[at].poll.replace((id, address, len));
                    assert!(old.is_none(), "asked twice");
                    return Ok(());
                }
                (Some(at), Some(request)) => {
                    let model = &mut world.devices[at].model;
                    if !addressed && model.mute > 0 {
                        model.mute -= 1;
                        Err(ETIMEDOUT)
                    } else {
                        world.control(at, request)
                    }
                }
            }
        };
        match answer {
            Ok(bytes) => {
                if let Some((address, _)) = transfer.data.first()
                    && !bytes.is_empty()
                {
                    assert!(device_write(*address, &bytes));
                }
                self.complete(id, Ok(()), bytes.len() as u32);
            }
            Err(error) => self.complete(id, Err(error), 0),
        }
        Ok(())
    }
    fn cancel(&self, _slot: u8, _endpoint: u8, id: u64) -> Result {
        {
            let mut world = self.world.lock();
            if world.forgetful {
                return Err(ENOENT);
            }
            let waits = |at: &&mut Device| at.poll.is_some_and(|poll| poll.0 == id);
            let device = world.devices.iter_mut().find(waits).ok_or(ENOENT)?;
            device.poll = None;
        }
        self.complete(id, Err(ETIMEDOUT), 0);
        Ok(())
    }
}

struct Setup {
    driver: Arc<Driver>,
    hcd: Arc<Hcd>,
    _serial: MutexGuard<'static, ()>,
}

impl Setup {
    /// A controller with nothing in it yet, that the core knows.
    fn new() -> Setup {
        let serial = SERIAL.lock().unwrap_or_else(PoisonError::into_inner);
        let driver = Arc::new(Driver {
            world: SpinLock::__new(World {
                roots: vec![Port::default(); KINDS.len()],
                ..World::default()
            }),
            core: SpinLock::__new(None),
        });
        let core = Registration::new(&fake::device(), driver.clone()).unwrap();
        let hcd = core.hcd().unwrap();
        *driver.core.lock() = Some(Arc::new(core));
        Setup {
            driver,
            hcd,
            _serial: serial,
        }
    }

    fn started() -> Setup {
        let setup = Setup::new();
        setup.start();
        setup
    }

    fn core(&self) -> Arc<Registration> {
        self.driver.core.lock().clone().unwrap()
    }

    fn start(&self) {
        self.core().start();
        HUB_WQ.run_held();
    }

    /// Something happens at a port: the ports on the way to it.
    fn change(&self, at: &[u8], action: impl FnOnce(&mut Port)) {
        let (&port, above) = at.split_last().unwrap();
        let hub = {
            let mut world = self.driver.world.lock();
            action(world.port(at));
            if above.is_empty() {
                None
            } else {
                let hub = world.port(above).device.unwrap();
                world.devices[hub].poll.take()
            }
        };
        if above.is_empty() {
            self.core().port_changed(port);
        } else {
            let (id, address, _) = hub.expect("a hub that is asked");
            assert!(device_write(address, &[1 << port]));
            self.driver.complete(id, Ok(()), 1);
        }
        HUB_WQ.run_held();
    }

    /// Put a device into a port that is not told of it.
    fn put(&self, at: &[u8], model: Model) {
        let mut world = self.driver.world.lock();
        let index = world.devices.len();
        world.devices.push(Device {
            ports: vec![Port::default(); model.ports.into()],
            model,
            poll: None,
            setting: 0,
        });
        let port = world.port(at);
        port.device = Some(index);
        port.enabled = false;
        port.changes |= change::CONNECTION;
    }

    fn plug(&self, at: &[u8], model: Model) {
        let super_speed = model.speed == Speed::Super;
        self.put(at, model);
        // The link of a SuperSpeed one comes up by itself.
        self.change(at, |port| port.enabled = super_speed);
    }

    fn unplug(&self, at: &[u8]) {
        self.change(at, |port| {
            port.device = None;
            port.enabled = false;
            port.changes |= change::CONNECTION;
        });
    }

    fn log(&self) -> Vec<String> {
        core::mem::take(&mut self.driver.world.lock().log)
    }

    fn slots(&self) -> Vec<Place> {
        let world = self.driver.world.lock();
        world.slots.values().map(|slot| slot.0).collect()
    }

    fn resets(&self, at: &[u8]) -> u32 {
        self.driver.world.lock().port(at).resets
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        let core = self.driver.core.lock().take();
        drop(core);
        HUB_WQ.run_held();
    }
}

/// A device with one interface that has an interrupt endpoint.
fn device(speed: Speed) -> Model {
    let super_speed = speed == Speed::Super;
    let interface = [9, 4, 0, 0, 1, 3, 1, 1, 0];
    let mut config = vec![9, 2, 0, 0, 1, 1, 0, 0xa0, 50];
    config.extend(interface);
    config.extend([7, 5, 0x81, 3, 8, 0, 4]);
    if super_speed {
        config.extend([6, 0x30, 0, 0, 8, 0]);
    }
    config[2] = config.len() as u8;
    Model {
        speed,
        about: DeviceDescriptor {
            bcdUSB: if super_speed { 0x0300 } else { 0x0200 },
            bDeviceClass: 0,
            bDeviceSubClass: 0,
            bDeviceProtocol: 0,
            bMaxPacketSize0: match speed {
                Speed::Super => 9,
                Speed::Low => 8,
                _ => 64,
            },
            idVendor: 0x1234,
            idProduct: 0x5678,
            bcdDevice: 0x0100,
            iManufacturer: 0,
            iProduct: 1,
            iSerialNumber: 0,
            bNumConfigurations: 1,
        },
        config,
        strings: vec!["A device"],
        ports: 0,
        self_powered: false,
        mute: 0,
        deaf: 0,
    }
}

fn hub(speed: Speed, protocol: u8) -> Model {
    let mut model = device(speed);
    model.about.bDeviceClass = CLASS_HUB;
    model.about.bDeviceProtocol = protocol;
    model.ports = 4;
    model.self_powered = true;
    if protocol == 2 {
        model.config.extend([9, 4, 0, 1, 1, 9, 0, 2, 0]);
        model.config.extend([7, 5, 0x82, 3, 1, 0, 12]);
        model.config[2] = model.config.len() as u8;
    }
    model
}

fn place(speed: Speed, root_port: u8, route: u32) -> Place {
    Place {
        speed,
        root_port,
        route,
        translator: None,
    }
}

#[test]
fn a_device_is_set_up_as_windows_does_it() {
    let setup = Setup::started();
    setup.plug(&[2], device(Speed::High));
    assert_eq!(
        setup.log(),
        [
            "reset 2",
            "address 1 false",
            "reset 2",
            "reset device 1",
            "address 1 true",
            "endpoints 1 -[] +[81]",
            "configure 0 1",
        ]
    );
    assert_eq!(setup.slots(), [place(Speed::High, 2, 0)]);
    setup.unplug(&[2]);
    assert_eq!(setup.log(), ["release 1"]);
}

#[test]
fn a_super_speed_device_gets_its_address_first() {
    let setup = Setup::started();
    setup.plug(&[4], device(Speed::Super));
    assert_eq!(
        setup.log(),
        [
            "reset 4",
            "address 1 true",
            "delay 0 40",
            "endpoints 1 -[] +[81]",
            "configure 0 1",
        ]
    );
    // One that is no such device after all is reset once more, and given up.
    let mut wrong = device(Speed::Super);
    wrong.about.bcdUSB = 0x0210;
    setup.plug(&[3], wrong);
    assert!(setup.log().contains(&"reset 3 warm".to_string()));
    assert_eq!(setup.slots(), [place(Speed::Super, 4, 0)]);
}

#[test]
fn what_is_there_from_the_start_is_found() {
    let setup = Setup::new();
    setup.put(&[1], device(Speed::Low));
    setup.put(&[3], device(Speed::Super));
    setup.start();
    let found = [place(Speed::Low, 1, 0), place(Speed::Super, 3, 0)];
    assert_eq!(setup.slots(), found);
}

#[test]
fn what_settles_late_at_the_start_is_waited_for() {
    let setup = Setup::new();
    for (port, bounces) in [(1, 3), (2, 1000)] {
        setup.put(&[port], device(Speed::High));
        let mut world = setup.driver.world.lock();
        let port = world.port(&[port]);
        port.bounces = bounces;
        port.changes |= change::CONNECTION;
    }
    setup.start();
    assert_eq!(setup.slots(), [place(Speed::High, 1, 0)]);
    assert_eq!(setup.resets(&[2]), 0);
}

#[test]
fn ports_settle_together_at_the_start() {
    let looks = |setup: &Setup| setup.driver.world.lock().looks;
    let setup = Setup::new();
    setup.put(&[1], device(Speed::High));
    setup.start();
    let at_start = looks(&setup);
    setup.unplug(&[1]);
    let before = looks(&setup);
    setup.plug(&[1], device(Speed::High));
    // One that comes later is watched for a while on its own.
    assert!(looks(&setup) - before > at_start, "{at_start}");
}

#[test]
fn a_port_the_firmware_left_on_is_turned_off_first() {
    let setup = Setup::new();
    for (port, speed) in [(1, Speed::High), (3, Speed::Super)] {
        setup.put(&[port], device(speed));
        setup.driver.world.lock().port(&[port]).enabled = true;
    }
    setup.start();
    let log = setup.log();
    assert_eq!(log[0], "disable 1");
    // A SuperSpeed one cannot be turned on again.
    assert!(!log.contains(&"disable 3".to_string()));
    assert_eq!(setup.slots().len(), 2);
}

#[test]
fn a_connection_has_to_settle() {
    let setup = Setup::started();
    setup.put(&[1], device(Speed::High));
    setup.change(&[1], |port| port.bounces = 5);
    assert_eq!(setup.slots().len(), 1);
    // This one does not in any time.
    setup.put(&[2], device(Speed::High));
    setup.change(&[2], |port| port.bounces = 1000);
    assert_eq!((setup.slots().len(), setup.resets(&[2])), (1, 0));
}

#[test]
fn a_reset_is_repeated_if_the_connection_flickers() {
    let setup = Setup::started();
    setup.put(&[1], device(Speed::High));
    setup.change(&[1], |port| port.flickers = 1);
    assert_eq!((setup.slots().len(), setup.resets(&[1])), (1, 3));
}

#[test]
fn a_port_without_power_gets_it() {
    let setup = Setup::started();
    setup.change(&[2], |port| {
        port.powered = false;
        port.changes |= change::CONNECTION;
    });
    assert!(setup.driver.world.lock().port(&[2]).powered);
}

#[test]
fn a_slow_hub_does_not_translate() {
    let setup = Setup::started();
    setup.plug(&[1], hub(Speed::Full, 0));
    setup.plug(&[1, 1], device(Speed::Low));
    assert_eq!(setup.slots()[1], place(Speed::Low, 1, 1));
}

#[test]
fn the_size_of_packets_is_the_devices() {
    let setup = Setup::started();
    let mut model = device(Speed::Full);
    model.about.bMaxPacketSize0 = 16;
    setup.plug(&[1], model.clone());
    assert!(setup.log().contains(&"packet 1 16".to_string()));
    // Not every number is one.
    model.about.bMaxPacketSize0 = 17;
    setup.plug(&[2], model);
    assert_eq!(setup.slots().len(), 1);
    let sizes = [
        (Speed::Super, 9, Ok(512)),
        (Speed::Super, 64, Err(EMSGSIZE)),
        (Speed::High, 64, Ok(64)),
        (Speed::Full, 8, Ok(8)),
        (Speed::Full, 9, Err(EMSGSIZE)),
        (Speed::Low, 8, Ok(8)),
        (Speed::Low, 64, Err(EMSGSIZE)),
    ];
    for (speed, named, size) in sizes {
        assert_eq!(packet_size(speed, named), size);
    }
}

#[test]
fn a_device_that_fails_at_first_is_tried_again() {
    let setup = Setup::started();
    // Once: the same slot does.
    let mut model = device(Speed::High);
    model.mute = 1;
    setup.plug(&[1], model.clone());
    assert_eq!((setup.slots().len(), setup.resets(&[1])), (1, 3));
    setup.unplug(&[1]);
    setup.log();
    // Never: after two rounds it is asked the way of the standard.
    model.mute = u32::MAX;
    setup.plug(&[1], model.clone());
    assert_eq!(setup.slots().len(), 1);
    let log = setup.log();
    let slots = log.iter().filter(|at| at.starts_with("release")).count();
    assert_eq!(slots, 2);
    setup.unplug(&[1]);
    // One that never takes its address is left alone.
    model.mute = 0;
    model.deaf = u32::MAX;
    setup.plug(&[1], model);
    assert!(setup.slots().is_empty());
    let mut world = setup.driver.world.lock();
    let port = world.port(&[1]);
    assert!(!port.enabled && port.powered);
}

#[test]
fn a_hub_brings_its_devices() {
    let setup = Setup::started();
    setup.plug(&[1], hub(Speed::High, 1));
    let log = setup.log();
    assert!(log.contains(&"hub 1 4 false 1".to_string()), "{log:?}");
    setup.plug(&[1, 3], device(Speed::Full));
    setup.plug(&[1, 4], hub(Speed::High, 2));
    setup.plug(&[1, 4, 2], device(Speed::Low));
    setup.plug(&[1, 4, 3], device(Speed::High));
    let slow = |speed, route, slot, port, multi| Place {
        translator: Some(Translator { slot, port, multi }),
        ..place(speed, 1, route)
    };
    let all = [
        place(Speed::High, 1, 0),
        slow(Speed::Full, 3, 1, 3, false),
        place(Speed::High, 1, 4),
        slow(Speed::Low, 0x24, 3, 2, true),
        place(Speed::High, 1, 0x34),
    ];
    assert_eq!(setup.slots(), all);
    // The hub with more translators was set to use them.
    assert_eq!(setup.driver.world.lock().devices[2].setting, 1);
    assert!(setup.log().contains(&"endpoints 3 -[81] +[82]".to_string()));

    // The devices go before their hubs.
    setup.unplug(&[1, 4]);
    assert_eq!(setup.log(), ["release 4", "release 5", "release 3"]);
    setup.unplug(&[1]);
    assert_eq!(setup.log(), ["release 2", "release 1"]);
}

#[test]
fn a_translator_far_away_translates_too() {
    let setup = Setup::started();
    setup.plug(&[1], hub(Speed::High, 1));
    // This one is slow itself, and so has none.
    setup.plug(&[1, 2], hub(Speed::Full, 0));
    setup.plug(&[1, 2, 4], device(Speed::Low));
    let translator = Some(Translator {
        slot: 1,
        port: 2,
        multi: false,
    });
    let last = *setup.slots().last().unwrap();
    assert_eq!((last.route, last.translator), (0x42, translator));
    assert!(setup.log().contains(&"hub 2 4 false 0".to_string()));
}

#[test]
fn a_super_speed_hub_knows_how_deep_it_is() {
    let setup = Setup::started();
    setup.plug(&[3], hub(Speed::Super, 3));
    setup.plug(&[3, 1], hub(Speed::Super, 3));
    setup.plug(&[3, 1, 2], device(Speed::Super));
    let log = setup.log();
    for depth in ["depth 0 0", "depth 1 1"] {
        assert!(log.contains(&depth.to_string()), "{log:?}");
    }
    // Each says 100 ns, and Linux adds 40.
    for delay in ["delay 0 40", "delay 1 180", "delay 2 320"] {
        assert!(log.contains(&delay.to_string()), "{log:?}");
    }
    assert_eq!(setup.slots()[2], place(Speed::Super, 3, 0x21));
}

#[test]
fn hubs_end_somewhere() {
    let setup = Setup::started();
    let mut at = Vec::new();
    for _ in 0..5 {
        at.push(1);
        setup.plug(&at, hub(Speed::High, 1));
    }
    at.push(2);
    setup.plug(&at, device(Speed::High));
    assert_eq!(setup.slots()[5], place(Speed::High, 1, 0x2_1111));
    // The sixth is there but its ports are not used.
    at[5] = 3;
    setup.plug(&at, hub(Speed::High, 1));
    let world = setup.driver.world.lock();
    assert_eq!(world.slots.len(), 7);
    assert!(world.devices.last().unwrap().poll.is_none());
}

#[test]
fn a_hub_without_power_of_its_own_does_not_feed_another() {
    let setup = Setup::started();
    let mut weak = hub(Speed::High, 1);
    weak.self_powered = false;
    setup.plug(&[1], weak.clone());
    setup.log();
    setup.plug(&[1, 1], weak);
    // Trying again would not help.
    assert_eq!(
        setup.log().iter().filter(|at| *at == "release 2").count(),
        1
    );
    assert_eq!(setup.slots().len(), 1);
    // Nor a device that wants more than a little.
    let mut hungry = device(Speed::High);
    hungry.config[8] = 51;
    setup.log();
    setup.plug(&[1, 2], hungry);
    let log = setup.log();
    assert!(!log.iter().any(|at| at.starts_with("configure")), "{log:?}");
    setup.plug(&[1, 3], device(Speed::High));
    assert!(setup.log().contains(&"configure 3 1".to_string()));
}

#[test]
fn a_hub_that_stumbles_is_asked_again() {
    let setup = Setup::started();
    setup.plug(&[1], hub(Speed::High, 1));
    let fail = || {
        let poll = setup.driver.world.lock().devices[0].poll.take();
        if let Some((id, ..)) = poll {
            setup.driver.complete(id, Err(EPROTO), 0);
            HUB_WQ.run_held();
        }
        poll.is_some()
    };
    for _ in 1..MAX_ERRORS {
        assert!(fail());
    }
    setup.plug(&[1, 1], device(Speed::High));
    assert_eq!(setup.slots().len(), 2);
    // That set it back; now it fails for good.
    let failed = (0..100).take_while(|_| fail()).count();
    assert_eq!(failed as u32, MAX_ERRORS);
}

#[test]
fn a_port_that_is_stuck_gets_a_warm_reset() {
    let setup = Setup::started();
    setup.plug(&[3], device(Speed::Super));
    setup.log();
    setup.change(&[3], |port| {
        port.stuck = true;
        port.enabled = false;
        port.changes |= change::LINK_STATE;
    });
    let log = setup.log();
    assert_eq!(log[..2], ["reset 3 warm", "release 1"]);
    assert_eq!(setup.slots().len(), 1);
    assert_eq!(setup.driver.world.lock().port(&[3]).changes, 0);
    // So does one whose device has gone meanwhile.
    setup.change(&[3], |port| {
        port.stuck = true;
        port.device = None;
        port.changes |= change::LINK_STATE;
    });
    assert!(setup.slots().is_empty());
}

#[test]
fn a_port_that_is_disabled_is_enabled_again() {
    let setup = Setup::started();
    setup.plug(&[1], device(Speed::High));
    setup.log();
    setup.change(&[1], |port| {
        port.enabled = false;
        port.changes |= change::ENABLE;
    });
    assert_eq!(setup.log()[0], "release 1");
    assert_eq!(setup.slots().len(), 1);
    // A change that means nothing, and one of a port that is not there.
    setup.change(&[1], |port| port.changes |= change::RESET);
    setup.core().port_changed(77);
    HUB_WQ.run_held();
    assert_eq!(setup.log(), Vec::<String>::new());
    assert_eq!(setup.driver.world.lock().port(&[1]).changes, 0);
}

#[test]
fn nothing_is_left_of_a_controller_that_goes() {
    let setup = Setup::started();
    setup.plug(&[1], hub(Speed::High, 1));
    setup.plug(&[1, 2], device(Speed::High));
    assert!(Arc::strong_count(&setup.hcd) > 2);
    setup.log();
    let core = setup.driver.core.lock().take();
    drop(core);
    // It is gone, and asked for nothing.
    HUB_WQ.run_held();
    assert!(setup.log().is_empty());
    assert_eq!(Arc::strong_count(&setup.hcd), 1);
    // The next one can have the numbers of its buses.
    let number = BUSES.alloc().unwrap();
    BUSES.free(number);
    assert_eq!(number, 0);
}

#[test]
fn the_ports_of_a_plugged_hub_say_what_they_are() {
    let read = |status: u16, changes: u16, super_speed| {
        let bytes = [status.to_le_bytes(), changes.to_le_bytes()].concat();
        port_status(&bytes, super_speed).unwrap()
    };
    let now = read(0x0103, 1, false);
    assert_eq!(
        (now.device, now.enabled, now.powered),
        (Some(Speed::Full), true, true)
    );
    assert_eq!((now.changes, now.over_current), (change::CONNECTION, false));
    assert_eq!(read(0x0301, 0, false).device, Some(Speed::Low));
    assert_eq!(read(0x0501, 0, false).device, Some(Speed::High));
    let now = read(0x0118, 0, false);
    assert!(now.device.is_none() && now.resetting && now.over_current);
    // Of a SuperSpeed one some bits are others.
    let now = read(0x0203, 0x0060, true);
    assert_eq!((now.device, now.powered), (Some(Speed::Super), true));
    assert_eq!(now.changes, change::WARM_RESET | change::LINK_STATE);
    assert!(!now.needs_warm_reset && !read(0x0103, 0, true).powered);
    assert!(read(0x02c1, 0, true).needs_warm_reset && read(0x0341, 0, true).needs_warm_reset);
    assert_eq!(port_status(&[0; 3], false), Err(EMSGSIZE));
}

#[test]
fn a_device_says_what_it_is_and_changes_its_settings() {
    let setup = Setup::started();
    let mut model = hub(Speed::High, 2);
    model.about.iSerialNumber = 2;
    model.about.iManufacturer = 9;
    model.strings = vec!["A hub", "007"];
    setup.plug(&[1], model.clone());
    let device = UsbDevice::new(
        setup.hcd.clone(),
        1,
        place(Speed::High, 1, 0),
        "1-1".to_string(),
        1,
    );
    let strings = device.strings(&model.about);
    // It has no string 9.
    assert_eq!(strings.manufacturer, None);
    assert_eq!(strings.product.as_deref(), Some("A hub"));
    assert_eq!(strings.serial.as_deref(), Some("007"));
    model.about.iManufacturer = 0;
    assert_eq!(device.strings(&model.about).manufacturer, None);

    let config = device.configuration(0).unwrap();
    device.configure(&config).unwrap();
    setup.log();
    let settings = &config.interfaces[0];
    let setting = || setup.driver.world.lock().devices[0].setting;
    device.set_interface(0, settings, 1).unwrap();
    device.set_interface(0, settings, 0).unwrap();
    assert_eq!(setting(), 0);
    let both = ["endpoints 1 -[81] +[82]", "endpoints 1 -[82] +[81]"];
    assert_eq!(setup.log(), both);
    assert_eq!(device.set_interface(0, settings, 2), Err(EINVAL));
    assert_eq!(device.set_interface(1, settings, 1), Err(EINVAL));
    // If the device refuses, the controller goes back too.
    let refused = [settings[0].clone(), settings[1].clone()].map(|mut setting| {
        setting.desc.bInterfaceNumber = 7;
        setting
    });
    assert_eq!(device.set_interface(0, &refused, 1), Err(EPIPE));
    assert_eq!(setup.log(), both);
    // What is unplugged is not asked.
    device.leave();
    assert_eq!(device.configuration(0), Err(ENODEV));
    assert_eq!(device.clear_halt(0x81), Err(ENODEV));
}

/// A driver that keeps on reading.
struct Reader {
    urb: Urb,
    _name: String,
}

struct ReaderDriver;

/// What the driver has seen.
static SEEN: SpinLock<Vec<String>> = SpinLock::__new(Vec::new());

crate::usb_device_table!(
    READER_TABLE,
    <ReaderDriver as usb::Driver>::IdInfo,
    [(DeviceId::from_interface_info(3, 1, 1), 42)]
);

impl usb::Driver for ReaderDriver {
    type IdInfo = u32;
    type Data<'bound> = Reader;
    const ID_TABLE: usb::IdTable<u32> = &READER_TABLE;

    fn probe<'bound>(
        interface: &'bound Interface<crate::device::Core<'_>>,
        id: &DeviceId,
        info: Option<&'bound u32>,
    ) -> impl crate::init::PinInit<Reader, Error> + 'bound {
        assert_eq!(
            (*id, info),
            (DeviceId::from_interface_info(3, 1, 1), Some(&42))
        );
        let name = format!(
            "{:?} {:?}",
            interface.as_ref().name(),
            interface.phys().unwrap()
        );
        SEEN.lock().push(format!("probe {name}"));
        crate::init::pin_init_from_fn(move || {
            let buffer = interface.usb_device().hcd.buffer(8)?;
            let complete = |urb: &Urb, outcome: Outcome| {
                let mut bytes = vec![0; outcome.actual as usize];
                urb.buffer().read_slice(0, &mut bytes).unwrap();
                let again = urb.submit(None, 8);
                let what = format!("{:?} {bytes:?} {again:?}", outcome.status);
                SEEN.lock().push(what);
            };
            let urb = Urb::new(interface, 0x81, buffer, Box::new(complete));
            urb.submit(None, 8)?;
            assert_eq!(urb.submit(None, 8), Err(EBUSY));
            if interface.descriptor().idProduct == 0xdead {
                return Err(EINVAL);
            }
            *URB.lock() = Some(urb.clone());
            Ok(Reader { urb, _name: name })
        })
    }

    fn disconnect<'bound>(
        interface: &'bound Interface<crate::device::Core<'_>>,
        data: core::pin::Pin<&Reader>,
    ) {
        let gone = interface.usb_device().is_gone();
        let again = data.urb.submit(None, 8);
        SEEN.lock().push(format!("disconnect {gone} {again:?}"));
    }
}

static READER: usb::Adapter<ReaderDriver> = usb::Adapter::new("reader");

/// The transfer of the last one.
static URB: SpinLock<Option<Urb>> = SpinLock::__new(None);

fn seen() -> Vec<String> {
    core::mem::take(&mut *SEEN.lock())
}

#[test]
fn a_driver_reads_until_the_device_is_unplugged() {
    let setup = Setup::started();
    usb::BUS.register(&READER);
    setup.plug(&[2], device(Speed::High));
    let probed = seen();
    assert_eq!(probed.len(), 1);
    assert!(
        probed[0].starts_with("probe \"1-2:1.0\" \"usb-"),
        "{probed:?}"
    );
    assert!(probed[0].ends_with("-2/input0\""), "{probed:?}");
    for number in 1..=2 {
        let (id, address, _) = setup.driver.world.lock().devices[0].poll.take().unwrap();
        assert!(device_write(address, &[number, 7]));
        setup.driver.complete(id, Ok(()), 2);
        assert_eq!(seen(), [format!("Ok(()) [{number}, 7] Ok(())")]);
    }
    setup.unplug(&[2]);
    let ended = seen();
    assert_eq!(ended.len(), 2, "{ended:?}");
    assert!(
        ended[0].starts_with("Err") && ended[0].ends_with("[] Err(EPERM)"),
        "{ended:?}"
    );
    assert_eq!(ended[1], "disconnect true Err(EPERM)");

    // The driver goes, and the device stays.
    setup.plug(&[2], device(Speed::High));
    seen();
    usb::BUS.unregister("reader");
    assert_eq!(seen().last().unwrap(), "disconnect false Err(EPERM)");
    assert_eq!(setup.slots().len(), 1);
    // A hub is nobody's.
    let count = || usb::BUS.devices().len();
    assert_eq!(count(), 1);
    setup.plug(&[1], hub(Speed::High, 1));
    assert_eq!(count(), 1);
    setup.unplug(&[2]);
    assert_eq!(count(), 0);
}

#[test]
fn a_transfer_can_be_stopped_and_started() {
    let setup = Setup::started();
    usb::BUS.register(&READER);
    setup.plug(&[1], device(Speed::High));
    let urb = URB.lock().take().unwrap();
    let waits = || setup.driver.world.lock().devices[0].poll.is_some();
    seen();
    assert!(waits());
    urb.kill();
    // It ended at the device, and was not started again by what it calls.
    assert!(!waits());
    assert_eq!(seen(), ["Err(ETIMEDOUT) [] Err(EPERM)"]);
    urb.submit(None, 8).unwrap();
    assert!(waits());
    // A controller that forgets it does not hold anybody up.
    setup.driver.world.lock().forgetful = true;
    urb.kill();
    assert_eq!(seen(), ["Err(ETIMEDOUT) [] Err(EPERM)"]);
    setup.driver.world.lock().forgetful = false;

    // Nor does a driver that gives up leave one behind.
    let mut model = device(Speed::High);
    model.about.idProduct = 0xdead;
    setup.plug(&[2], model);
    assert!(setup.driver.world.lock().devices[1].poll.is_none());
    assert_eq!(seen()[1..], ["Err(ETIMEDOUT) [] Err(EPERM)"]);
    usb::BUS.unregister("reader");
    seen();
}
