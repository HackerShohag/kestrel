// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of `kernel::virtio`: binding and feature negotiation through
//! a fake transport, and the split ring against a fake device that reads
//! and writes it through the IOMMU's view of DMA memory.

use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};

use rust_alloc::boxed::Box;
use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use super::ring::{self, Sg, Virtqueue};
use super::{
    Adapter, Bus, ConfigNotifier, ConfigOps, Device, DeviceId, Driver, IdTable, Registration,
    VirtqueueInfo, feature, status,
};
use crate::device::Core;
use crate::dma::DmaDevice;
use crate::dma::fake::{device_read, device_write};
use crate::error::{EINVAL, EIO, ENODEV, ENOENT, ENOSPC, Error, Result};
use crate::init::PinInit;
use crate::irq::IrqReturn;
use crate::pci;
use crate::str::CStr;
use crate::sync::SpinLock;
use crate::sync::aref::ARef;

/// The tests share the counters below and the simulated PCI functions:
/// one at a time.
static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// The device type the test driver drives (unassigned in the spec).
const TEST_ID: u32 = 0x7e;
/// Device features: the driver takes the first, not the second.
const F_WANTED: u32 = 0;
const F_UNWANTED: u32 = 1;
/// The fake device's configuration: a 64-bit value, then bytes.
const CONFIG_VALUE: u64 = 0x1122_3344_5566_7788;

fn bit(fbit: u32) -> u64 {
    1 << fbit
}

/// A transport whose device is simulated.
struct FakeTransport {
    status: AtomicU8,
    offered: u64,
    /// What the driver side told the device.
    accepted: AtomicU64,
    /// The device refuses `FEATURES_OK`.
    refuse: bool,
    config: SpinLock<[u8; 16]>,
    generation: AtomicU32,
    /// The device changes its configuration during the next read, which
    /// then sees a torn value.
    change_during_read: AtomicBool,
    resets: AtomicU32,
    /// Queues reset one by one.
    queue_resets: AtomicU32,
    deleted: AtomicU32,
    notified: Arc<AtomicU32>,
    dma: SpinLock<Option<DmaDevice>>,
    queues: SpinLock<Vec<Virtqueue>>,
    notifier: SpinLock<Option<ConfigNotifier>>,
}

impl FakeTransport {
    fn new(offered: u64, refuse: bool) -> FakeTransport {
        let mut config = [0; 16];
        config[..8].copy_from_slice(&CONFIG_VALUE.to_le_bytes());
        FakeTransport {
            status: AtomicU8::new(0),
            offered,
            accepted: AtomicU64::new(0),
            refuse,
            config: SpinLock::__new(config),
            generation: AtomicU32::new(0),
            change_during_read: AtomicBool::new(true),
            resets: AtomicU32::new(0),
            queue_resets: AtomicU32::new(0),
            deleted: AtomicU32::new(0),
            notified: Arc::new(AtomicU32::new(0)),
            dma: SpinLock::__new(None),
            queues: SpinLock::__new(Vec::new()),
            notifier: SpinLock::__new(None),
        }
    }

    fn notified(&self) -> u32 {
        self.notified.load(Ordering::Acquire)
    }
}

impl ConfigOps for FakeTransport {
    fn get(&self, offset: usize, buf: &mut [u8]) {
        if self.change_during_read.swap(false, Ordering::AcqRel) {
            self.generation.fetch_add(1, Ordering::AcqRel);
            buf.fill(0xff);
            return;
        }
        buf.copy_from_slice(&self.config.lock()[offset..offset + buf.len()]);
    }

    fn set(&self, offset: usize, buf: &[u8]) {
        self.config.lock()[offset..offset + buf.len()].copy_from_slice(buf);
    }

    fn generation(&self) -> u32 {
        GENERATION_READS.fetch_add(1, Ordering::AcqRel);
        self.generation.load(Ordering::Acquire)
    }

    fn get_status(&self) -> u8 {
        self.status.load(Ordering::Acquire)
    }

    fn set_status(&self, status: u8) {
        assert_ne!(status, 0, "0 is a reset");
        let status = if self.refuse {
            status & !status::FEATURES_OK
        } else {
            status
        };
        self.status.store(status, Ordering::Release);
    }

    fn reset(&self) {
        self.status.store(0, Ordering::Release);
        self.resets.fetch_add(1, Ordering::AcqRel);
        for vq in self.queues.lock().iter() {
            vq.break_queue();
        }
    }

    fn get_features(&self) -> u64 {
        self.offered
    }

    fn finalize_features(&self, features: &mut u64) -> Result {
        let offered = *features;
        ring::vring_transport_features(features);
        // The transport resets queues, as PCI's does.
        *features |= offered & bit(feature::RING_RESET);
        self.accepted.store(*features, Ordering::Release);
        Ok(())
    }

    fn find_vqs(&self, features: u64, vqs: &[VirtqueueInfo]) -> Result<Vec<Option<Virtqueue>>> {
        let dma = self.dma.lock();
        let dma = dma.as_ref().ok_or(ENODEV)?;
        let mut made = Vec::new();
        for (index, info) in vqs.iter().enumerate() {
            let Some(name) = info.name else {
                made.push(None);
                continue;
            };
            let notified = self.notified.clone();
            let vq = ring::vring_create_virtqueue(
                index as u16,
                8,
                64,
                dma,
                features,
                true,
                Box::new(move |_| {
                    notified.fetch_add(1, Ordering::AcqRel);
                    true
                }),
                info.callback.clone(),
                name,
            )?;
            self.queues.lock().push(vq.clone());
            made.push(Some(vq));
        }
        Ok(made)
    }

    fn del_vqs(&self) {
        self.deleted.fetch_add(1, Ordering::AcqRel);
        self.queues.lock().clear();
    }

    fn break_vqs(&self) {
        for vq in self.queues.lock().iter() {
            vq.break_queue();
        }
    }

    fn synchronize_cbs(&self) {}

    fn bus_name(&self) -> &CStr {
        c"0000:00:10.0"
    }

    fn disable_vq_and_reset(&self, _vq: &Virtqueue) -> Result {
        self.queue_resets.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    fn enable_vq_after_reset(&self, _vq: &Virtqueue) -> Result {
        Ok(())
    }
}

fn read16(address: u64) -> u16 {
    let bytes = device_read(address, 2).expect("the IOMMU lets the device read");
    u16::from_le_bytes([bytes[0], bytes[1]])
}

fn read32(address: u64) -> u32 {
    let bytes = device_read(address, 4).expect("the IOMMU lets the device read");
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn read64(address: u64) -> u64 {
    u64::from(read32(address)) | u64::from(read32(address + 4)) << 32
}

fn write16(address: u64, value: u16) {
    assert!(device_write(address, &value.to_le_bytes()));
}

fn write32(address: u64, value: u32) {
    assert!(device_write(address, &value.to_le_bytes()));
}

/// The device's side of a queue: it takes chains off the available ring
/// and puts them on the used ring, through the IOMMU as a device does.
struct FakeDevice {
    desc: u64,
    avail: u64,
    used: u64,
    num: u16,
    last_avail: u16,
}

impl FakeDevice {
    fn of(vq: &Virtqueue) -> FakeDevice {
        FakeDevice {
            desc: vq.desc_addr(),
            avail: vq.avail_addr(),
            used: vq.used_addr(),
            num: vq.vring_size() as u16,
            last_avail: 0,
        }
    }

    /// Serve every chain made available: read the readable buffers and
    /// write `answer` of what was read into the writable ones. Returns
    /// how many chains were served.
    fn serve(&mut self, answer: impl Fn(&[u8]) -> Vec<u8>) -> usize {
        let mut served = 0;
        while self.last_avail != read16(self.avail + 2) {
            let slot = u64::from(self.last_avail % self.num);
            let head = read16(self.avail + 4 + 2 * slot);
            let mut read = Vec::new();
            let mut writable = Vec::new();
            let mut i = head;
            loop {
                let at = self.desc + 16 * u64::from(i);
                let (addr, len, flags) = (read64(at), read32(at + 8), read16(at + 12));
                if flags & 2 == 0 {
                    assert!(writable.is_empty(), "readable buffers come first");
                    read.extend(device_read(addr, len as usize).expect("a readable buffer"));
                } else {
                    writable.push((addr, len as usize));
                }
                if flags & 1 == 0 {
                    break;
                }
                i = read16(at + 14);
            }
            let reply = answer(&read);
            let mut written = 0;
            for (addr, len) in writable {
                let part = &reply[written.min(reply.len())..(written + len).min(reply.len())];
                assert!(device_write(addr, part));
                written += part.len();
            }
            self.use_chain(u32::from(head), written as u32);
            self.last_avail = self.last_avail.wrapping_add(1);
            served += 1;
        }
        served
    }

    /// Put chain `id` on the used ring, `len` bytes written.
    fn use_chain(&self, id: u32, len: u32) {
        let idx = read16(self.used + 2);
        let slot = u64::from(idx % self.num);
        write32(self.used + 4 + 8 * slot, id);
        write32(self.used + 8 + 8 * slot, len);
        write16(self.used + 2, idx.wrapping_add(1));
    }

    /// The driver's `used_event`.
    fn used_event(&self) -> u16 {
        read16(self.avail + 4 + 2 * u64::from(self.num))
    }

    /// Set the device's `avail_event`.
    fn set_avail_event(&self, index: u16) {
        write16(self.used + 4 + 8 * u64::from(self.num), index);
    }
}

/// What the test driver saw.
static PROBES: AtomicU32 = AtomicU32::new(0);
static SEEN_FEATURES: AtomicU64 = AtomicU64::new(0);
static SEEN_CONFIG: AtomicU64 = AtomicU64::new(0);
static SEEN_BYTES: AtomicU32 = AtomicU32::new(0);
/// How often the fake's generation was read, and how often during the
/// probe's configuration reads.
static GENERATION_READS: AtomicU32 = AtomicU32::new(0);
static SEEN_GENERATION_READS: AtomicU32 = AtomicU32::new(0);
static CHANGES: AtomicU32 = AtomicU32::new(0);
static UNBINDS: AtomicU32 = AtomicU32::new(0);
static CALLBACKS: AtomicU32 = AtomicU32::new(0);
/// The device status when the driver's data was dropped.
static STATUS_AT_DROP: AtomicU8 = AtomicU8::new(0xff);

struct TestDriver;

/// The test driver's data: its queue, and the device, to see that it is
/// reset before the data goes.
struct TestData<'bound> {
    _vq: Virtqueue,
    dev: &'bound Device<crate::device::Bound>,
}

impl Drop for TestData<'_> {
    fn drop(&mut self) {
        STATUS_AT_DROP.store(self.dev.status(), Ordering::Release);
    }
}

crate::virtio_device_table!(
    TEST_TABLE,
    <TestDriver as Driver>::IdInfo,
    [(DeviceId::new(TEST_ID), 5u32)]
);

impl Driver for TestDriver {
    type IdInfo = u32;
    type Data<'bound> = TestData<'bound>;
    const ID_TABLE: IdTable<u32> = &TEST_TABLE;
    const FEATURES: &'static [u32] = &[F_WANTED, 3];

    fn probe<'bound>(
        dev: &'bound Device<Core<'_>>,
        info: Option<&'bound u32>,
    ) -> impl PinInit<TestData<'bound>, Error> + 'bound {
        crate::init::pin_init_from_fn(move || {
            assert_eq!(info, Some(&5));
            assert_eq!(dev.id().device(), TEST_ID);
            assert_eq!(dev.bus_name(), c"0000:00:10.0");
            assert_eq!(
                dev.status(),
                status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK,
                "features accepted, the driver not ready yet"
            );
            SEEN_FEATURES.store(dev.features(), Ordering::Release);
            let generations = GENERATION_READS.load(Ordering::Acquire);
            SEEN_CONFIG.store(dev.cread64(0), Ordering::Release);
            dev.cwrite8(9, 0x5a);
            let mut bytes = [0; 2];
            dev.cread_bytes(8, &mut bytes);
            assert_eq!(dev.cread32(8), 0x5a00);
            assert_eq!(dev.cread16(8), 0x5a00);
            assert_eq!(dev.cread8(9), 0x5a);
            SEEN_GENERATION_READS.store(
                GENERATION_READS.load(Ordering::Acquire) - generations,
                Ordering::Release,
            );
            SEEN_BYTES.store(u32::from(u16::from_le_bytes(bytes)), Ordering::Release);
            let callback: ring::Callback = Arc::new(|_: &Virtqueue| {
                CALLBACKS.fetch_add(1, Ordering::AcqRel);
            });
            let vq = dev.find_single_vq(c"requests", Some(callback))?;
            *BOUND.lock() = Some((ARef::from(&**dev), vq.clone()));
            PROBES.fetch_add(1, Ordering::AcqRel);
            Ok(TestData { _vq: vq, dev })
        })
    }

    fn unbind<'bound>(_dev: &'bound Device<Core<'_>>, _data: core::pin::Pin<&TestData<'bound>>) {
        UNBINDS.fetch_add(1, Ordering::AcqRel);
    }

    fn config_changed(dev: &Device) {
        assert_eq!(dev.id().device(), TEST_ID);
        CHANGES.fetch_add(1, Ordering::AcqRel);
    }
}

static TEST_DRIVER: Adapter<TestDriver> = Adapter::new("virtio-test");

/// The device the test driver last bound to, and its queue.
static BOUND: SpinLock<Option<(ARef<Device>, Virtqueue)>> = SpinLock::__new(None);

/// The fake transports by PCI slot, with the virtio bus each puts its
/// device on; the transport driver takes them out as it binds.
#[allow(clippy::type_complexity)]
static TRANSPORTS: SpinLock<Vec<(u16, Arc<FakeTransport>, &'static Bus)>> =
    SpinLock::__new(Vec::new());

/// The transport's PCI driver, for simulated functions: it masters the
/// bus (so the queues get DMA memory) and registers the fake device.
struct Transport;

crate::pci_device_table!(
    TRANSPORT_TABLE,
    <Transport as pci::Driver>::IdInfo,
    [(
        pci::DeviceId::from_id(pci::Vendor::REDHAT_QUMRANET, 0x10f0),
        ()
    )]
);

impl pci::Driver for Transport {
    type IdInfo = ();
    type Data<'bound> = Registration;
    const ID_TABLE: pci::IdTable<()> = &TRANSPORT_TABLE;

    fn probe<'bound>(
        pdev: &'bound pci::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<Registration, Error> + 'bound {
        crate::init::pin_init_from_fn(move || {
            let slot = (pdev.dev_id() >> 3) & 0x1f;
            let (transport, bus) = {
                let mut transports = TRANSPORTS.lock();
                let at = transports
                    .iter()
                    .position(|(found, _, _)| *found == slot)
                    .ok_or(ENODEV)?;
                let (_, transport, bus) = transports.remove(at);
                (transport, bus)
            };
            pdev.set_master();
            let dev: &crate::device::Device<crate::device::Bound> = (**pdev).as_ref();
            *transport.dma.lock() = Some(DmaDevice::new(dev)?);
            let registration =
                Registration::add_on(bus, dev, DeviceId::new(TEST_ID), transport.clone())?;
            *transport.notifier.lock() = Some(registration.notifier());
            Ok(registration)
        })
    }
}

static TRANSPORT_DRIVER: pci::Adapter<Transport> = pci::Adapter::new("virtio-test-transport");

/// A simulated function in PCI slot `slot` whose device offers `offered`,
/// bound by the test transport, with the test driver on a virtio bus of
/// its own.
fn setup(
    slot: u8,
    offered: u64,
    refuse: bool,
) -> (Arc<FakeTransport>, &'static Bus, &'static pci::Bus) {
    let transport = Arc::new(FakeTransport::new(offered, refuse));
    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.register(&TEST_DRIVER);
    TRANSPORTS
        .lock()
        .push((u16::from(slot), transport.clone(), bus));
    pci::fake::add(pci::fake::Description {
        bus: 0,
        device: slot,
        function: 0,
        vendor: 0x1af4,
        device_id: 0x10f0,
        class: 0xff0000,
        revision: 1,
        bars: [None; 6],
        msix: 0,
        msi: false,
        intx: false,
    });
    let pci_bus: &'static pci::Bus = Box::leak(Box::new(pci::Bus::new()));
    pci_bus.register(&TRANSPORT_DRIVER);
    pci_bus.populate();
    (transport, bus, pci_bus)
}

fn offered() -> u64 {
    bit(F_WANTED)
        | bit(F_UNWANTED)
        | bit(feature::VERSION_1)
        | bit(feature::ACCESS_PLATFORM)
        | bit(feature::RING_F_EVENT_IDX)
}

fn count(counter: &AtomicU32) -> u32 {
    counter.load(Ordering::Acquire)
}

#[test]
fn a_driver_negotiates_uses_a_queue_and_is_unbound() {
    let _lock = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let (probes, unbinds, changes) = (count(&PROBES), count(&UNBINDS), count(&CHANGES));
    let (transport, bus, pci_bus) = setup(0x10, offered(), false);
    assert_eq!(count(&PROBES), probes + 1, "the driver probed");

    // What both offer, and the transport features the ring takes.
    let negotiated = SEEN_FEATURES.load(Ordering::Acquire);
    assert_eq!(
        negotiated,
        bit(F_WANTED)
            | bit(feature::VERSION_1)
            | bit(feature::ACCESS_PLATFORM)
            | bit(feature::RING_F_EVENT_IDX)
    );
    assert_eq!(transport.accepted.load(Ordering::Acquire), negotiated);
    // The torn first read was read again.
    assert_eq!(SEEN_CONFIG.load(Ordering::Acquire), CONFIG_VALUE);
    assert_eq!(SEEN_BYTES.load(Ordering::Acquire), 0x5a00);
    // As Linux reads the generation: once before a multi-access read and
    // once after each pass (three for the torn 64-bit read, two for the
    // bytes), and not at all around a field of up to four bytes.
    assert_eq!(SEEN_GENERATION_READS.load(Ordering::Acquire), 5);
    assert_eq!(
        transport.get_status(),
        status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK | status::DRIVER_OK,
        "made ready after probe"
    );
    let devices = bus.devices();
    assert_eq!(devices.len(), 1);
    let name = devices[0].0.clone();
    assert!(name.to_str().unwrap().starts_with("virtio"));
    assert_eq!(devices[0].2, Some("virtio-test"));

    // Configuration changes reach the driver.
    let notifier = transport.notifier.lock().clone().unwrap();
    notifier.config_changed();
    assert_eq!(count(&CHANGES), changes + 1);

    let queue = transport.queues.lock()[0].clone();
    assert_eq!(queue.vring_size(), 8);
    assert_eq!(queue.name(), c"requests");
    let mut fake = FakeDevice::of(&queue);
    let (request, response) = {
        let dma = transport.dma.lock();
        let dma = dma.as_ref().unwrap();
        (
            dma.zeroed_slice::<u8>(16).unwrap(),
            dma.zeroed_slice::<u8>(16).unwrap(),
        )
    };
    let one = || Sg::new(&request, 0, 1).unwrap();

    // A request and a buffer for the answer; the device asked to hear
    // of the first chain.
    request.write_bytes(0, b"ping").unwrap();
    queue
        .add_sgs(
            &[Sg::new(&request, 0, 4).unwrap()],
            &[Sg::whole(&response).unwrap()],
            0xabc,
        )
        .unwrap();
    assert_eq!(queue.num_free(), 6);
    fake.set_avail_event(0);
    assert!(queue.kick());
    assert_eq!(transport.notified(), 1);
    assert_eq!(fake.serve(|read| read.iter().rev().copied().collect()), 1);
    assert_eq!(queue.interrupt(), IrqReturn::Handled);
    assert_eq!(count(&CALLBACKS), 1);
    assert_eq!(queue.get_buf(), Some((0xabc, 4)));
    let mut answer = [0; 4];
    response.read_bytes(0, &mut answer).unwrap();
    assert_eq!(&answer, b"gnip");
    assert_eq!(queue.num_free(), 8, "the chain is free again");
    assert_eq!(fake.used_event(), 1, "an interrupt for the next, please");
    assert_eq!(queue.interrupt(), IrqReturn::None, "nothing new");

    // A device that does not want to hear of the next chain is not told.
    queue.add_sgs(&[one()], &[], 1).unwrap();
    fake.set_avail_event(5);
    assert!(queue.kick());
    assert_eq!(transport.notified(), 1, "suppressed");
    fake.serve(|_| Vec::new());
    assert_eq!(queue.get_buf(), Some((1, 0)));

    // A full queue says so, and notifies the device of what it has.
    for token in 0..8 {
        queue.add_sgs(&[one()], &[], token).unwrap();
    }
    assert_eq!(queue.add_sgs(&[one()], &[], 9), Err(ENOSPC));
    assert_eq!(transport.notified(), 2);
    assert_eq!(fake.serve(|_| Vec::new()), 8);
    let tokens: Vec<usize> =
        core::iter::from_fn(|| queue.get_buf().map(|(token, _)| token)).collect();
    assert_eq!(tokens, (0..8).collect::<Vec<_>>());
    assert_eq!(queue.num_free(), 8);

    // With callbacks off the driver's event index points nowhere; on
    // again, at the next entry.
    assert!(queue.enable_cb(), "nothing came meanwhile");
    queue.disable_cb();
    assert_eq!(fake.used_event(), 0);
    assert!(queue.enable_cb());
    assert_eq!(fake.used_event(), 10);
    // Something used while they were off is reported.
    queue.disable_cb();
    queue.add_sgs(&[one()], &[], 10).unwrap();
    fake.serve(|_| Vec::new());
    assert!(!queue.enable_cb(), "a buffer came meanwhile");
    assert_eq!(queue.get_buf(), Some((10, 0)));

    // A chain the device never took is handed back.
    queue.add_sgs(&[one()], &[], 77).unwrap();
    assert_eq!(queue.detach_unused_buf(), Some(77));
    assert_eq!(queue.detach_unused_buf(), None);
    assert_eq!(queue.num_free(), 8);
    assert_eq!(fake.serve(|_| Vec::new()), 0, "it is no longer available");

    // A device that names a descriptor no chain starts at breaks the
    // queue.
    fake.use_chain(3, 0);
    assert_eq!(queue.get_buf(), None);
    assert!(queue.is_broken());
    assert_eq!(queue.add_sgs(&[one()], &[], 1), Err(EIO));

    // Unbinding: the driver's unbind, then the device is reset and the
    // queues go; it is acknowledged again for the next driver, and hears
    // no more of changes.
    let resets = transport.resets.load(Ordering::Acquire);
    assert!(bus.unbind(&name));
    assert_eq!(count(&UNBINDS), unbinds + 1);
    assert!(transport.resets.load(Ordering::Acquire) > resets);
    assert_eq!(transport.deleted.load(Ordering::Acquire), 1);
    assert_eq!(transport.get_status(), status::ACKNOWLEDGE);
    assert_eq!(
        STATUS_AT_DROP.load(Ordering::Acquire),
        0,
        "data dropped before the reset"
    );
    notifier.config_changed();
    assert_eq!(count(&CHANGES), changes + 1, "reported after unbinding");

    // Binding again starts over, with the change held back meanwhile.
    bus.reprobe();
    assert_eq!(count(&PROBES), probes + 2);
    assert_eq!(count(&CHANGES), changes + 2, "the held-back change");
    assert_eq!(
        transport.get_status(),
        status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK | status::DRIVER_OK
    );

    // The transport going takes its device along, unbinding it first.
    assert!(pci_bus.unbind(c"0000:00:10.0"));
    assert_eq!(count(&UNBINDS), unbinds + 2);
    assert_eq!(transport.deleted.load(Ordering::Acquire), 2);
    assert!(
        bus.devices().is_empty(),
        "the device outlived its transport"
    );
}

#[test]
fn devices_bypassing_the_iommu_or_refusing_features_get_no_driver() {
    let _lock = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let probes = count(&PROBES);
    for (slot, offered, refuse) in [
        // No VIRTIO_F_ACCESS_PLATFORM: the device would bypass the IOMMU.
        (0x11, offered() & !bit(feature::ACCESS_PLATFORM), false),
        // No VIRTIO_F_VERSION_1: a legacy device.
        (0x12, offered() & !bit(feature::VERSION_1), false),
        // The device does not take the features.
        (0x13, offered(), true),
    ] {
        let (transport, bus, _) = setup(slot, offered, refuse);
        let devices = bus.devices();
        assert_eq!(devices.len(), 1, "slot {slot:#x}");
        assert_eq!(devices[0].2, None, "slot {slot:#x} got a driver");
        assert_eq!(
            transport.get_status(),
            status::ACKNOWLEDGE | status::FAILED,
            "slot {slot:#x}"
        );
        assert!(transport.queues.lock().is_empty());
    }
    assert_eq!(count(&PROBES), probes, "a driver probed");
}

#[test]
fn buffers_must_lie_inside_their_allocation() {
    let _lock = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let (transport, _, _) = setup(0x14, offered(), false);
    let dma = transport.dma.lock();
    let memory = dma.as_ref().unwrap().zeroed_slice::<u8>(32).unwrap();
    assert!(Sg::new(&memory, 0, 32).is_ok());
    assert!(Sg::new(&memory, 31, 1).is_ok());
    assert_eq!(Sg::new(&memory, 16, 17).err(), Some(EINVAL));
    assert_eq!(Sg::new(&memory, 0, 0).err(), Some(EINVAL));
    assert_eq!(Sg::new(&memory, usize::MAX, 2).err(), Some(EINVAL));
    assert_eq!(Sg::whole(&memory).map(|sg| sg.len()), Ok(32));
}

#[test]
fn the_ring_is_laid_out_and_signals_as_linux_s() {
    // Linux's vring_size(256, 64) and the used ring's place in it.
    assert_eq!(ring::layout_of(256, 64), (4096, 4672, 6726));
    assert_eq!(ring::layout_of(8, 4096), (128, 4096, 4096 + 6 + 64));
    // vring_need_event: an event index among the new entries is due, one
    // ahead of them is not.
    assert!(ring::need_event_for_test(4, 5, 4));
    assert!(!ring::need_event_for_test(5, 5, 4));
    assert!(
        ring::need_event_for_test(0xffff, 1, 0xfffe),
        "across the wrap"
    );
    let mut features = u64::MAX;
    ring::vring_transport_features(&mut features);
    let transport: u64 = (feature::TRANSPORT_F_START..feature::TRANSPORT_F_END)
        .map(bit)
        .sum();
    assert_eq!(
        features & transport,
        bit(feature::RING_F_EVENT_IDX)
            | bit(feature::RING_F_INDIRECT_DESC)
            | bit(feature::RING_PACKED)
            | bit(feature::VERSION_1)
            | bit(feature::ACCESS_PLATFORM)
    );
    assert_eq!(features & !transport, !transport, "device features stay");
}

#[test]
fn shutdown_breaks_the_queues_and_resets_the_device() {
    let _lock = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let (transport, bus, _) = setup(0x15, offered(), false);
    let resets = transport.resets.load(Ordering::Acquire);
    let queues: Vec<Virtqueue> = transport.queues.lock().clone();
    assert_eq!(queues.len(), 1);
    assert!(!queues[0].is_broken());
    bus.shutdown();
    // virtio_device_shutdown: broken first, so nothing kicks the device
    // after its reset; the driver stays bound.
    assert!(queues[0].is_broken());
    assert_eq!(transport.resets.load(Ordering::Acquire), resets + 1);
    assert_eq!(transport.get_status(), 0);
    assert!(bus.devices()[0].2.is_some());
}

#[test]
fn indirect_descriptors_and_the_packed_ring_are_taken() {
    let _lock = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let offered = offered()
        | bit(feature::RING_F_INDIRECT_DESC)
        | bit(feature::RING_PACKED)
        | bit(feature::IN_ORDER)
        | bit(feature::NOTIFICATION_DATA);
    let (transport, _, _) = setup(0x16, offered, false);
    // The ring takes the first two; in-order use and notification data
    // it does not do.
    assert_eq!(
        transport.accepted.load(Ordering::Acquire),
        bit(F_WANTED)
            | bit(feature::VERSION_1)
            | bit(feature::ACCESS_PLATFORM)
            | bit(feature::RING_F_EVENT_IDX)
            | bit(feature::RING_F_INDIRECT_DESC)
            | bit(feature::RING_PACKED)
    );
    assert!(transport.queues.lock()[0].is_packed());
}

#[test]
fn a_packed_queue_is_reset_and_starts_over() {
    let _lock = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    let (transport, _, _) = setup(
        0x17,
        offered() | bit(feature::RING_PACKED) | bit(feature::RING_RESET),
        false,
    );
    let (dev, vq) = BOUND.lock().take().expect("the driver bound");
    assert!(vq.is_packed());
    let buffer = dev.dma().zeroed_slice::<u8>(64).unwrap();
    let sg = |offset| Sg::new(&buffer, offset, 8).unwrap();
    // Chains in descriptors 0 to 3, the device never told.
    vq.add_sgs(&[sg(0)], &[], 1).unwrap();
    vq.add_sgs(&[sg(8), sg(16)], &[sg(24)], 2).unwrap();
    let flags = |i: u64| read16(vq.desc_addr() + 16 * i + 14);
    assert_ne!(flags(3), 0);
    let mut recycled = Vec::new();
    dev.virtqueue_reset(&vq, |token| recycled.push(token))
        .unwrap();
    recycled.sort();
    assert_eq!(recycled, [1, 2]);
    assert_eq!(transport.queue_resets.load(Ordering::Acquire), 1);
    assert_eq!(vq.num_free(), vq.vring_size());
    // Every descriptor is the device's to ignore again.
    assert!((0..8).all(|i| flags(i) == 0));
    // The next chain goes in descriptor 0, available in the first lap.
    vq.add_sgs(&[sg(0)], &[], 3).unwrap();
    assert_eq!(flags(0), 1 << 7, "available, not used");

    // Without the feature negotiated nothing is done.
    let (plain, _, _) = setup(0x18, offered() | bit(feature::RING_PACKED), false);
    let (dev, vq) = BOUND.lock().take().expect("the driver bound");
    assert_eq!(dev.virtqueue_reset(&vq, |_| {}), Err(ENOENT));
    assert_eq!(plain.queue_resets.load(Ordering::Acquire), 0);
}
