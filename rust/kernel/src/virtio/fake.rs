// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Simulated virtio devices, for host tests of virtio drivers.
//!
//! [`add`] puts a device on [`BUS`](super::BUS) behind a simulated PCI
//! function, so that the driver for its type binds as it would on a
//! machine. The device serves each queue when the driver notifies it:
//! every chain made available goes to the test's [`Serve`] function with
//! what the chain gives the device to read, and what that returns is
//! written into the chain's writable buffers, through the IOMMU's view of
//! DMA memory. The device then interrupts, at once, so requests complete
//! before the driver's notification returns. A device with nothing to
//! give yet (a network card's receive queue) leaves the chain for later;
//! the test makes it look again with [`Fake::serve`], as if something had
//! arrived, and changes its configuration with [`Fake::write_config`]. It
//! offers neither event indices nor indirect descriptors.

use core::sync::atomic::{AtomicU8, AtomicU32, Ordering};

use rust_alloc::boxed::Box;
use rust_alloc::sync::Arc;
use rust_alloc::vec::Vec;

use super::ring::{self, Virtqueue};
use super::{ConfigOps, DeviceId, Registration, VirtqueueInfo, feature};
use crate::device::Core;
use crate::dma::DmaDevice;
use crate::dma::fake::{device_read, device_write};
use crate::error::{ENODEV, Error, Result};
use crate::init::PinInit;
use crate::pci;
use crate::str::CStr;
use crate::sync::SpinLock;

/// What the device does with one chain: given the queue's index, the
/// bytes the chain lets it read and how many it lets it write, the bytes
/// to write into its writable buffers; `None` leaves the chain, and the
/// rest of the queue, for later.
pub type Serve = Box<dyn Fn(u16, &[u8], usize) -> Option<Vec<u8>> + Send + Sync>;

/// A device to simulate.
pub struct Description {
    /// The virtio device type ([`id`](super::id)).
    pub device_type: u32,
    /// Its device-type feature bits; `VERSION_1` and `ACCESS_PLATFORM`
    /// come on top.
    pub features: u64,
    /// Its configuration space.
    pub config: Vec<u8>,
    /// Entries in each queue (a power of two).
    pub queue_size: u16,
    /// How it serves its queues.
    pub serve: Serve,
}

/// A simulated device.
pub struct Fake {
    status: AtomicU8,
    offered: u64,
    accepted: SpinLock<u64>,
    config: SpinLock<Vec<u8>>,
    queue_size: u16,
    serve: Serve,
    dma: SpinLock<Option<DmaDevice>>,
    queues: SpinLock<Vec<Virtqueue>>,
    notified: AtomicU32,
    resets: AtomicU32,
    pci: SpinLock<Option<(&'static pci::Bus, rust_alloc::string::String)>>,
    /// Reports configuration changes; taken when the device is removed,
    /// since it holds the device.
    notifier: SpinLock<Option<super::ConfigNotifier>>,
}

impl Fake {
    /// Serve queue `index` again, as if the device now had something for
    /// it, and interrupt if it used a chain.
    pub fn serve(&self, index: u16) {
        let vq = self
            .queues
            .lock()
            .iter()
            .find(|vq| vq.index() == index)
            .cloned();
        if let Some(vq) = vq
            && self.serve_queue(&vq) > 0
        {
            vq.interrupt();
        }
    }

    /// Change the configuration space at `offset`, and report it.
    pub fn write_config(&self, offset: usize, bytes: &[u8]) {
        {
            let mut config = self.config.lock();
            for (i, byte) in bytes.iter().enumerate() {
                if let Some(slot) = config.get_mut(offset + i) {
                    *slot = *byte;
                }
            }
        }
        let notifier = self.notifier.lock().clone();
        if let Some(notifier) = notifier {
            notifier.config_changed();
        }
    }

    /// The features the driver side accepted.
    pub fn accepted(&self) -> u64 {
        *self.accepted.lock()
    }

    /// Its status register.
    pub fn status(&self) -> u8 {
        self.status.load(Ordering::Acquire)
    }

    /// How often the driver notified it.
    pub fn notified(&self) -> u32 {
        self.notified.load(Ordering::Acquire)
    }

    /// How often it was reset.
    pub fn resets(&self) -> u32 {
        self.resets.load(Ordering::Acquire)
    }

    /// How many queues the driver has.
    pub fn queues(&self) -> usize {
        self.queues.lock().len()
    }

    /// Remove the device, as hot-unplugging its PCI function would: its
    /// driver is unbound.
    pub fn remove(&self) {
        drop(self.notifier.lock().take());
        if let Some((bus, name)) = self.pci.lock().take() {
            let name = crate::str::CString::try_from_str(&name).expect("a PCI name");
            bus.unbind(&name);
        }
    }

    /// Serve every chain made available on `vq`; returns how many.
    fn serve_queue(&self, vq: &Virtqueue) -> usize {
        let desc = vq.desc_addr();
        let avail = vq.avail_addr();
        let used = vq.used_addr();
        let num = vq.vring_size() as u16;
        let mut served = 0;
        loop {
            // The device's own position is the used index: it serves in
            // order.
            let next = read16(used + 2);
            if next == read16(avail + 2) {
                return served;
            }
            let head = read16(avail + 4 + 2 * u64::from(next % num));
            let mut read = Vec::new();
            let mut writable = Vec::new();
            let mut i = head;
            for _ in 0..num {
                let at = desc + 16 * u64::from(i % num);
                let (addr, len, flags) = (read64(at), read32(at + 8), read16(at + 12));
                if flags & 2 == 0 {
                    read.extend(device_read(addr, len as usize).expect("a readable buffer"));
                } else {
                    writable.push((addr, len as usize));
                }
                if flags & 1 == 0 {
                    break;
                }
                i = read16(at + 14);
            }
            let room = writable.iter().map(|&(_, len)| len).sum();
            let Some(reply) = (self.serve)(vq.index(), &read, room) else {
                return served;
            };
            let mut written = 0;
            for (addr, len) in writable {
                let part = &reply[written.min(reply.len())..(written + len).min(reply.len())];
                assert!(device_write(addr, part), "the IOMMU lets the device write");
                written += part.len();
            }
            let slot = u64::from(next % num);
            write32(used + 4 + 8 * slot, u32::from(head));
            write32(used + 8 + 8 * slot, written as u32);
            write16(used + 2, next.wrapping_add(1));
            served += 1;
        }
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

/// The transport side of a [`Fake`].
struct Transport(Arc<Fake>);

impl ConfigOps for Transport {
    fn get(&self, offset: usize, buf: &mut [u8]) {
        let config = self.0.config.lock();
        for (i, byte) in buf.iter_mut().enumerate() {
            *byte = config.get(offset + i).copied().unwrap_or(0);
        }
    }

    fn set(&self, offset: usize, buf: &[u8]) {
        let mut config = self.0.config.lock();
        for (i, byte) in buf.iter().enumerate() {
            if let Some(slot) = config.get_mut(offset + i) {
                *slot = *byte;
            }
        }
    }

    fn generation(&self) -> u32 {
        0
    }

    fn get_status(&self) -> u8 {
        self.0.status()
    }

    fn set_status(&self, status: u8) {
        self.0.status.store(status, Ordering::Release);
    }

    fn reset(&self) {
        self.0.status.store(0, Ordering::Release);
        self.0.resets.fetch_add(1, Ordering::AcqRel);
        for vq in self.0.queues.lock().iter() {
            vq.break_queue();
        }
    }

    fn get_features(&self) -> u64 {
        self.0.offered
    }

    fn finalize_features(&self, features: &mut u64) -> Result {
        ring::vring_transport_features(features);
        *self.0.accepted.lock() = *features;
        Ok(())
    }

    fn find_vqs(&self, features: u64, vqs: &[VirtqueueInfo]) -> Result<Vec<Option<Virtqueue>>> {
        let dma = self.0.dma.lock();
        let dma = dma.as_ref().ok_or(ENODEV)?;
        let mut made = Vec::new();
        for (index, info) in vqs.iter().enumerate() {
            let Some(name) = info.name else {
                made.push(None);
                continue;
            };
            let fake = Arc::downgrade(&self.0);
            let vq = ring::vring_create_virtqueue(
                index as u16,
                u32::from(self.0.queue_size),
                64,
                dma,
                features,
                true,
                Box::new(move |vq: &Virtqueue| {
                    let Some(fake) = fake.upgrade() else {
                        return false;
                    };
                    fake.notified.fetch_add(1, Ordering::AcqRel);
                    if fake.serve_queue(vq) > 0 {
                        vq.interrupt();
                    }
                    true
                }),
                info.callback.clone(),
                name,
            )?;
            self.0.queues.lock().push(vq.clone());
            made.push(Some(vq));
        }
        Ok(made)
    }

    fn del_vqs(&self) {
        self.0.queues.lock().clear();
    }

    fn break_vqs(&self) {
        for vq in self.0.queues.lock().iter() {
            vq.break_queue();
        }
    }

    fn synchronize_cbs(&self) {}

    fn bus_name(&self) -> &CStr {
        c"0000:7f:00.0"
    }
}

/// Simulated devices waiting for the transport driver, by PCI location.
#[allow(clippy::type_complexity)]
static WAITING: SpinLock<Vec<((u8, u8), Arc<Fake>, u32)>> = SpinLock::__new(Vec::new());

/// The next simulated PCI location.
static NEXT: AtomicU32 = AtomicU32::new(0);

/// The simulated transport's PCI driver.
struct FakePci;

crate::pci_device_table!(
    FAKE_TABLE,
    <FakePci as pci::Driver>::IdInfo,
    [(
        pci::DeviceId::from_id(pci::Vendor::REDHAT_QUMRANET, 0x10ef),
        ()
    )]
);

impl pci::Driver for FakePci {
    type IdInfo = ();
    type Data<'bound> = Registration;
    const ID_TABLE: pci::IdTable<()> = &FAKE_TABLE;

    fn probe<'bound>(
        pdev: &'bound pci::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<Registration, Error> + 'bound {
        crate::init::pin_init_from_fn(move || {
            let location = (
                (pdev.dev_id() >> 8) as u8,
                ((pdev.dev_id() >> 3) & 0x1f) as u8,
            );
            let (fake, device_type) = {
                let mut waiting = WAITING.lock();
                let at = waiting
                    .iter()
                    .position(|(found, _, _)| *found == location)
                    .ok_or(ENODEV)?;
                let (_, fake, device_type) = waiting.remove(at);
                (fake, device_type)
            };
            pdev.set_master();
            let dev: &crate::device::Device<crate::device::Bound> = (**pdev).as_ref();
            *fake.dma.lock() = Some(DmaDevice::new(dev)?);
            let registration = Registration::add(
                dev,
                DeviceId::new(device_type),
                Arc::new(Transport(fake.clone())),
            )?;
            *fake.notifier.lock() = Some(registration.notifier());
            Ok(registration)
        })
    }
}

static FAKE_PCI: pci::Adapter<FakePci> = pci::Adapter::new("virtio-fake-transport");

/// Add the device `description` describes; its driver binds before this
/// returns, if it is registered.
pub fn add(description: Description) -> Arc<Fake> {
    let n = NEXT.fetch_add(1, Ordering::AcqRel);
    let location = (0x70 + (n / 32) as u8, (n % 32) as u8);
    let fake = Arc::new(Fake {
        status: AtomicU8::new(0),
        offered: description.features | 1 << feature::VERSION_1 | 1 << feature::ACCESS_PLATFORM,
        accepted: SpinLock::__new(0),
        config: SpinLock::__new(description.config),
        queue_size: description.queue_size,
        serve: description.serve,
        dma: SpinLock::__new(None),
        queues: SpinLock::__new(Vec::new()),
        notified: AtomicU32::new(0),
        resets: AtomicU32::new(0),
        pci: SpinLock::__new(None),
        notifier: SpinLock::__new(None),
    });
    WAITING
        .lock()
        .push((location, fake.clone(), description.device_type));
    pci::fake::add(pci::fake::Description {
        bus: location.0,
        device: location.1,
        function: 0,
        vendor: 0x1af4,
        device_id: 0x10ef,
        class: 0xff0000,
        revision: 1,
        bars: [None; 6],
        msix: 0,
        msi: false,
        intx: false,
    });
    // A bus of its own, so that the functions of other tests stay where
    // they are.
    let bus: &'static pci::Bus = Box::leak(Box::new(pci::Bus::new()));
    bus.register(&FAKE_PCI);
    bus.populate();
    let name = bus
        .devices()
        .into_iter()
        .find(|(_, _, driver)| *driver == Some("virtio-fake-transport"))
        .map(|(name, _, _)| name.to_str().unwrap_or("").into());
    if let Some(name) = name {
        *fake.pci.lock() = Some((bus, name));
    }
    fake
}
