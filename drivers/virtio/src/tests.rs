// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of the virtio PCI transport, on simulated functions laid out
//! as QEMU lays out its virtio devices: the structures in BAR 4, found
//! through vendor capabilities. The register model plays the device: it
//! walks the rings through the IOMMU's view of DMA memory when it is
//! notified and interrupts through MSI-X or the legacy pin.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, Once};

use kernel::device::Core;
use kernel::dma::Coherent;
use kernel::dma::fake::{device_read, device_write};
use kernel::error::Error;
use kernel::init::PinInit;
use kernel::io::fake::Region;
use kernel::irq;
use kernel::pci;
use kernel::sync::SpinLock;
use kernel::sync::aref::ARef;
use kernel::virtio::{
    self, Device, DeviceId, Driver, Sg, Virtqueue, VirtqueueInfo, feature, status,
};

/// The simulated functions and the virtio bus are global: one test at a
/// time.
static SERIAL: Mutex<()> = Mutex::new(());

/// The device type of the test driver (unassigned in the spec): PCI
/// device 0x107f, the last virtio has.
const TEST_TYPE: u32 = 0x3f;
const NO_VECTOR: u16 = 0xffff;

/// Where the structures are in BAR 4, as QEMU puts them.
const COMMON: usize = 0x0000;
const ISR: usize = 0x1000;
const DEVICE: usize = 0x2000;
const NOTIFY: usize = 0x3000;
const NOTIFY_MULTIPLIER: u32 = 4;
const BAR_LEN: usize = 0x4000;
/// The device configuration's first 8 bytes.
const DEVICE_VALUE: u64 = 0x0123_4567_89ab_cdef;

fn bit(fbit: u32) -> u64 {
    1 << fbit
}

#[derive(Clone, Copy, Default)]
struct Queue {
    max: u16,
    size: u16,
    vector: u16,
    enable: u16,
    desc: u64,
    avail: u64,
    used: u64,
    last_avail: u16,
}

#[derive(Default)]
struct State {
    status: u8,
    dfselect: u32,
    gfselect: u32,
    driver_features: u64,
    /// The feature words the driver read (bit per word) and wrote.
    words_read: u32,
    words_written: u32,
    msix_config: u16,
    generation: u8,
    select: u16,
    queues: Vec<Queue>,
    isr: u8,
    resets: u32,
    /// Queues reset one by one, by index.
    queue_resets: Vec<u16>,
    /// Notifications before the driver said it was ready.
    early: u32,
    /// Bytes the device wrote into buffers, a running count it fills
    /// them with.
    produced: u8,
}

/// A simulated virtio PCI function.
struct Fake {
    function: Arc<pci::fake::Function>,
    region: Arc<Region>,
    requester: u16,
    msix: usize,
    offered: u64,
    state: SpinLock<State>,
}

/// How a test lays out a function.
struct Layout {
    slot: u8,
    device_id: u16,
    msix: usize,
    intx: bool,
    queues: &'static [u16],
    /// Write the vendor capabilities (no capabilities: a legacy device).
    capabilities: bool,
    notify_multiplier: u32,
    /// The common configuration's length in its capability.
    common_len: u32,
}

impl Layout {
    fn new(slot: u8) -> Layout {
        Layout {
            slot,
            device_id: 0x1040 + TEST_TYPE as u16,
            msix: 3,
            intx: true,
            queues: &[8, 4],
            capabilities: true,
            notify_multiplier: NOTIFY_MULTIPLIER,
            common_len: 0x1000,
        }
    }
}

impl Fake {
    fn add(layout: Layout) -> Arc<Fake> {
        let base = 0xe000_0000 + (usize::from(layout.slot) << 16);
        let function = pci::fake::add(pci::fake::Description {
            bus: 0,
            device: layout.slot,
            function: 0,
            vendor: 0x1af4,
            device_id: layout.device_id,
            class: 0xff0000,
            revision: 1,
            bars: [
                None,
                None,
                None,
                None,
                Some((base as u64, BAR_LEN as u64)),
                None,
            ],
            msix: layout.msix,
            msi: false,
            intx: layout.intx,
        });
        // The subsystem identifiers a modern device has.
        function.set_config(0x2c, 2, 0x1af4);
        function.set_config(0x2e, 2, 0x1100);
        if layout.capabilities {
            // Capabilities, as QEMU's: common, ISR, device, notify.
            function.set_config(0x06, 2, 0x10);
            function.set_config(0x34, 1, 0x40);
            let caps: [(usize, u32, usize, u32); 4] = [
                (0x40, 1, COMMON, layout.common_len),
                (0x50, 3, ISR, 0x1000),
                (0x60, 4, DEVICE, 0x1000),
                (0x70, 2, NOTIFY, 0x1000),
            ];
            for (index, (at, kind, offset, length)) in caps.into_iter().enumerate() {
                let next = caps.get(index + 1).map_or(0, |next| next.0);
                let len = if kind == 2 { 20 } else { 16 };
                function.set_config(at, 1, 0x09);
                function.set_config(at + 1, 1, next as u32);
                function.set_config(at + 2, 1, len);
                function.set_config(at + 3, 1, kind);
                function.set_config(at + 4, 1, 4);
                function.set_config(at + 8, 4, offset as u32);
                function.set_config(at + 12, 4, length);
            }
            function.set_config(0x70 + 16, 4, layout.notify_multiplier);
        }
        let region = kernel::io::fake::add(base, BAR_LEN);
        region.set(DEVICE, 8, DEVICE_VALUE);
        let queues = layout
            .queues
            .iter()
            .map(|&max| Queue {
                max,
                size: max,
                vector: NO_VECTOR,
                ..Queue::default()
            })
            .collect();
        let fake = Arc::new(Fake {
            function,
            region: region.clone(),
            requester: u16::from(layout.slot) << 3,
            msix: layout.msix,
            offered: bit(0)
                | bit(1)
                | bit(feature::VERSION_1)
                | bit(feature::ACCESS_PLATFORM)
                | bit(feature::RING_F_EVENT_IDX)
                | bit(feature::RING_F_INDIRECT_DESC)
                | bit(feature::RING_RESET),
            state: SpinLock::__new(State {
                msix_config: NO_VECTOR,
                queues,
                ..State::default()
            }),
        });
        let model = fake.clone();
        region.set_model(Box::new(move |_, offset, width, write| {
            model.access(offset, width, write)
        }));
        fake
    }

    fn name(&self) -> alloc::string::String {
        alloc::format!("0000:00:{:02x}.0", self.requester >> 3)
    }

    /// The number of the interrupt of MSI-X entry `vector`, or of the pin
    /// for entry 0.
    fn irq(&self, vector: u16) -> u32 {
        0x1_0000 + u32::from(self.requester) * 0x800 + u32::from(vector)
    }

    /// Interrupt with `vector`, or the pin if the function has no MSI-X.
    fn interrupt(&self, vector: u16) -> bool {
        if self.msix == 0 {
            irq::fake::raise(self.irq(0))
        } else {
            vector != NO_VECTOR && irq::fake::raise(self.irq(vector))
        }
    }

    fn valid(&self, vector: u16) -> u16 {
        if usize::from(vector) < self.msix {
            vector
        } else {
            NO_VECTOR
        }
    }

    fn access(&self, offset: usize, width: usize, write: Option<u64>) -> Option<u64> {
        match offset {
            COMMON..ISR => Some(self.common(offset - COMMON, width, write)),
            ISR => {
                // Reading the status clears it.
                let mut state = self.state.lock();
                Some(u64::from(core::mem::take(&mut state.isr)))
            }
            NOTIFY.. => {
                if let Some(value) = write {
                    assert_eq!(width, 2);
                    assert_eq!((offset - NOTIFY) % NOTIFY_MULTIPLIER as usize, 0);
                    self.notified(value as u16);
                }
                Some(0)
            }
            // The device configuration: the bytes as they are.
            _ => None,
        }
    }

    fn common(&self, offset: usize, width: usize, write: Option<u64>) -> u64 {
        let mut state = self.state.lock();
        let select = usize::from(state.select);
        let value = write.unwrap_or(0);
        let half = |features: u64, select: u32| match select {
            0 => features & 0xffff_ffff,
            1 => features >> 32,
            _ => 0,
        };
        match (offset, width, write) {
            (0x00, 4, Some(_)) => state.dfselect = value as u32,
            (0x04, 4, None) => {
                state.words_read |= 1 << state.dfselect.min(31);
                return half(self.offered, state.dfselect);
            }
            (0x08, 4, Some(_)) => state.gfselect = value as u32,
            (0x0c, 4, Some(_)) => {
                state.words_written |= 1 << state.gfselect.min(31);
                if state.gfselect < 2 {
                    let shift = 32 * state.gfselect;
                    state.driver_features = state.driver_features & !(0xffff_ffff << shift)
                        | (value & 0xffff_ffff) << shift;
                } else {
                    // The device offers nothing up there.
                    assert_eq!(value, 0, "feature word {}", state.gfselect);
                }
            }
            (0x0c, 4, None) => return half(state.driver_features, state.gfselect),
            (0x10, 2, Some(_)) => state.msix_config = self.valid(value as u16),
            (0x10, 2, None) => return u64::from(state.msix_config),
            (0x12, 2, None) => return state.queues.len() as u64,
            (0x14, 1, Some(0)) => {
                // A reset: everything as it came.
                *state = State {
                    resets: state.resets + 1,
                    msix_config: NO_VECTOR,
                    queues: state
                        .queues
                        .iter()
                        .map(|queue| Queue {
                            max: queue.max,
                            size: queue.max,
                            vector: NO_VECTOR,
                            ..Queue::default()
                        })
                        .collect(),
                    early: state.early,
                    produced: state.produced,
                    ..State::default()
                };
            }
            (0x14, 1, Some(_)) => state.status = value as u8,
            (0x14, 1, None) => return u64::from(state.status),
            (0x15, 1, None) => return u64::from(state.generation),
            (0x16, 2, Some(_)) => state.select = value as u16,
            (0x16, 2, None) => return u64::from(state.select),
            (0x18..=0x37, _, _) if select >= state.queues.len() => return 0,
            (0x18, 2, None) => return u64::from(state.queues[select].size),
            (0x18, 2, Some(_)) => state.queues[select].size = value as u16,
            (0x1a, 2, Some(_)) => {
                let vector = self.valid(value as u16);
                state.queues[select].vector = vector;
            }
            (0x1a, 2, None) => return u64::from(state.queues[select].vector),
            (0x1c, 2, Some(_)) => state.queues[select].enable = value as u16,
            (0x1c, 2, None) => return u64::from(state.queues[select].enable),
            (0x1e, 2, None) => return select as u64,
            (0x3a, 2, _) if select >= state.queues.len() => return 0,
            (0x3a, 2, Some(1)) => {
                // As QEMU's: the queue is off and as it came, at once.
                let max = state.queues[select].max;
                state.queues[select] = Queue {
                    max,
                    size: max,
                    vector: NO_VECTOR,
                    ..Queue::default()
                };
                state.queue_resets.push(select as u16);
            }
            (0x3a, 2, None) => return 0,
            (0x20..=0x37, 4, Some(_)) => {
                let queue = &mut state.queues[select];
                let field = match (offset - 0x20) / 8 {
                    0 => &mut queue.desc,
                    1 => &mut queue.avail,
                    _ => &mut queue.used,
                };
                let shift = 32 * ((offset - 0x20) % 8 / 4);
                *field = *field & !(0xffff_ffff << shift) | value << shift;
            }
            _ => panic!("common configuration access {offset:#x}/{width} {write:?}"),
        }
        0
    }

    /// The device was told of new buffers in queue `index`: use them all,
    /// filling what it may write with a running count, and interrupt.
    fn notified(&self, index: u16) {
        let vector = {
            let mut state = self.state.lock();
            if state.status & status::DRIVER_OK == 0 {
                state.early += 1;
            }
            let queue = state.queues[usize::from(index)];
            assert_ne!(queue.enable, 0, "notified of a queue that is off");
            let mut last_avail = queue.last_avail;
            let num = u64::from(queue.size);
            let avail_idx = read16(queue.avail + 2);
            while last_avail != avail_idx {
                let head = read16(queue.avail + 4 + 2 * (u64::from(last_avail) % num));
                let mut i = head;
                let mut written = 0u32;
                loop {
                    let at = queue.desc + 16 * u64::from(i);
                    let addr = u64::from(read32(at)) | u64::from(read32(at + 4)) << 32;
                    let (len, flags) = (read32(at + 8), read16(at + 12));
                    if flags & 2 != 0 {
                        let fill: Vec<u8> = (0..len)
                            .map(|_| {
                                state.produced = state.produced.wrapping_add(1);
                                state.produced
                            })
                            .collect();
                        assert!(device_write(addr, &fill), "the IOMMU refuses the buffer");
                        written += len;
                    }
                    if flags & 1 == 0 {
                        break;
                    }
                    i = read16(at + 14);
                }
                let used_idx = read16(queue.used + 2);
                let slot = queue.used + 4 + 8 * (u64::from(used_idx) % num);
                write32(slot, u32::from(head));
                write32(slot + 4, written);
                write16(queue.used + 2, used_idx.wrapping_add(1));
                last_avail = last_avail.wrapping_add(1);
            }
            state.queues[usize::from(index)].last_avail = last_avail;
            // As QEMU does with event indexes: notify me of what comes
            // next.
            if state.driver_features & bit(feature::RING_F_EVENT_IDX) != 0 {
                write16(queue.used + 4 + 8 * num, last_avail);
            }
            state.isr |= 1;
            queue.vector
        };
        self.interrupt(vector);
    }

    /// The device changes its configuration and says so.
    fn change_config(&self) -> bool {
        let vector = {
            let mut state = self.state.lock();
            state.generation = state.generation.wrapping_add(1);
            state.isr |= 2;
            state.msix_config
        };
        self.interrupt(vector)
    }

    fn state<R>(&self, f: impl FnOnce(&State) -> R) -> R {
        f(&self.state.lock())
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

fn write16(address: u64, value: u16) {
    assert!(device_write(address, &value.to_le_bytes()));
}

fn write32(address: u64, value: u32) {
    assert!(device_write(address, &value.to_le_bytes()));
}

/// What the test driver saw and holds.
static PROBES: AtomicU32 = AtomicU32::new(0);
static CALLBACKS: AtomicU32 = AtomicU32::new(0);
static CHANGES: AtomicU32 = AtomicU32::new(0);
static SEEN: SpinLock<Option<(u64, u64, DeviceId)>> = SpinLock::__new(None);
/// The test driver's queues (one with a callback, one without) and a buffer.
type Held = (Virtqueue, Virtqueue, Coherent<[u8]>);
static HELD: SpinLock<Option<Held>> = SpinLock::__new(None);
/// The device the test driver is bound to.
static BOUND: SpinLock<Option<ARef<Device>>> = SpinLock::__new(None);

struct TestDriver;

kernel::virtio_device_table!(
    TEST_TABLE,
    <TestDriver as Driver>::IdInfo,
    [(DeviceId::new(TEST_TYPE), ())]
);

impl Driver for TestDriver {
    type IdInfo = ();
    type Data<'bound> = ();
    const ID_TABLE: virtio::IdTable<()> = &TEST_TABLE;
    const FEATURES: &'static [u32] = &[0];

    fn probe<'bound>(
        dev: &'bound Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<(), Error> + 'bound {
        kernel::init::pin_init_from_fn(move || {
            *SEEN.lock() = Some((dev.features(), dev.cread64(0), dev.id()));
            let callback: virtio::Callback = Arc::new(|_: &Virtqueue| {
                CALLBACKS.fetch_add(1, Ordering::AcqRel);
            });
            let mut vqs = dev
                .find_vqs(&[
                    VirtqueueInfo {
                        name: Some(c"requests"),
                        callback: Some(callback),
                    },
                    VirtqueueInfo {
                        name: None,
                        callback: None,
                    },
                    VirtqueueInfo {
                        name: Some(c"quiet"),
                        callback: None,
                    },
                ])?
                .into_iter();
            let requests = vqs.next().flatten().unwrap();
            assert!(vqs.next().unwrap().is_none(), "a queue without a name");
            let quiet = vqs.next().flatten().unwrap();
            let buffer = dev.dma().zeroed_slice::<u8>(64)?;
            *HELD.lock() = Some((requests, quiet, buffer));
            *BOUND.lock() = Some(ARef::from(dev));
            PROBES.fetch_add(1, Ordering::AcqRel);
            Ok(())
        })
    }

    fn unbind(_dev: &Device<Core<'_>>, _this: core::pin::Pin<&()>) {
        HELD.lock().take();
        BOUND.lock().take();
    }

    fn config_changed(_dev: &Device) {
        CHANGES.fetch_add(1, Ordering::AcqRel);
    }
}

static TEST_DRIVER: virtio::Adapter<TestDriver> = virtio::Adapter::new("virtio-pci-test");

/// Start the transport and the test driver, once.
fn start() -> std::sync::MutexGuard<'static, ()> {
    static START: Once = Once::new();
    let guard = SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    START.call_once(|| {
        kernel::module::init(crate::MODULES);
        virtio::BUS.register(&TEST_DRIVER);
    });
    guard
}

/// Bind the simulated function laid out as `layout`.
fn bind(layout: Layout) -> Arc<Fake> {
    let fake = Fake::add(layout);
    pci::BUS.populate();
    fake
}

/// Unbind the function for good.
fn retire(fake: &Fake) {
    let name = kernel::str::CString::try_from_str(&fake.name()).unwrap();
    pci::BUS.unbind(&name);
    assert!(pci::BUS.set_driver_override(&name, Some("retired")));
}

fn driver_of(fake: &Fake) -> Option<&'static str> {
    pci::BUS
        .devices()
        .into_iter()
        .find(|(name, _, _)| name.to_str() == Ok(&fake.name()))
        .and_then(|(_, _, driver)| driver)
}

/// The virtio devices bound to the test driver.
fn bound_virtio() -> usize {
    virtio::BUS
        .devices()
        .iter()
        .filter(|(_, _, driver)| *driver == Some("virtio-pci-test"))
        .count()
}

/// Put a 16-byte buffer for the device on `queue` and kick it.
fn request(queue: &Virtqueue, buffer: &Coherent<[u8]>, token: usize) {
    queue
        .add_sgs(&[], &[Sg::new(buffer, 0, 16).unwrap()], token)
        .unwrap();
    assert!(queue.kick());
}

/// Run `f` on what the bound test driver holds: its two queues and a
/// buffer.
fn held<R>(f: impl FnOnce(&Virtqueue, &Virtqueue, &Coherent<[u8]>) -> R) -> R {
    let held = HELD.lock();
    let (requests, quiet, buffer) = held.as_ref().expect("the driver holds its queues");
    f(requests, quiet, buffer)
}

#[test]
fn a_device_with_a_vector_per_queue() {
    let _serial = start();
    let (probes, callbacks, changes) = (
        PROBES.load(Ordering::Acquire),
        CALLBACKS.load(Ordering::Acquire),
        CHANGES.load(Ordering::Acquire),
    );
    let fake = bind(Layout::new(0x08));
    assert_eq!(driver_of(&fake), Some("virtio-pci"));
    assert_eq!(
        PROBES.load(Ordering::Acquire),
        probes + 1,
        "the virtio driver probed"
    );
    let (features, value, id) = SEEN.lock().take().unwrap();
    assert_eq!(id.device(), TEST_TYPE);
    assert_eq!(id.vendor(), 0x1af4);
    assert_eq!(value, DEVICE_VALUE, "the device configuration");
    let accepted = bit(0)
        | bit(feature::VERSION_1)
        | bit(feature::ACCESS_PLATFORM)
        | bit(feature::RING_F_INDIRECT_DESC)
        | bit(feature::RING_F_EVENT_IDX)
        | bit(feature::RING_RESET);
    assert_eq!(features, accepted);
    fake.state(|state| {
        assert_eq!(state.driver_features, accepted);
        // All of Linux's 128 feature bits, as four words.
        assert_eq!((state.words_read, state.words_written), (0b1111, 0b1111));
        assert_eq!(
            state.status,
            status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK | status::DRIVER_OK
        );
        assert_eq!(state.msix_config, 0);
        let (requests, quiet) = (state.queues[0], state.queues[1]);
        assert_eq!((requests.vector, requests.enable, requests.size), (1, 1, 8));
        assert_eq!((quiet.vector, quiet.enable, quiet.size), (NO_VECTOR, 1, 4));
        assert_ne!(requests.desc, 0);
        assert!(requests.avail > requests.desc && requests.used > requests.avail);
    });

    // A buffer goes to the device, which fills it and interrupts on the
    // queue's own vector.
    held(|requests, _, buffer| {
        request(requests, buffer, 7);
        assert_eq!(CALLBACKS.load(Ordering::Acquire), callbacks + 1);
        assert_eq!(requests.get_buf(), Some((7, 16)));
        let mut bytes = [0; 4];
        buffer.read_bytes(0, &mut bytes).unwrap();
        assert_eq!(bytes, [1, 2, 3, 4]);
    });
    // The other entries go nowhere else.
    assert_eq!(fake.state(|state| state.early), 0);

    // A configuration change comes on vector 0.
    assert!(fake.change_config());
    assert_eq!(CHANGES.load(Ordering::Acquire), changes + 1);

    // Unbinding resets the device, takes its vectors back and lets the
    // interrupts go.
    let resets = fake.state(|state| state.resets);
    retire(&fake);
    assert!(HELD.lock().is_none(), "the driver was not unbound");
    assert_eq!(bound_virtio(), 0);
    fake.state(|state| {
        assert!(state.resets > resets);
        assert_eq!(state.msix_config, NO_VECTOR);
        assert!(state.queues.iter().all(|queue| queue.vector == NO_VECTOR));
    });
    assert!(
        !irq::fake::raise(fake.irq(0)),
        "the configuration vector outlived the driver"
    );
    assert!(
        !irq::fake::raise(fake.irq(1)),
        "a queue's vector outlived the driver"
    );
    assert!(!fake.region.is_claimed(), "the BAR outlived the driver");
    assert!(!*fake.function.master.lock(), "still masters the bus");
}

#[test]
fn queues_share_a_vector_when_there_are_too_few() {
    let _serial = start();
    let callbacks = CALLBACKS.load(Ordering::Acquire);
    let mut layout = Layout::new(0x09);
    layout.msix = 2;
    let fake = bind(layout);
    assert_eq!(bound_virtio(), 1);
    fake.state(|state| {
        assert_eq!(state.msix_config, 0);
        assert_eq!(state.queues[0].vector, 1);
    });
    held(|requests, _, buffer| {
        request(requests, buffer, 1);
        assert_eq!(CALLBACKS.load(Ordering::Acquire), callbacks + 1);
        assert_eq!(requests.get_buf(), Some((1, 16)));
    });
    retire(&fake);
}

#[test]
fn without_msix_the_pin_serves_queues_and_changes() {
    let _serial = start();
    let (callbacks, changes) = (
        CALLBACKS.load(Ordering::Acquire),
        CHANGES.load(Ordering::Acquire),
    );
    let mut layout = Layout::new(0x0a);
    layout.msix = 0;
    let fake = bind(layout);
    assert_eq!(bound_virtio(), 1);
    fake.state(|state| {
        assert_eq!(state.msix_config, NO_VECTOR);
        assert_eq!(state.queues[0].vector, NO_VECTOR);
    });
    held(|requests, _, buffer| {
        request(requests, buffer, 3);
        assert_eq!(CALLBACKS.load(Ordering::Acquire), callbacks + 1);
        assert_eq!(
            fake.state(|state| state.isr),
            0,
            "the handler read the status"
        );
        assert_eq!(requests.get_buf(), Some((3, 16)));
    });
    // The status says whether the interrupt was this device's.
    assert!(irq::fake::raise(fake.irq(0)));
    assert_eq!(CALLBACKS.load(Ordering::Acquire), callbacks + 1);
    assert!(fake.change_config());
    assert_eq!(CHANGES.load(Ordering::Acquire), changes + 1);
    assert_eq!(
        CALLBACKS.load(Ordering::Acquire),
        callbacks + 1,
        "no buffers were used"
    );
    // A queue without a callback is used all the same.
    held(|_, quiet, buffer| {
        request(quiet, buffer, 4);
        assert_eq!(quiet.get_buf(), Some((4, 16)));
    });
    assert_eq!(CALLBACKS.load(Ordering::Acquire), callbacks + 1);
    retire(&fake);
    assert!(
        !irq::fake::raise(fake.irq(0)),
        "the pin's handler outlived the driver"
    );
}

#[test]
fn legacy_and_foreign_functions_are_left_alone() {
    let _serial = start();
    let mut legacy = Layout::new(0x0b);
    legacy.capabilities = false;
    legacy.device_id = 0x1004;
    let legacy = bind(legacy);
    assert_eq!(driver_of(&legacy), None, "a legacy device");
    let mut foreign = Layout::new(0x0c);
    foreign.device_id = 0x1100;
    let foreign = bind(foreign);
    assert_eq!(driver_of(&foreign), None, "not a virtio device");
    assert_eq!(bound_virtio(), 0);
    retire(&legacy);
    retire(&foreign);
}

#[test]
fn a_doorbell_outside_the_notification_structure_fails_the_driver() {
    let _serial = start();
    let probes = PROBES.load(Ordering::Acquire);
    let mut layout = Layout::new(0x0d);
    // Queue 1's doorbell would be at 0x1000, past the structure's end.
    layout.notify_multiplier = 0x1000;
    let fake = bind(layout);
    assert_eq!(driver_of(&fake), Some("virtio-pci"), "the transport binds");
    assert_eq!(PROBES.load(Ordering::Acquire), probes, "the driver did not");
    assert_eq!(bound_virtio(), 0);
    fake.state(|state| {
        assert_eq!(state.status, status::ACKNOWLEDGE | status::FAILED);
        assert_eq!(state.msix_config, NO_VECTOR);
        assert!(state.queues.iter().all(|queue| queue.vector == NO_VECTOR));
    });
    retire(&fake);
}

#[test]
fn a_looping_capability_list_ends_the_walk() {
    let _serial = start();
    let fake = Fake::add(Layout::new(0x0e));
    // The device structure's capability points back at the first: the
    // notification structure cannot be reached.
    fake.function.set_config(0x60 + 1, 1, 0x40);
    pci::BUS.populate();
    assert_eq!(driver_of(&fake), None);
    retire(&fake);
}

#[test]
fn a_queue_is_reset_alone_and_works_again() {
    let _serial = start();
    let callbacks = CALLBACKS.load(Ordering::Acquire);
    let fake = bind(Layout::new(0x11));
    assert_eq!(bound_virtio(), 1);
    let dev = BOUND.lock().clone().expect("the driver holds its device");
    held(|requests, quiet, buffer| {
        // The ring moves on, so that starting over shows.
        for token in 1..3 {
            request(requests, buffer, token);
            assert_eq!(requests.get_buf(), Some((token, 16)));
        }
        // One buffer the device never sees: not kicked.
        requests
            .add_sgs(&[], &[Sg::new(buffer, 0, 16).unwrap()], 3)
            .unwrap();
        let mut recycled = Vec::new();
        dev.virtqueue_reset(requests, |token| recycled.push(token))
            .unwrap();
        assert_eq!(recycled, [3], "the driver gets its buffer back");
        assert_eq!(requests.num_free(), requests.vring_size());
        fake.state(|state| {
            assert_eq!(state.queue_resets, [0], "queue 0 alone");
            assert_eq!(state.resets, 1, "the device is not reset");
            let queue = state.queues[0];
            assert_eq!((queue.vector, queue.enable, queue.size), (1, 1, 8));
            assert_eq!(queue.desc, requests.desc_addr());
        });
        // The queue starts over, the device with it, and interrupts on
        // its vector again.
        for token in 10..13 {
            request(requests, buffer, token);
            assert_eq!(requests.get_buf(), Some((token, 16)));
            assert_eq!(requests.get_buf(), None, "the device used only that");
            assert!(!requests.is_broken());
        }
        assert_eq!(CALLBACKS.load(Ordering::Acquire), callbacks + 5);
        // A queue without a callback, and so without a vector.
        dev.virtqueue_reset(quiet, |_| {}).unwrap();
        fake.state(|state| {
            assert_eq!(state.queue_resets, [0, 1]);
            assert_eq!(
                (state.queues[1].vector, state.queues[1].enable),
                (NO_VECTOR, 1)
            );
        });
    });
    drop(dev);
    retire(&fake);
    let (requests, _, _) = {
        // The queues outlive the binding in a careless driver: resetting
        // one then is refused, not done.
        let fake = bind(Layout::new(0x12));
        let held = HELD.lock().take().unwrap();
        let dev = BOUND.lock().clone().unwrap();
        retire(&fake);
        assert!(dev.virtqueue_reset(&held.0, |_| {}).is_err());
        assert!(fake.state(|state| state.queue_resets.is_empty()));
        held
    };
    drop(requests);
}

#[test]
fn queue_reset_needs_its_register() {
    let _serial = start();
    let probes = PROBES.load(Ordering::Acquire);
    let mut layout = Layout::new(0x13);
    // Up to `queue_notify_data`, without `queue_reset`.
    layout.common_len = 0x3a;
    let fake = bind(layout);
    assert_eq!(
        PROBES.load(Ordering::Acquire),
        probes,
        "the driver did not bind"
    );
    assert_eq!(bound_virtio(), 0);
    fake.state(|state| assert_eq!(state.driver_features, 0, "no features were written"));
    retire(&fake);
}
