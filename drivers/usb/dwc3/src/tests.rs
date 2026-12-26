// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! The driver on a simulated controller ([`sim`]), bound from a device
//! tree like the phone's: once under the serial gadget, as it is used, and
//! once under a small gadget driver that can queue any request.

mod sim;

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::device::property::FwNode;
use kernel::error::{ECONNRESET, EINVAL, ESHUTDOWN, Error, Result};
use kernel::phy::{self, Phy, PhyMode, PhyOps};
use kernel::platform::Bus;
use kernel::reset::{self, ResetOps};
use kernel::sync::SpinLock;
use kernel::testing::FdtBuilder;
use kernel::usb::ch9::*;
use kernel::usb::gadget::{
    Complete, DriverRegistration, Ep, Gadget, GadgetDriver, Request, SetupStage, register_driver,
};

use crate::regs::*;
use sim::{Sim, Stall};

/// The parts every test has of its own: registers, interrupt, names.
static NEXT: AtomicU32 = AtomicU32::new(0);

struct NoopPhy;

impl PhyOps for NoopPhy {}

struct Setup {
    bus: &'static Bus,
    sim: Sim,
    phy: Phy,
    /// The controller's name, and the device's.
    name: String,
}

type Properties<'a> = &'a dyn Fn(&mut FdtBuilder);

fn controller_node(tree: &mut FdtBuilder, at: u32, spi: u32, extra: Properties<'_>) {
    tree.begin(&format!("usb@{at:x}"));
    tree.strings("compatible", &["snps,dwc3"]);
    tree.cells("reg", &[at, 0xcd00]);
    tree.cells("interrupt-parent", &[1]);
    tree.cells("interrupts", &[0, spi, 4]);
    tree.cells("iommus", &[5, 0x740, 0]);
    tree.strings("dr_mode", &["peripheral"]);
    tree.strings("maximum-speed", &["high-speed"]);
    tree.cells("phys", &[2]);
    tree.strings("phy-names", &["usb2-phy"]);
    extra(tree);
    tree.end();
}

fn begin_tree(at: u32) -> FdtBuilder {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[1]);
    tree.begin("intc@8000000");
    tree.strings("compatible", &["arm,gic-v3"]);
    tree.cells("#interrupt-cells", &[3]);
    tree.flag("interrupt-controller");
    tree.cells("phandle", &[1]);
    tree.end();
    // Providers are known by their path, so every test has its own.
    tree.begin(&format!("phy{at:x}"));
    tree.cells("#phy-cells", &[0]);
    tree.cells("phandle", &[2]);
    tree.end();
    tree
}

impl Setup {
    fn new() -> Setup {
        Setup::with(&|_| {}, &|_| {})
    }

    /// A controller with more in its node, and other registers.
    fn with(extra: Properties<'_>, change: &dyn Fn(&Sim)) -> Setup {
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let (at, spi) = (0x4000_0000 + id * 0x10_0000, 200 + id);
        let sim = Sim::new(at as usize, spi + 32);
        change(&sim);
        let mut tree = begin_tree(at);
        controller_node(&mut tree, at, spi, extra);
        tree.end();
        let tree = tree.finish();
        let phy = Phy::new(Arc::new(NoopPhy));
        let node = FwNode::root(tree).unwrap();
        let node = node
            .get_child_by_name(&std::ffi::CString::new(format!("phy{at:x}")).unwrap())
            .unwrap();
        phy::add_provider(&node, phy.clone());
        let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
        bus.populate(tree);
        crate::dwc3::THIS_MODULE.init_on(bus);
        Setup {
            bus,
            sim,
            phy,
            name: format!("{at:x}.usb"),
        }
    }

    fn is_bound(&self) -> bool {
        self.bus
            .devices()
            .iter()
            .any(|(_, _, driver)| *driver == Some("dwc3"))
    }

    fn unbind(&self) -> bool {
        let name = std::ffi::CString::new(self.name.as_str()).unwrap();
        self.bus.unbind(&name)
    }
}

fn request(kind: u8, number: u8, value: u16, index: u16, length: u16) -> CtrlRequest {
    CtrlRequest {
        bRequestType: kind,
        bRequest: number,
        wValue: value,
        wIndex: index,
        wLength: length,
    }
}

fn descriptor(kind: u8, length: u16) -> CtrlRequest {
    let value = u16::from(kind) << 8;
    request(USB_DIR_IN, USB_REQ_GET_DESCRIPTOR, value, 0, length)
}

const HALT_ON: u8 = USB_REQ_SET_FEATURE;
const HALT_OFF: u8 = USB_REQ_CLEAR_FEATURE;

fn halt(what: u8, address: u8) -> CtrlRequest {
    request(
        USB_RECIP_ENDPOINT,
        what,
        USB_ENDPOINT_HALT,
        address.into(),
        0,
    )
}

fn status_of(recipient: u8, index: u16) -> CtrlRequest {
    request(USB_DIR_IN | recipient, USB_REQ_GET_STATUS, 0, index, 2)
}

/// Give the device an address and a configuration.
#[track_caller]
fn configure(sim: &Sim, value: u16) {
    let address = request(0, USB_REQ_SET_ADDRESS, 9, 0, 0);
    assert_eq!(sim.control(address, &[]), Ok(Vec::new()));
    let set = request(0, USB_REQ_SET_CONFIGURATION, value, 0, 0);
    assert_eq!(sim.control(set, &[]), Ok(Vec::new()));
}

/// Wait for something another thread does.
#[track_caller]
fn wait_for(what: &str, ready: impl Fn() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "waited for {what}"
        );
        std::thread::sleep(Duration::from_micros(20));
    }
}

// The serial gadget.

mod serial {
    use super::*;
    use kestrel_usb_gadget::serial::{self, Options};

    const BULK_IN: u8 = 0x81;
    const BULK_OUT: u8 = 0x01;
    const NOTIFY: u8 = 0x82;

    #[test]
    fn a_host_finds_the_serial_gadget_and_talks_to_it() {
        let setup = Setup::new();
        let sim = &setup.sim;
        assert!(setup.is_bound());
        assert_eq!((setup.phy.power_count(), setup.phy.init_count()), (1, 1));
        assert_eq!(setup.phy.mode(), PhyMode::UsbDevice);
        assert!(!sim.is_running(), "nothing to show yet");

        let gadget = serial::load(Options {
            udc: Some(setup.name.clone()),
            ..Options::default()
        })
        .unwrap();
        let uart = gadget.ports()[0].line().uart().clone();
        let received = Arc::new(SpinLock::__new(Vec::<u8>::new()));
        let sink = received.clone();
        uart.open(Arc::new(move |bytes: &[u8]| sink.lock().extend(bytes)))
            .unwrap();

        sim.reset(Speed::High);
        // As Linux's hosts do.
        let device = sim.control(descriptor(USB_DT_DEVICE, 64), &[]).unwrap();
        assert_eq!((device.len(), device[7]), (18, 64));
        let config = sim.control(descriptor(USB_DT_CONFIG, 255), &[]).unwrap();
        assert_eq!(
            config.len(),
            usize::from(u16::from_le_bytes([config[2], config[3]]))
        );
        assert_eq!(
            sim.control(descriptor(USB_DT_CONFIG, 9), &[]).unwrap(),
            config[..9]
        );
        // A descriptor there is none of.
        assert_eq!(sim.control(descriptor(0x55, 64), &[]), Err(Stall));
        configure(sim, 2);
        for address in [BULK_IN, BULK_OUT, NOTIFY] {
            assert!(sim.is_enabled(address), "{address:#x}");
        }
        assert_eq!(sim.control(status_of(0, 0), &[]).unwrap(), [1, 0]);

        // The line's settings go to the device and back.
        let coding = [0x00, 0xc2, 0x01, 0x00, 0, 0, 8];
        let set = request(0x21, 0x20, 0, 0, 7);
        assert_eq!(sim.control(set, &coding), Ok(Vec::new()));
        let get = request(0xa1, 0x21, 0, 0, 7);
        assert_eq!(sim.control(get, &[]).unwrap(), coding);

        sim.write_wait(BULK_OUT, b"hello");
        wait_for("the greeting", || received.lock().as_slice() == b"hello");
        assert_eq!(uart.write(b"answer"), Ok(6));
        assert_eq!(sim.read_wait(BULK_IN), b"answer");

        // Enough to go round the rings more than once, both ways.
        received.lock().clear();
        for n in 0..600u32 {
            sim.write_wait(BULK_OUT, &[n as u8; 512]);
        }
        wait_for("all packets", || received.lock().len() == 600 * 512);
        let in_order = received
            .lock()
            .chunks(512)
            .enumerate()
            .all(|(n, packet)| packet.iter().all(|&byte| byte == n as u8));
        assert!(in_order);
        for n in 0..600u32 {
            let line = format!("line {n}\n");
            assert_eq!(uart.write(line.as_bytes()), Ok(line.len()));
            assert_eq!(sim.read_wait(BULK_IN), line.as_bytes());
        }

        // The cable is pulled and comes back, at full speed.
        sim.unplug();
        assert!(!sim.is_enabled(BULK_IN));
        assert_eq!(uart.write(b"later"), Ok(5));
        sim.reset(Speed::Full);
        configure(sim, 2);
        assert_eq!(sim.read_wait(BULK_IN), b"later");
        assert_eq!(uart.write(&[1; 100]), Ok(100));
        assert_eq!(sim.read_wait(BULK_IN), [1; 64]);
        assert_eq!(sim.read_wait(BULK_IN), [1; 36]);

        // Without the gadget there is nothing to see.
        uart.close();
        drop(gadget);
        assert!(!sim.is_running());
        assert_eq!(sim.reg(DWC3_DSTS) & DWC3_DSTS_DEVCTRLHLT, 0);
    }
}

// Any request, by a gadget driver made for that.

/// What came back: the bytes received, and how it went.
type Done = (Vec<u8>, Result);

#[derive(Default)]
struct TesterState {
    gadget: Option<Arc<Gadget>>,
    ep0_request: Option<Box<Request>>,
    /// How to answer the next vendor request to the host.
    answer: Vec<u8>,
    zero: bool,
    delay: bool,
    events: Vec<&'static str>,
    ep0_done: Vec<Done>,
}

/// Vendor requests carry data on endpoint zero; configuration 1 has a pair
/// of bulk endpoints.
struct Tester {
    name: String,
    state: SpinLock<TesterState>,
}

impl Tester {
    fn gadget(&self) -> Arc<Gadget> {
        self.state.lock().gadget.clone().unwrap()
    }

    fn ep(&self, address: u8) -> Arc<Ep> {
        let gadget = self.gadget();
        let ep = gadget.eps().iter().find(|ep| ep.address() == address);
        ep.unwrap().clone()
    }

    fn event(&self, event: &'static str) {
        self.state.lock().events.push(event);
    }

    fn events(&self) -> Vec<&'static str> {
        core::mem::take(&mut self.state.lock().events)
    }

    fn ep0_done(&self) -> Vec<Done> {
        core::mem::take(&mut self.state.lock().ep0_done)
    }

    /// Queue what was put off.
    fn answer_now(&self) {
        let mut request = self.state.lock().ep0_request.take().unwrap();
        request.length = 0;
        request.zero = false;
        self.gadget().ep0().queue(request).unwrap();
    }

    fn bulk(&self, enable: bool) -> Result {
        for (address, size) in [(0x81, 512), (0x01, 512)] {
            let ep = self.ep(address);
            if enable {
                ep.set_desc(Some(EndpointDescriptor {
                    bEndpointAddress: address,
                    bmAttributes: USB_ENDPOINT_XFER_BULK,
                    wMaxPacketSize: size,
                    bInterval: 0,
                }));
                ep.enable()?;
            } else {
                ep.disable()?;
            }
        }
        Ok(())
    }
}

impl GadgetDriver for Tester {
    fn function(&self) -> &str {
        &self.name
    }

    fn max_speed(&self) -> Speed {
        Speed::High
    }

    fn bind(self: Arc<Self>, gadget: &Arc<Gadget>) -> Result {
        let me = Arc::downgrade(&self);
        let complete: Complete = Arc::new(move |_, request| {
            if let Some(me) = me.upgrade() {
                let mut state = me.state.lock();
                state
                    .ep0_done
                    .push((request.received().to_vec(), request.status));
                state.ep0_request = Some(request);
            }
        });
        let request = gadget.ep0().alloc_request(1024, complete)?;
        let mut state = self.state.lock();
        state.gadget = Some(gadget.clone());
        state.ep0_request = Some(request);
        Ok(())
    }

    fn unbind(&self, _gadget: &Arc<Gadget>) {
        let mut state = self.state.lock();
        state.gadget = None;
        state.ep0_request = None;
        state.events.push("unbind");
    }

    fn setup(&self, gadget: &Arc<Gadget>, ctrl: &CtrlRequest) -> Result<SetupStage> {
        if (ctrl.bRequestType, ctrl.bRequest) == (0, USB_REQ_SET_CONFIGURATION) {
            self.bulk(false)?;
            if ctrl.wValue == 1 {
                self.bulk(true)?;
            }
        } else if ctrl.bRequestType & USB_TYPE_MASK != USB_TYPE_VENDOR {
            return Err(EINVAL);
        }
        let mut state = self.state.lock();
        if core::mem::take(&mut state.delay) {
            return Ok(SetupStage::Delayed);
        }
        let answer = core::mem::take(&mut state.answer);
        let mut request = state.ep0_request.take().ok_or(EINVAL)?;
        request.zero = state.zero;
        drop(state);
        if ctrl.is_in() {
            request.fill(&answer);
        } else {
            request.length = ctrl.wLength.into();
        }
        gadget.ep0().queue(request).map_err(|failed| {
            self.state.lock().ep0_request = Some(failed.request);
            failed.error
        })?;
        Ok(SetupStage::Queued)
    }

    fn disconnect(&self, _gadget: &Arc<Gadget>) {
        self.event("disconnect");
        let _ = self.bulk(false);
    }

    fn suspend(&self, _gadget: &Arc<Gadget>) {
        self.event("suspend");
    }

    fn resume(&self, _gadget: &Arc<Gadget>) {
        self.event("resume");
    }
}

/// Requests of a test, and what became of them in order.
#[derive(Clone)]
struct Requests {
    ep: Arc<Ep>,
    done: Arc<SpinLock<Vec<Done>>>,
}

impl Requests {
    fn new(ep: Arc<Ep>) -> Requests {
        Requests {
            ep,
            done: Arc::new(SpinLock::__new(Vec::new())),
        }
    }

    /// A request to send `data`, or to receive as many bytes.
    fn make(&self, data: &[u8]) -> Box<Request> {
        let done = self.done.clone();
        let complete: Complete = Arc::new(move |_, request| {
            done.lock()
                .push((request.received().to_vec(), request.status));
        });
        let mut request = self.ep.alloc_request(data.len(), complete).unwrap();
        request.fill(data);
        request
    }

    fn queue(&self, request: Box<Request>) -> Result {
        self.ep.queue(request).map_err(|failed| failed.error)
    }

    fn take(&self) -> Vec<Done> {
        core::mem::take(&mut self.done.lock())
    }

    #[track_caller]
    fn wait(&self, count: usize) -> Vec<Done> {
        wait_for("requests to come back", || self.done.lock().len() >= count);
        self.take()
    }
}

struct Rig {
    _driver: DriverRegistration,
    tester: Arc<Tester>,
    setup: Setup,
}

impl Rig {
    fn new() -> Rig {
        Rig::on(Setup::new())
    }

    fn on(setup: Setup) -> Rig {
        let tester = Arc::new(Tester {
            name: setup.name.clone(),
            state: SpinLock::__new(TesterState::default()),
        });
        let driver = register_driver(tester.clone(), Some(&setup.name), false).unwrap();
        Rig {
            _driver: driver,
            tester,
            setup,
        }
    }

    /// At high speed, with the bulk endpoints on.
    fn configured() -> Rig {
        let rig = Rig::new();
        rig.sim().reset(Speed::High);
        configure(rig.sim(), 1);
        rig.tester.ep0_done();
        rig
    }

    fn sim(&self) -> &Sim {
        &self.setup.sim
    }

    fn to_host(&self) -> Requests {
        Requests::new(self.tester.ep(0x81))
    }

    fn from_host(&self) -> Requests {
        Requests::new(self.tester.ep(0x01))
    }
}

fn vendor_in(length: u16) -> CtrlRequest {
    request(USB_DIR_IN | USB_TYPE_VENDOR, 1, 0, 0, length)
}

fn vendor_out(length: u16) -> CtrlRequest {
    request(USB_TYPE_VENDOR, 2, 0, 0, length)
}

fn bytes(length: usize) -> Vec<u8> {
    (0..length).map(|n| (n % 253) as u8).collect()
}

#[test]
fn control_transfers_of_every_length() {
    let rig = Rig::new();
    let sim = rig.sim();
    sim.reset(Speed::High);
    for length in [1, 63, 64, 65, 128, 512, 1000, 1024] {
        let data = bytes(length);
        // Shorter than asked: the end must show, also after a full packet.
        for asked in [length as u16, 2000] {
            {
                let mut state = rig.tester.state.lock();
                state.answer = data.clone();
                state.zero = length < usize::from(asked);
            }
            assert_eq!(sim.control(vendor_in(asked), &[]).unwrap(), data);
        }
        rig.tester.ep0_done();
        assert_eq!(
            sim.control(vendor_out(length as u16), &data),
            Ok(Vec::new())
        );
        assert_eq!(rig.tester.ep0_done(), [(data.clone(), Ok(()))]);
        // The host may stop early.
        let some = &data[..length / 2];
        sim.control(vendor_out(length as u16), some).unwrap();
        assert_eq!(rig.tester.ep0_done(), [(some.to_vec(), Ok(()))]);
    }
    // No data either way.
    assert_eq!(sim.control(vendor_in(5), &[]).unwrap(), []);
    assert_eq!(sim.control(vendor_out(0), &[]), Ok(Vec::new()));
}

#[test]
fn an_answer_can_take_its_time() {
    let rig = Rig::new();
    let sim = rig.sim();
    sim.reset(Speed::High);
    sim.control(request(0, USB_REQ_SET_ADDRESS, 9, 0, 0), &[])
        .unwrap();
    rig.tester.state.lock().delay = true;
    let set = request(0, USB_REQ_SET_CONFIGURATION, 1, 0, 0);
    std::thread::scope(|scope| {
        let host = scope.spawn(|| sim.control(set, &[]));
        std::thread::sleep(Duration::from_millis(20));
        assert!(!host.is_finished(), "the host is told to wait");
        assert_eq!(rig.tester.gadget().state(), DeviceState::Address);
        rig.tester.answer_now();
        assert_eq!(host.join().unwrap(), Ok(Vec::new()));
    });
    assert_eq!(rig.tester.gadget().state(), DeviceState::Configured);
}

#[test]
fn a_host_that_changes_its_mind_is_followed() {
    let rig = Rig::new();
    let sim = rig.sim();
    sim.reset(Speed::High);
    for _ in 0..3 {
        // It asks for data and then for something else.
        rig.tester.state.lock().answer = bytes(100);
        sim.setup(vendor_in(100));
        wait_for("the data stage", || {
            rig.tester.state.lock().ep0_request.is_none()
        });
        rig.tester.ep0_done();
        let device = sim.control(status_of(0, 0), &[]);
        assert_eq!(device.unwrap(), [0, 0]);
        assert_eq!(rig.tester.ep0_done(), [(Vec::new(), Err(ECONNRESET))]);
    }
    // A reset in the middle of one.
    rig.tester.state.lock().answer = bytes(100);
    sim.setup(vendor_in(100));
    wait_for("the data stage", || {
        rig.tester.state.lock().ep0_request.is_none()
    });
    sim.reset(Speed::High);
    assert_eq!(rig.tester.ep0_done(), [(Vec::new(), Err(ESHUTDOWN))]);
    configure(sim, 1);
}

#[test]
fn bulk_requests_of_every_length() {
    let rig = Rig::configured();
    let sim = rig.sim();
    let (to_host, from_host) = (rig.to_host(), rig.from_host());
    for round in 0..40 {
        for length in [0, 1, 511, 512, 513, 1024, 5000] {
            let data = bytes(length);
            let mut request = to_host.make(&data);
            request.zero = round % 2 == 0;
            let ends_full = length != 0 && length % 512 == 0;
            let packets = (length.div_ceil(512)).max(1) + usize::from(ends_full && request.zero);
            to_host.queue(request).unwrap();
            let mut got = Vec::new();
            for _ in 0..packets {
                got.extend(sim.read_wait(0x81));
            }
            assert_eq!(got, data);
            assert_eq!(sim.read(0x81), Ok(None));
            assert_eq!(to_host.wait(1), [(data.clone(), Ok(()))]);

            from_host.queue(from_host.make(&data)).unwrap();
            for packet in data.chunks(512) {
                sim.write_wait(0x01, packet);
            }
            if length == 0 {
                sim.write_wait(0x01, &[]);
            }
            assert_eq!(from_host.wait(1), [(data, Ok(()))]);
        }
        // A short packet ends the request early, wherever it is.
        for (room, sent) in [(5000, 3), (5000, 1024 + 7), (2048, 512 + 1)] {
            let data = bytes(sent);
            from_host.queue(from_host.make(&bytes(room))).unwrap();
            for packet in data.chunks(512) {
                sim.write_wait(0x01, packet);
            }
            assert_eq!(from_host.wait(1), [(data, Ok(()))]);
        }
    }
}

#[test]
fn more_requests_than_the_ring_holds_wait_their_turn() {
    let rig = Rig::configured();
    let sim = rig.sim();
    let to_host = rig.to_host();
    for n in 0..700u32 {
        let mut request = to_host.make(&n.to_le_bytes());
        // Most of them report with a later one.
        request.no_interrupt = n % 8 != 7;
        to_host.queue(request).unwrap();
    }
    for n in 0..700u32 {
        assert_eq!(sim.read_wait(0x81), n.to_le_bytes());
    }
    // The last four do not ask to be reported.
    let done = to_host.wait(696);
    assert_eq!(done.len(), 696);
    for (n, (sent, status)) in done.iter().enumerate() {
        assert_eq!(
            (sent.as_slice(), *status),
            (&(n as u32).to_le_bytes()[..], Ok(()))
        );
    }
}

#[test]
fn requests_can_be_taken_back() {
    let rig = Rig::configured();
    let sim = rig.sim();
    let from_host = rig.from_host();
    let ids: Vec<u64> = (0..300)
        .map(|_| {
            let request = from_host.make(&[0; 512]);
            let id = request.id();
            from_host.queue(request).unwrap();
            id
        })
        .collect();
    // One that waits for room in the ring goes alone.
    from_host.ep.dequeue(ids[290]).unwrap();
    assert_eq!(from_host.take(), [(Vec::new(), Err(ECONNRESET))]);
    // The others stop the transfer, and all that were in the ring go.
    from_host.ep.dequeue(ids[0]).unwrap();
    let gone = from_host.wait(255);
    assert_eq!(gone.len(), 255);
    assert!(gone.iter().all(|(_, status)| *status == Err(ECONNRESET)));
    assert_eq!(from_host.ep.dequeue(ids[0]), Err(EINVAL));
    sim.settle();
    // What waited does not move by itself: Linux starts it with the next
    // request.
    from_host.queue(from_host.make(&[0; 512])).unwrap();
    for n in 0..45 {
        sim.write_wait(0x01, &[n; 9]);
    }
    let done = from_host.wait(45);
    for (n, (data, status)) in done.iter().enumerate() {
        assert_eq!((data.as_slice(), *status), (&[n as u8; 9][..], Ok(())));
    }
}

#[test]
fn transfers_are_not_stopped_during_a_control_transfer() {
    let rig = Rig::configured();
    let sim = rig.sim();
    // The device has data for the host, which takes its time.
    let ask = || {
        rig.tester.state.lock().answer = bytes(100);
        sim.setup(vendor_in(100));
        wait_for("the data stage", || {
            rig.tester.state.lock().ep0_request.is_none()
        });
        sim.settle();
    };
    let from_host = rig.from_host();
    let queue = || {
        let request = from_host.make(&[0; 512]);
        let id = request.id();
        from_host.queue(request).unwrap();
        id
    };
    let id = queue();
    ask();
    from_host.ep.dequeue(id).unwrap();
    // Neither is a new request started.
    queue();
    std::thread::sleep(Duration::from_millis(5));
    assert_eq!(from_host.take(), []);
    // The next control transfer frees them.
    sim.control(status_of(0, 0), &[]).unwrap();
    assert_eq!(from_host.wait(1), [(Vec::new(), Err(ECONNRESET))]);
    sim.write_wait(0x01, b"next");
    assert_eq!(from_host.wait(1), [(b"next".to_vec(), Ok(()))]);

    // The same when the endpoint is turned off.
    queue();
    ask();
    from_host.ep.disable().unwrap();
    std::thread::sleep(Duration::from_millis(5));
    assert_eq!(from_host.take(), [], "the controller still has it");
    sim.unplug();
    assert_eq!(from_host.wait(1), [(Vec::new(), Err(ESHUTDOWN))]);
}

#[test]
fn an_answer_on_endpoint_zero_can_be_taken_back() {
    let rig = Rig::configured();
    let sim = rig.sim();
    let id = rig.tester.state.lock().ep0_request.as_ref().unwrap().id();
    rig.tester.state.lock().answer = bytes(100);
    sim.setup(vendor_in(100));
    wait_for("the data stage", || {
        rig.tester.state.lock().ep0_request.is_none()
    });
    sim.settle();
    rig.tester.gadget().ep0().dequeue(id).unwrap();
    assert_eq!(rig.tester.ep0_done(), [(Vec::new(), Err(ECONNRESET))]);
    assert_eq!(sim.control(status_of(0, 0), &[]).unwrap(), [0, 0]);
}

#[test]
fn a_halted_endpoint_refuses_until_the_host_clears_it() {
    let rig = Rig::configured();
    let sim = rig.sim();
    let (to_host, from_host) = (rig.to_host(), rig.from_host());
    to_host.queue(to_host.make(b"waits")).unwrap();
    from_host.queue(from_host.make(&[0; 512])).unwrap();
    // The device may not halt an endpoint with data on its way.
    assert!(to_host.ep.set_halt().is_err());
    for address in [0x81, 0x01] {
        assert_eq!(sim.control(halt(HALT_ON, address), &[]), Ok(Vec::new()));
        let status = status_of(USB_RECIP_ENDPOINT, address.into());
        assert_eq!(sim.control(status, &[]).unwrap(), [1, 0]);
    }
    assert_eq!(sim.read(0x81), Err(Stall));
    assert_eq!(sim.write(0x01, b"no"), Err(Stall));
    // Queued meanwhile: it goes when the halt is cleared; what was there
    // before is given back.
    to_host.queue(to_host.make(b"goes")).unwrap();
    for address in [0x81, 0x01] {
        assert_eq!(sim.control(halt(HALT_OFF, address), &[]), Ok(Vec::new()));
        let status = status_of(USB_RECIP_ENDPOINT, address.into());
        assert_eq!(sim.control(status, &[]).unwrap(), [0, 0]);
    }
    assert_eq!(to_host.wait(1)[0].1, Err(kernel::error::EPIPE));
    assert_eq!(from_host.wait(1)[0].1, Err(kernel::error::EPIPE));
    assert_eq!(sim.read_wait(0x81), b"goes");
    assert_eq!(to_host.wait(1), [(b"goes".to_vec(), Ok(()))]);

    // Wedged: the host cannot clear it.
    to_host.ep.set_wedge().unwrap();
    assert_eq!(sim.control(halt(HALT_OFF, 0x81), &[]), Ok(Vec::new()));
    assert_eq!(sim.read(0x81), Err(Stall));
    to_host.ep.clear_halt().unwrap();
    sim.settle();
    to_host.queue(to_host.make(b"again")).unwrap();
    assert_eq!(sim.read_wait(0x81), b"again");
    // An endpoint that is off, or not there.
    for address in [0x82, 0x8f] {
        assert_eq!(sim.control(halt(HALT_ON, address), &[]), Err(Stall));
    }
}

#[test]
fn everything_comes_back_when_the_host_goes() {
    let rig = Rig::configured();
    let sim = rig.sim();
    for unplug in [true, false, true] {
        let (to_host, from_host) = (rig.to_host(), rig.from_host());
        for _ in 0..300 {
            to_host.queue(to_host.make(b"left")).unwrap();
            from_host.queue(from_host.make(&[0; 100])).unwrap();
        }
        rig.tester.events();
        if unplug {
            sim.unplug();
            assert_eq!(rig.tester.gadget().state(), DeviceState::NotAttached);
            assert_eq!(rig.tester.gadget().speed(), Speed::Unknown);
        } else {
            sim.reset(Speed::High);
        }
        assert_eq!(rig.tester.events(), ["disconnect"]);
        for requests in [&to_host, &from_host] {
            let done = requests.take();
            assert_eq!(done.len(), 300);
            assert!(done.iter().all(|(_, status)| *status == Err(ESHUTDOWN)));
        }
        assert_eq!(to_host.queue(to_host.make(b"no")), Err(ESHUTDOWN));
        // And works again.
        sim.reset(Speed::High);
        configure(sim, 1);
        to_host.queue(to_host.make(b"back")).unwrap();
        assert_eq!(sim.read_wait(0x81), b"back");
    }
}

#[test]
fn a_sleeping_host_can_be_woken_if_it_allowed_that() {
    let rig = Rig::configured();
    let sim = rig.sim();
    let gadget = rig.tester.gadget();
    rig.tester.events();
    let feature = |what| request(0, what, USB_DEVICE_REMOTE_WAKEUP, 0, 0);
    // The device does not offer it.
    assert_eq!(sim.control(feature(USB_REQ_SET_FEATURE), &[]), Err(Stall));
    gadget.set_remote_wakeup(true).unwrap();
    sim.suspend();
    assert_eq!(rig.tester.events(), ["suspend"]);
    assert_eq!(gadget.wakeup(), Err(EINVAL), "the host did not allow it");
    sim.resume();
    assert_eq!(rig.tester.events(), ["resume"]);

    let allow = feature(USB_REQ_SET_FEATURE);
    assert_eq!(sim.control(allow, &[]), Ok(Vec::new()));
    assert_eq!(sim.control(status_of(0, 0), &[]).unwrap(), [2, 0]);
    sim.suspend();
    gadget.wakeup().unwrap();
    assert_eq!(sim.wakeups(), 1);
    sim.settle();
    assert_eq!(rig.tester.events(), ["suspend", "resume"]);
    assert_eq!(gadget.wakeup(), Err(EINVAL), "the host is awake");
}

#[test]
fn test_modes_start_after_the_status_stage() {
    let rig = Rig::configured();
    let sim = rig.sim();
    let mode = |mode: u8| {
        let index = u16::from(mode) << 8;
        request(0, USB_REQ_SET_FEATURE, USB_DEVICE_TEST_MODE, index, 0)
    };
    assert_eq!(sim.control(mode(9), &[]), Err(Stall));
    assert_eq!(sim.reg(DWC3_DCTL) & DWC3_DCTL_TSTCTRL_MASK, 0);
    sim.control(mode(USB_TEST_PACKET), &[]).unwrap();
    assert_eq!(
        sim.reg(DWC3_DCTL) & DWC3_DCTL_TSTCTRL_MASK,
        u32::from(USB_TEST_PACKET) << DWC3_DCTL_TSTCTRL_SHIFT
    );
    sim.reset(Speed::High);
    assert_eq!(sim.reg(DWC3_DCTL) & DWC3_DCTL_TSTCTRL_MASK, 0);
}

#[test]
fn a_controller_that_lost_count_is_started_again() {
    let rig = Rig::configured();
    let sim = rig.sim();
    let to_host = rig.to_host();
    to_host.queue(to_host.make(b"lost")).unwrap();
    rig.tester.events();
    sim.lose_count();
    assert_eq!(to_host.wait(1), [(Vec::new(), Err(ESHUTDOWN))]);
    wait_for("the device to come back", || {
        sim.is_running() && sim.reg(DWC3_DEVTEN) != 0
    });
    wait_for("the recovery to end", || {
        to_host.queue(to_host.make(b"?")) == Err(ESHUTDOWN) && sim.is_running()
    });
    std::thread::sleep(Duration::from_millis(20));
    sim.reset(Speed::High);
    configure(sim, 1);
    let to_host = rig.to_host();
    to_host.queue(to_host.make(b"found")).unwrap();
    assert_eq!(sim.read_wait(0x81), b"found");
}

#[test]
fn an_unbound_driver_leaves_the_hardware_off() {
    let rig = Rig::configured();
    let to_host = rig.to_host();
    to_host.queue(to_host.make(b"never")).unwrap();
    rig.tester.events();
    assert!(rig.setup.unbind());
    assert_eq!(rig.tester.events(), ["disconnect", "unbind"]);
    assert_eq!(to_host.take(), [(Vec::new(), Err(ESHUTDOWN))]);
    let sim = rig.sim();
    assert!(!sim.is_running());
    assert_eq!(sim.reg(DWC3_DEVTEN), 0);
    assert_eq!(sim.reg(DWC3_GEVNTADRLO), 0);
    assert_eq!(sim.reg(DWC3_GEVNTSIZ), DWC3_GEVNTSIZ_INTMASK);
    assert_eq!(
        (rig.setup.phy.power_count(), rig.setup.phy.init_count()),
        (0, 0)
    );
    assert!(!sim.region.is_claimed());
    // A gadget somebody still holds is of no use, and does no harm.
    assert!(to_host.queue(to_host.make_plain()).is_err());
}

impl Requests {
    /// A request without memory for the device, which is gone.
    fn make_plain(&self) -> Box<Request> {
        self.ep.alloc_request(0, Arc::new(|_, _| {})).unwrap()
    }
}

#[test]
fn what_the_driver_cannot_drive_is_refused() {
    let nothing = |_: &mut FdtBuilder| {};
    let set = |offset: usize, value: u32| move |sim: &Sim| sim.region.set(offset, 4, value.into());
    for change in [
        // Nothing there, another controller, an old one, a host.
        set(DWC3_GSNPSID, 0),
        set(DWC3_GSNPSID, 0x3331_3130),
        set(DWC3_GSNPSID, 0x5533_240a),
        set(DWC3_GHWPARAMS0, 1 | 64 << 8),
    ] {
        let setup = Setup::with(&nothing, &change);
        assert!(!setup.is_bound());
        assert_eq!((setup.phy.power_count(), setup.phy.init_count()), (0, 0));
        assert!(!setup.sim.region.is_claimed());
    }
}

#[test]
fn quirks_of_the_device_tree_reach_the_registers() {
    let phone = |tree: &mut FdtBuilder| {
        tree.flag("snps,dis_u2_susphy_quirk");
        tree.flag("snps,dis_enblslpm_quirk");
        tree.flag("snps,parkmode-disable-ss-quirk");
        tree.property("snps,hird-threshold", &[0x10]);
    };
    for (extra, sleeps) in [
        (&phone as Properties<'_>, false),
        (&|_: &mut FdtBuilder| {}, true),
    ] {
        let rig = Rig::on(Setup::with(extra, &|_| {}));
        let sim = rig.sim();
        sim.reset(Speed::High);
        // Clock gating and scrambling on, and a device.
        assert_eq!(sim.reg(DWC3_GCTL), DWC3_GCTL_PRTCAP_DEVICE);
        // Interrupts held back, which release 3.00a needs.
        assert_eq!(sim.reg(DWC3_DEV_IMOD), 1);
        let phy = sim.reg(DWC3_GUSB2PHYCFG);
        assert_eq!(phy & DWC3_GUSB2PHYCFG_SUSPHY != 0, sleeps);
        assert_eq!(phy & DWC3_GUSB2PHYCFG_ENBLSLPM != 0, sleeps);
        let parked = sim.reg(DWC3_GUCTL1) & DWC3_GUCTL1_PARKMODE_DISABLE_SS != 0;
        assert_eq!(parked, !sleeps);
        let threshold = sim.reg(DWC3_DCTL) & DWC3_DCTL_HIRD_THRES_MASK;
        let wanted = if sleeps { 12 } else { 0x10 };
        assert_eq!(threshold >> DWC3_DCTL_HIRD_THRES_SHIFT, wanted);
    }
}

// Qualcomm's glue.

/// The order in which things were done to the hardware.
static GLUE: SpinLock<Vec<(u32, &'static str)>> = SpinLock::__new(Vec::new());

struct GlueReset(u32);

impl ResetOps for GlueReset {
    fn assert(&self, id: u64) -> Result<(), Error> {
        assert_eq!(id, 5);
        GLUE.lock().push((self.0, "reset"));
        Ok(())
    }

    fn deassert(&self, _id: u64) -> Result<(), Error> {
        GLUE.lock().push((self.0, "run"));
        Ok(())
    }
}

#[test]
fn the_glue_starts_the_controller_inside_it() {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let (at, spi) = (0x4000_0000 + id * 0x10_0000, 200 + id);
    let sim = Sim::new(at as usize, spi + 32);
    let glue_at = at + 0xf_8800;
    let glue = kernel::io::fake::add(glue_at as usize, 0x400);
    glue.set_model(Box::new(move |_, offset, _, write| {
        if offset == 0x10 && write.is_some() {
            GLUE.lock().push((at, "vbus"));
        }
        None
    }));
    let mut tree = begin_tree(at);
    tree.begin(&format!("reset{at:x}"));
    tree.cells("#reset-cells", &[1]);
    tree.cells("phandle", &[3]);
    tree.end();
    let clock = format!("clock{at:x}");
    tree.begin(&clock);
    tree.strings("compatible", &["fixed-clock"]);
    tree.cells("#clock-cells", &[0]);
    tree.cells("clock-frequency", &[1000]);
    tree.cells("phandle", &[4]);
    tree.end();
    tree.begin(&format!("usb@{glue_at:x}"));
    tree.strings("compatible", &["qcom,sdm845-dwc3", "qcom,dwc3"]);
    tree.cells("reg", &[glue_at, 0x400]);
    tree.cells("#address-cells", &[1]);
    tree.cells("#size-cells", &[1]);
    tree.flag("ranges");
    tree.cells("clocks", &[4]);
    tree.strings("clock-names", &["core"]);
    tree.cells("resets", &[3, 5]);
    tree.flag("qcom,select-utmi-as-pipe-clk");
    controller_node(&mut tree, at, spi, &|_| {});
    tree.end();
    tree.end();
    let tree = tree.finish();
    let root = FwNode::root(tree).unwrap();
    let node = |name: String| {
        let name = std::ffi::CString::new(name).unwrap();
        root.get_child_by_name(&name).unwrap()
    };
    phy::add_provider(&node(format!("phy{at:x}")), Phy::new(Arc::new(NoopPhy)));
    reset::add_controller(&node(format!("reset{at:x}")), Arc::new(GlueReset(at)), 8);
    kernel::clk::fixed::register_all(&root);
    let running = || kernel::clk::provider::lookup(&clock).unwrap().is_enabled();

    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.populate(tree);
    crate::dwc3::THIS_MODULE.init_on(bus);
    crate::dwc3_qcom::THIS_MODULE.init_on(bus);
    let bound = || {
        let devices = bus.devices();
        let drivers = devices.iter().filter_map(|(_, _, driver)| *driver);
        drivers.collect::<Vec<_>>()
    };
    assert_eq!(bound(), ["dwc3-qcom", "dwc3"]);
    assert!(running());
    // The controller runs from the USB 2 PHY's clock, sees a cable.
    assert_eq!(glue.get(0x08, 4), 1 << 3 | 1 << 0);
    assert_eq!(glue.get(0x10, 4), 1 << 28 | 1 << 20);
    assert_eq!(glue.get(0x30, 4), 1 << 24);
    let order = || {
        let glue = GLUE.lock();
        let mine = glue.iter().filter(|(whose, _)| *whose == at);
        mine.map(|(_, what)| *what).collect::<Vec<_>>()
    };
    assert_eq!(order(), ["reset", "run", "vbus"]);

    // Both go together, the controller first.
    let name = std::ffi::CString::new(format!("{glue_at:x}.usb")).unwrap();
    assert!(bus.unbind(&name));
    assert_eq!(bound(), [] as [&str; 0]);
    assert!(!running());
    assert_eq!(order(), ["reset", "run", "vbus", "reset"]);
    assert_eq!(sim.reg(DWC3_GEVNTSIZ), DWC3_GEVNTSIZ_INTMASK);
}
