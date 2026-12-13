// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Host tests of `kernel::pci`, on simulated functions: matching by
//! identifier and by class, BARs, configuration space, interrupt vectors,
//! bus mastering and DMA, and what unbinding gives back.

use core::sync::atomic::{AtomicU32, Ordering};

use super::{Adapter, Bus, Class, ClassMask, Device, DeviceId, IrqType, IrqTypes, Vendor, fake};
use crate::alloc::flags::GFP_KERNEL;
use crate::device::Core;
use crate::dma::Coherent;
use crate::error::{EBUSY, Error};
use crate::init::PinInit;
use crate::io::Io;
use crate::irq::{self, IrqRequest};
use crate::sync::Arc;

static PROBED: AtomicU32 = AtomicU32::new(0);
static INTERRUPTS: AtomicU32 = AtomicU32::new(0);
static UNBOUND: AtomicU32 = AtomicU32::new(0);

struct Counter;

impl irq::Handler for Counter {
    fn handle(&self) -> irq::IrqReturn {
        INTERRUPTS.fetch_add(1, Ordering::AcqRel);
        irq::IrqReturn::Handled
    }
}

struct Data<'bound> {
    _irq: irq::Registration<'bound, Arc<Counter>>,
    _ring: Coherent<[u32]>,
}

struct ById;

crate::pci_device_table!(
    BY_ID,
    <ById as super::Driver>::IdInfo,
    [(DeviceId::from_id(Vendor::REDHAT, 0x13), 7u32)]
);

impl super::Driver for ById {
    type IdInfo = u32;
    type Data<'bound> = Data<'bound>;
    const ID_TABLE: super::IdTable<u32> = &BY_ID;

    fn probe<'bound>(
        pdev: &'bound Device<Core<'_>>,
        info: Option<&'bound u32>,
    ) -> impl PinInit<Data<'bound>, Error> + 'bound {
        crate::init::pin_init_from_fn(move || {
            assert_eq!(info, Some(&7));
            assert_eq!(pdev.vendor_id(), Vendor::REDHAT);
            assert_eq!((pdev.device_id(), pdev.revision_id()), (0x13, 2));
            assert_eq!(pdev.pci_class(), Class::STORAGE_OTHER);
            assert_eq!(pdev.resource_len(0), Ok(0x1000));
            assert_eq!(pdev.resource_len(1), Ok(0));
            assert!(pdev.resource_len(6).is_err());
            let config = pdev.config_space();
            assert_eq!(config.read16(0), 0x1b36);
            assert_eq!(config.read32(0x08) >> 8, Class::STORAGE_OTHER.as_raw());
            pdev.enable_device_mem()?;
            assert_eq!(config.read16(0x04) & 2, 2);
            // Without bus mastering a function gets no DMA.
            assert!(Coherent::<u32>::zeroed_slice((**pdev).as_ref(), 4, GFP_KERNEL).is_err());
            pdev.set_master();
            assert_eq!(config.read16(0x04) & 4, 4, "masters the bus");
            let ring = Coherent::<u32>::zeroed_slice((**pdev).as_ref(), 4, GFP_KERNEL)?;

            let bar = pdev.iomap_region_sized::<0x100>(0, c"test")?;
            (&bar).write32(0x1234_5678, 0x20);
            assert_eq!((&bar).read32(0x20), 0x1234_5678);
            // The BAR is the driver's alone while it holds it.
            assert_eq!(
                pdev.iomap_region(0, c"again").err(),
                Some(EBUSY),
                "mapped twice"
            );
            drop(bar);

            let vectors = pdev.alloc_irq_vectors(1, 2, IrqTypes::all())?;
            assert_eq!((vectors.irq_type(), vectors.len()), (IrqType::MsiX, 2));
            let msi = pdev.alloc_irq_vectors(1, 1, IrqTypes::default().with(IrqType::Msi))?;
            assert_eq!((msi.irq_type(), msi.len()), (IrqType::Msi, 1));
            assert!(
                pdev.alloc_irq_vectors(4, 4, IrqTypes::all()).is_err(),
                "only two MSI-X entries"
            );
            let request: IrqRequest<'_> = vectors.index(1)?.into();
            assert!(vectors.index(2).is_err());
            let irq = irq::Registration::new(
                request,
                irq::Flags::TRIGGER_NONE,
                c"test",
                Arc::new(Counter, GFP_KERNEL)?,
            )
            .__pinned_init()?;
            PROBED.fetch_add(1, Ordering::AcqRel);
            Ok(Data {
                _irq: irq,
                _ring: ring,
            })
        })
    }

    fn unbind<'bound>(_dev: &'bound Device<Core<'_>>, _this: core::pin::Pin<&Data<'bound>>) {
        UNBOUND.fetch_add(1, Ordering::AcqRel);
    }
}

static BY_ID_DRIVER: Adapter<ById> = Adapter::new("by-id");

struct ByClass;

static CLASS_PROBED: AtomicU32 = AtomicU32::new(0);

crate::pci_device_table!(
    BY_CLASS,
    <ByClass as super::Driver>::IdInfo,
    [(
        DeviceId::from_class_and_vendor(
            Class::NETWORK_ETHERNET,
            ClassMask::ClassSubclass,
            Vendor::INTEL
        ),
        ()
    )]
);

impl super::Driver for ByClass {
    type IdInfo = ();
    type Data<'bound> = ();
    const ID_TABLE: super::IdTable<()> = &BY_CLASS;

    fn probe<'bound>(
        pdev: &'bound Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<(), Error> + 'bound {
        assert_eq!(pdev.vendor_id(), Vendor::INTEL);
        CLASS_PROBED.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

static BY_CLASS_DRIVER: Adapter<ByClass> = Adapter::new("by-class");

fn description(device: u8, vendor: u16, device_id: u16, class: u32, bar: u64) -> fake::Description {
    fake::Description {
        bus: 0,
        device,
        function: 0,
        vendor,
        device_id,
        class,
        revision: 2,
        bars: [Some((bar, 0x1000)), None, None, None, None, None],
        msix: 2,
        msi: true,
        intx: true,
    }
}

#[test]
fn drivers_bind_by_identifier_and_by_class() {
    let ufs = fake::add(description(4, 0x1b36, 0x13, 0x018000, 0xfe00_0000));
    fake::add(description(5, 0x8086, 0x100e, 0x020000, 0xfe01_0000));
    fake::add(description(6, 0x8086, 0x1234, 0x030000, 0xfe02_0000));
    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.register(&BY_ID_DRIVER);
    bus.register(&BY_CLASS_DRIVER);
    assert_eq!(bus.populate(), 3);
    let devices = bus.devices();
    let driver_of = |name: &str| {
        devices
            .iter()
            .find(|(found, _, _)| found.to_str() == Ok(name))
            .and_then(|(_, _, driver)| *driver)
    };
    assert_eq!(driver_of("0000:00:04.0"), Some("by-id"));
    assert_eq!(driver_of("0000:00:05.0"), Some("by-class"));
    assert_eq!(driver_of("0000:00:06.0"), None, "a display controller");
    assert_eq!(PROBED.load(Ordering::Acquire), 1);
    assert_eq!(CLASS_PROBED.load(Ordering::Acquire), 1);

    let irq = 0x1_0000 + (4 << 3) * 0x800 + 1;
    assert!(irq::fake::raise(irq), "MSI-X entry 1 has a handler");
    assert_eq!(INTERRUPTS.load(Ordering::Acquire), 1);
    assert!(*ufs.master.lock());

    // Unbinding stops bus mastering and frees the vector and the BAR.
    assert!(bus.unbind(c"0000:00:04.0"));
    assert_eq!(UNBOUND.load(Ordering::Acquire), 1);
    assert!(!*ufs.master.lock(), "still masters the bus");
    assert_eq!(ufs.config(0x04, 2) & 4, 0);
    assert!(!irq::fake::raise(irq), "the vector outlived its driver");
    bus.reprobe();
    assert_eq!(PROBED.load(Ordering::Acquire), 2, "binds again");
    assert!(bus.unbind(c"0000:00:04.0"));
}
