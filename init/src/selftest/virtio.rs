// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-test of virtio: a tiny driver for QEMU's entropy device
//! (`virtio-rng-pci`, which `xtask` adds to the machine behind the
//! IOMMU) reads random bytes through the PCI transport. The device
//! interrupts through MSI-X on x86 and through its legacy pin on AArch64,
//! whose `virt` machine has no ITS. Without the device the test says so.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;

use kernel::device::Core;
use kernel::dma::Coherent;
use kernel::error::Error;
use kernel::init::PinInit;
use kernel::sync::SpinLock;
use kernel::sync::aref::ARef;
use kernel::virtio::{self, BUS, Device, DeviceId, Driver, Sg, Virtqueue, status};

use super::wait_until;

/// QEMU's modern entropy device: virtio device type 4.
const RNG_PCI: (u16, u16) = (0x1af4, 0x1040 + virtio::id::RNG as u16);
const NAME: &str = "virtio-rng-selftest";

/// Buffers the device filled.
static FILLED: AtomicU32 = AtomicU32::new(0);
/// The bound device's queue and buffer.
static HELD: SpinLock<Option<(Virtqueue, Coherent<[u8]>)>> = SpinLock::__new(None);
/// The device, kept after unbinding to look at its status.
static DEVICE: SpinLock<Option<ARef<Device>>> = SpinLock::__new(None);

struct Entropy;

kernel::virtio_device_table!(
    ENTROPY_TABLE,
    <Entropy as Driver>::IdInfo,
    [(DeviceId::new(virtio::id::RNG), ())]
);

impl Driver for Entropy {
    type IdInfo = ();
    type Data<'bound> = ();
    const ID_TABLE: virtio::IdTable<()> = &ENTROPY_TABLE;

    fn probe<'bound>(
        dev: &'bound Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<(), Error> + 'bound {
        kernel::init::pin_init_from_fn(move || {
            let callback: virtio::Callback = Arc::new(|_: &Virtqueue| {
                FILLED.fetch_add(1, Ordering::AcqRel);
            });
            let vq = dev.find_single_vq(c"input", Some(callback))?;
            let buffer = dev.dma().zeroed_slice::<u8>(64)?;
            *HELD.lock() = Some((vq, buffer));
            *DEVICE.lock() = Some(ARef::from(&**dev));
            Ok(())
        })
    }

    fn unbind(_dev: &Device<Core<'_>>, _this: core::pin::Pin<&()>) {
        HELD.lock().take();
    }
}

static ENTROPY: virtio::Adapter<Entropy> = virtio::Adapter::new(NAME);

/// Have the device fill the buffer, and wait for its interrupt.
fn read() -> Result<Vec<u8>, String> {
    let before = FILLED.load(Ordering::Acquire);
    {
        let held = HELD.lock();
        let (vq, buffer) = held.as_ref().ok_or("the driver let go of its queue")?;
        vq.add_sgs(&[], &[Sg::whole(buffer).map_err(|e| format!("{e:?}"))?], 1)
            .map_err(|error| format!("add_sgs: {error:?}"))?;
        if !vq.kick() {
            return Err("the notification failed".into());
        }
    }
    if !wait_until(Duration::from_secs(2), || {
        FILLED.load(Ordering::Acquire) != before
    }) {
        return Err("no interrupt from the device".into());
    }
    let held = HELD.lock();
    let (vq, buffer) = held.as_ref().ok_or("the driver let go of its queue")?;
    let (token, len) = vq.get_buf().ok_or("interrupted, but no buffer used")?;
    if token != 1 || len == 0 || len as usize > buffer.len() {
        return Err(format!("the device used token {token} with {len} bytes"));
    }
    let mut bytes = vec![0; len as usize];
    buffer
        .read_bytes(0, &mut bytes)
        .map_err(|error| format!("{error:?}"))?;
    // Start the next read from a clean buffer.
    buffer
        .write_bytes(0, &[0; 64])
        .map_err(|error| format!("{error:?}"))?;
    Ok(bytes)
}

/// The entropy device binds, gives two different buffers of random bytes,
/// and is reset and only acknowledged once its driver is unbound.
pub fn the_entropy_device_gives_random_bytes() -> Result<(), String> {
    if kestrel_core::pci::find(RNG_PCI.0, RNG_PCI.1).is_none() {
        kestrel_core::kprintln!("        (no virtio entropy device; not exercised)");
        return Ok(());
    }
    BUS.register(&ENTROPY);
    let result = exercise();
    BUS.unregister(NAME);
    DEVICE.lock().take();
    result
}

fn exercise() -> Result<(), String> {
    let name = BUS
        .devices()
        .into_iter()
        .find(|(_, _, driver)| *driver == Some(NAME))
        .map(|(name, _, _)| name)
        .ok_or("the entropy driver did not bind")?;
    let status = DEVICE.lock().as_ref().map(|dev| dev.status());
    let ready = status::ACKNOWLEDGE | status::DRIVER | status::FEATURES_OK | status::DRIVER_OK;
    if status != Some(ready) {
        return Err(format!("device status {status:?} once bound"));
    }
    let first = read()?;
    let second = read()?;
    if first.iter().all(|&byte| byte == 0) || first == second {
        return Err(format!("not random: {first:02x?} then {second:02x?}"));
    }
    kestrel_core::kprintln!(
        "        {}: {} and {} random bytes",
        name.to_str().unwrap_or("virtio"),
        first.len(),
        second.len()
    );
    if !BUS.unbind(&name) {
        return Err("unbinding found no driver".into());
    }
    let status = DEVICE.lock().as_ref().map(|dev| dev.status());
    if status != Some(status::ACKNOWLEDGE) {
        return Err(format!("device status {status:?} after unbinding"));
    }
    Ok(())
}
