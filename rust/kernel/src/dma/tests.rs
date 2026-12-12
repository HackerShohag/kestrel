// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of `kernel::dma`, on the simulated IOMMU.

use super::{Coherent, CoherentHandle, DmaDevice, DmaMask, fake, set_mask};
use crate::alloc::flags::GFP_KERNEL;
use crate::device::property::FwNode;
use crate::device::{Bound, Core, Device, DeviceInner};
use crate::error::{EINVAL, EIO, ENODEV, ENOMEM};
use crate::str::CString;
use crate::testing::FdtBuilder;

/// A device for node `name` of a tree with one device behind an IOMMU
/// (`dma`) and one without (`plain`).
fn device(name: &str) -> Device<Bound> {
    let mut tree = FdtBuilder::new();
    tree.begin("");
    tree.begin("dma");
    tree.cells("iommus", &[1, 0x3]);
    tree.end();
    tree.begin("plain");
    tree.end();
    tree.end();
    let root = FwNode::root(tree.finish()).unwrap();
    let node = (*root
        .get_child_by_name(&CString::try_from_str(name).unwrap())
        .unwrap())
    .clone();
    Device::from_inner(DeviceInner::new(
        CString::try_from_str(name).unwrap(),
        Some(node),
    ))
}

#[test]
fn masks() {
    assert_eq!(DmaMask::new::<32>().value(), 0xffff_ffff);
    assert_eq!(DmaMask::new::<64>().value(), u64::MAX);
    assert_eq!(DmaMask::try_new(0).unwrap().value(), 0);
    assert_eq!(DmaMask::try_new(65), Err(EINVAL));
}

#[test]
fn the_cpu_and_the_device_see_the_same_memory() {
    let dev = device("dma");
    let ring = Coherent::<u32>::zeroed_slice(&dev, 8, GFP_KERNEL).unwrap();
    assert_eq!((ring.len(), ring.size()), (8, 32));
    assert_eq!(ring.read_at(3), Ok(0), "zeroed");
    ring.write_at(3, &0xdead_beef).unwrap();
    let address = ring.dma_address();
    assert_eq!(
        fake::device_read(address + 12, 4).unwrap(),
        0xdead_beefu32.to_ne_bytes()
    );
    assert!(fake::device_write(address + 16, &7u32.to_ne_bytes()));
    assert_eq!(ring.read_at(4), Ok(7));
    let mut out = [0u32; 3];
    ring.read_slice(2, &mut out).unwrap();
    assert_eq!(out, [0, 0xdead_beef, 7]);
    assert_eq!(ring.read_at(8), Err(EINVAL));
    assert_eq!(ring.write_slice(7, &[1, 2]), Err(EINVAL));
    assert_eq!(ring.read_bytes(30, &mut [0; 4]), Err(EINVAL));

    let one = Coherent::<[u16; 2]>::zeroed(&dev, GFP_KERNEL).unwrap();
    one.write(&[1, 2]);
    assert_eq!(one.read(), [1, 2]);
    let copy = Coherent::from_slice(&dev, &[5u8, 6, 7], GFP_KERNEL).unwrap();
    assert_eq!(fake::device_read(copy.dma_address(), 3).unwrap(), [5, 6, 7]);

    // Freed memory is out of the device's reach.
    drop(ring);
    assert_eq!(fake::device_read(address, 4), None);
    assert!(!fake::device_write(address, &[1]));
}

#[test]
fn a_device_without_an_iommu_gets_no_dma() {
    let dev = device("plain");
    assert_eq!(
        Coherent::<u64>::zeroed(&dev, GFP_KERNEL).err(),
        Some(ENODEV)
    );
    assert_eq!(
        CoherentHandle::alloc(&dev, 64, GFP_KERNEL).err(),
        Some(ENODEV)
    );
}

#[test]
fn allocations_stay_inside_the_mask_and_are_not_empty() {
    let dev = device("dma");
    assert_eq!(
        Coherent::<u8>::zeroed_slice(&dev, 0, GFP_KERNEL).err(),
        Some(EINVAL)
    );
    let handle = CoherentHandle::alloc(&dev, 100, GFP_KERNEL).unwrap();
    assert_eq!(handle.size(), 100);
    let core: &Device<Core<'_>> = &Device::from_inner(dev.inner_arc().clone());
    assert_eq!(set_mask(core, DmaMask::try_new(0).unwrap(), true), Err(EIO));
    // A mask below every address the IOMMU hands out leaves nothing.
    set_mask(core, DmaMask::new::<12>(), true).unwrap();
    assert_eq!(
        Coherent::<u32>::zeroed(&dev, GFP_KERNEL).err(),
        Some(ENOMEM)
    );
    set_mask(core, DmaMask::new::<64>(), true).unwrap();
    assert!(Coherent::<u32>::zeroed(&dev, GFP_KERNEL).is_ok());
}

#[test]
fn a_kept_device_allocates_later_in_the_same_space() {
    let dev = device("dma");
    let kept = DmaDevice::new(&dev).unwrap();
    let first = Coherent::<u8>::zeroed_slice(&dev, 16, GFP_KERNEL).unwrap();
    let later = kept.zeroed_slice::<u32>(4).unwrap();
    assert_eq!(later.len(), 4);
    assert!(fake::device_write(later.dma_address(), &[1, 0, 0, 0]));
    assert_eq!(later.read_at(0), Ok(1));
    assert_ne!(first.dma_address(), later.dma_address());
    assert!(dev.dma_context().lock().upgrade().is_some(), "one context");
    assert_eq!(DmaDevice::new(&device("plain")).err(), Some(ENODEV));
}
