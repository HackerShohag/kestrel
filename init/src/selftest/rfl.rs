// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2026 Md. Abdullah Al Mamun (Shohag) <HackerShohag@outlook.com>

//! Self-test of `kestrel-rfl` in the kernel: the platform bus over the
//! boot device tree, and a driver written against Linux's API that maps
//! registers, takes an interrupt, and is unbound and bound again.
//!
//! The device is QEMU `virt`'s PL031 real-time clock: its identification
//! registers are known, and its match register raises an interrupt a
//! second after it is armed. The test uses a bus of its own; the
//! kernel's PL031 driver lets the device go for it and takes it back. x86 machines have no
//! device tree, so there the bus stays empty.

use alloc::boxed::Box;
use alloc::string::String;
use core::sync::atomic::{AtomicU32, Ordering};
use core::time::Duration;

use kernel::device::Core;
use kernel::io::Io;
use kernel::io::mem::DevresIoMem;
use kernel::platform::{self, Adapter, Bus};
use kernel::prelude::*;
use kernel::sync::Arc;
use kernel::{irq, of};
use kestrel_core::boot;

/// PL031 registers.
const RTCDR: usize = 0x00;
const RTCMR: usize = 0x04;
const RTCIMSC: usize = 0x10;
const RTCICR: usize = 0x1c;
const PERIPH_ID: usize = 0xfe0;

/// What the driver saw, for the test to check.
static PROBES: AtomicU32 = AtomicU32::new(0);
static INTERRUPTS: AtomicU32 = AtomicU32::new(0);
static ID: AtomicU32 = AtomicU32::new(0);

struct TestDriver;

/// The handler: acknowledge the alarm and switch it off, so the level
/// interrupt goes away.
struct Alarm {
    regs: Arc<DevresIoMem<0x1000>>,
}

impl irq::Handler for Alarm {
    fn handle(&self) -> irq::IrqReturn {
        if let Some(regs) = self.regs.try_access() {
            (&*regs).write32(0, RTCIMSC);
            (&*regs).write32(1, RTCICR);
        }
        INTERRUPTS.fetch_add(1, Ordering::AcqRel);
        irq::IrqReturn::Handled
    }
}

struct TestData<'bound> {
    _alarm: irq::Registration<'bound, Arc<Alarm>>,
}

kernel::of_device_table!(
    TABLE,
    <TestDriver as platform::Driver>::IdInfo,
    [(of::DeviceId::new(c"arm,pl031"), ())]
);

impl platform::Driver for TestDriver {
    type IdInfo = ();
    type Data<'bound> = TestData<'bound>;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&TABLE);

    fn probe<'bound>(
        pdev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<TestData<'bound>, Error> + 'bound {
        kernel::init::pin_init_from_fn(move || {
            let io = pdev
                .io_request_by_index(0)
                .ok_or(ENODEV)?
                .iomap_sized::<0x1000>()?;
            // PrimeCell peripheral identification, one byte per register.
            let id = (0..4).fold(0u32, |id, index| {
                id | ((&io).read32(PERIPH_ID + 4 * index) & 0xff) << (8 * index)
            });
            ID.store(id, Ordering::Release);
            // An alarm one second from now.
            let now = (&io).read32(RTCDR);
            (&io).write32(1, RTCICR);
            (&io).write32(now.wrapping_add(1), RTCMR);
            let regs = Arc::new(io.into_devres()?, GFP_KERNEL)?;
            let alarm = Arc::new(Alarm { regs: regs.clone() }, GFP_KERNEL)?;
            let registration = pdev
                .request_irq_by_index(irq::Flags::TRIGGER_NONE, 0, c"pl031-selftest", alarm)
                .__pinned_init()?;
            if let Some(regs) = regs.try_access() {
                (&*regs).write32(1, RTCIMSC);
            }
            PROBES.fetch_add(1, Ordering::AcqRel);
            Ok(TestData {
                _alarm: registration,
            })
        })
    }
}

static DRIVER: Adapter<TestDriver> = Adapter::new("pl031-selftest");

/// The platform devices are made from the device tree, with names and
/// register ranges as Linux gives them.
pub fn devices_come_from_the_tree() -> Result<(), String> {
    let Some(tree) = boot::device_tree() else {
        return Ok(());
    };
    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    let count = bus.populate(tree);
    check!(count > 3, "only {count} devices");
    let devices = bus.devices();
    let rtc = devices.iter().find(|(_, node, _)| {
        node.as_ref()
            .is_some_and(|node| node.node().is_compatible("arm,pl031"))
    });
    let Some((name, _, driver)) = rtc else {
        // A machine without a PL031 (the OnePlus 6): the bus made its
        // devices; the rest needs QEMU's.
        kestrel_core::kprintln!("        (no PL031 on this machine; {count} devices made)");
        return Ok(());
    };
    check!(
        name.to_str() == Ok("9010000.pl031"),
        "the RTC is called {:?}",
        name
    );
    check!(driver.is_none(), "a driver is bound without any registered");
    let device = bus
        .device(name)
        .ok_or("the device cannot be found by name")?;
    let resource = device
        .resource_by_index(0)
        .ok_or("the RTC has no registers")?;
    check!(
        resource.start() == 0x901_0000 && resource.size() == 0x1000,
        "the RTC's registers are {:?}",
        resource
    );
    check!(
        device.irq_count() == 1,
        "the RTC has {} interrupts",
        device.irq_count()
    );
    Ok(())
}

/// A driver binds, maps registers, takes its interrupt, and can be
/// unbound and bound again.
pub fn a_driver_binds_and_unbinds() -> Result<(), String> {
    let Some(tree) = boot::device_tree() else {
        return Ok(());
    };
    if tree.compatible("arm,pl031").is_none() {
        kestrel_core::kprintln!("        (no PL031 on this machine; not exercised)");
        return Ok(());
    }
    let name = c"9010000.pl031";
    // The kernel's own driver lets the device go for the test, and gets
    // it back at the end.
    let had_driver = kernel::platform::BUS.unbind(name);
    let bus: &'static Bus = Box::leak(Box::new(Bus::new()));
    bus.populate(tree);
    bus.register(&DRIVER);
    let bound = bus
        .devices()
        .into_iter()
        .find(|(found, _, _)| **found == *name);
    check!(
        bound.as_ref().and_then(|(_, _, driver)| *driver) == Some("pl031-selftest"),
        "the driver did not bind"
    );
    check!(
        PROBES.load(Ordering::Acquire) == 1,
        "probed {} times",
        PROBES.load(Ordering::Acquire)
    );
    let id = ID.load(Ordering::Acquire);
    check!(
        id & 0x000f_ffff == 0x0004_1031,
        "PL031 identification {id:#x}"
    );

    // The alarm fires within a second or two.
    let mut waited = 0;
    while INTERRUPTS.load(Ordering::Acquire) == 0 && waited < 300 {
        kestrel_sched::sleep(Duration::from_millis(10));
        waited += 1;
    }
    check!(
        INTERRUPTS.load(Ordering::Acquire) == 1,
        "{} alarm interrupts",
        INTERRUPTS.load(Ordering::Acquire)
    );

    // Unbinding releases the registers and the interrupt: binding again
    // claims both anew.
    check!(bus.unbind(name), "the device was not bound");
    check!(
        bus.devices().iter().all(|(_, _, driver)| driver.is_none()),
        "still bound after unbinding"
    );
    bus.reprobe();
    check!(
        PROBES.load(Ordering::Acquire) == 2,
        "not bound again: {} probes",
        PROBES.load(Ordering::Acquire)
    );
    bus.unregister("pl031-selftest");
    check!(
        bus.devices().iter().all(|(_, _, driver)| driver.is_none()),
        "still bound after the driver went"
    );
    if had_driver {
        kernel::platform::BUS.reprobe();
        check!(
            kernel::platform::BUS
                .devices()
                .iter()
                .any(|(found, _, driver)| **found == *name && driver.is_some()),
            "the kernel's driver did not get the device back"
        );
    }
    Ok(())
}

/// QEMU's `edu` device, for the PCI driver below (see `pci::edu`).
mod edu_pci {
    use alloc::string::String;
    use core::sync::atomic::{AtomicU32, Ordering};
    use core::time::Duration;

    use kernel::device::Core;
    use kernel::dma::Coherent;
    use kernel::io::Io;
    use kernel::pci::{self, DeviceId, DevresBar, IrqTypes};
    use kernel::prelude::*;
    use kernel::sync::Arc;
    use kernel::{irq, pci_device_table};

    use super::super::pci::edu;
    use super::super::wait_until;

    const IDENTIFICATION_VALUE: u32 = 0x0100_00ed;

    static INTERRUPTS: AtomicU32 = AtomicU32::new(0);
    static OUTCOME: kestrel_core::sync::SpinLock<Option<Result<String, String>>> =
        kestrel_core::sync::SpinLock::new(None);

    /// Acknowledges the device's interrupt, so its line goes quiet.
    struct Acknowledge {
        bar: Arc<DevresBar<0x100>>,
    }

    impl irq::Handler for Acknowledge {
        fn handle(&self) -> irq::IrqReturn {
            let Some(bar) = self.bar.try_access() else {
                return irq::IrqReturn::None;
            };
            let status = (&*bar).read32(edu::INTERRUPT_STATUS);
            if status == 0 {
                return irq::IrqReturn::None;
            }
            (&*bar).write32(status, edu::INTERRUPT_ACKNOWLEDGE);
            INTERRUPTS.fetch_add(1, Ordering::AcqRel);
            irq::IrqReturn::Handled
        }
    }

    pub(super) struct EduDriver;

    pub(super) struct EduData<'bound> {
        _irq: irq::Registration<'bound, Arc<Acknowledge>>,
    }

    // The edu device's vendor (0x1234) has no name in Linux's list; its
    // class, "unclassified, other", is unique on Kestrel's machines.
    pci_device_table!(
        TABLE,
        <EduDriver as pci::Driver>::IdInfo,
        [(DeviceId::from_class(0x00ff00, 0xffffff), ())]
    );

    impl pci::Driver for EduDriver {
        type IdInfo = ();
        type Data<'bound> = EduData<'bound>;
        const ID_TABLE: pci::IdTable<()> = &TABLE;

        fn probe<'bound>(
            pdev: &'bound pci::Device<Core<'_>>,
            _info: Option<&'bound ()>,
        ) -> impl PinInit<EduData<'bound>, Error> + 'bound {
            kernel::init::pin_init_from_fn(move || {
                if pdev.vendor_id().as_raw() != edu::VENDOR || pdev.device_id() != edu::DEVICE {
                    return Err(ENODEV);
                }
                pdev.enable_device_mem()?;
                pdev.set_master();
                let bar = Arc::new(
                    pdev.iomap_region_sized::<0x100>(0, c"edu")?.into_devres()?,
                    GFP_KERNEL,
                )?;
                let vectors = pdev.alloc_irq_vectors(1, 1, IrqTypes::all())?;
                let kind = vectors.irq_type();
                let registration = irq::Registration::new(
                    vectors.index(0)?.into(),
                    irq::Flags::SHARED,
                    c"edu-rfl",
                    Arc::new(Acknowledge { bar: bar.clone() }, GFP_KERNEL)?,
                )
                .__pinned_init()?;
                *OUTCOME.lock() = Some(exercise(pdev, &bar, kind));
                Ok(EduData { _irq: registration })
            })
        }
    }

    /// What the driver checks once it is set up: the registers, an
    /// interrupt, and a round trip of DMA through the device's buffer.
    fn exercise(
        pdev: &pci::Device<Core<'_>>,
        bar: &DevresBar<0x100>,
        kind: pci::IrqType,
    ) -> Result<String, String> {
        let bar = bar.try_access().ok_or("the BAR went away")?;
        let bar = &*bar;
        let id = bar.read32(edu::IDENTIFICATION);
        check!(id == IDENTIFICATION_VALUE, "identification {id:#x}");
        bar.write32(0x5a5a_0000, edu::LIVENESS);
        check!(
            bar.read32(edu::LIVENESS) == !0x5a5a_0000u32,
            "the liveness register did not invert"
        );
        bar.write32(1, edu::INTERRUPT_RAISE);
        check!(
            wait_until(Duration::from_secs(1), || INTERRUPTS
                .load(Ordering::Acquire)
                >= 1),
            "no {kind:?} interrupt"
        );

        let dev = (**pdev).as_ref();
        let pattern: alloc::vec::Vec<u8> = (0..4096u32).map(|at| (at % 253) as u8).collect();
        let out = Coherent::from_slice(dev, &pattern, GFP_KERNEL)
            .map_err(|error| alloc::format!("a DMA buffer: {error:?}"))?;
        let back = Coherent::<u8>::zeroed_slice(dev, 4096, GFP_KERNEL)
            .map_err(|error| alloc::format!("a DMA buffer: {error:?}"))?;
        let copy = |source: u64, destination: u64, to_memory: bool| {
            bar.write64(source, edu::DMA_SOURCE);
            bar.write64(destination, edu::DMA_DESTINATION);
            bar.write64(4096, edu::DMA_COUNT);
            let direction = if to_memory { edu::DMA_TO_MEMORY } else { 0 };
            bar.write64(edu::DMA_START | direction, edu::DMA_COMMAND);
            wait_until(Duration::from_secs(2), || {
                bar.read64(edu::DMA_COMMAND) & edu::DMA_START == 0
            })
        };
        check!(
            copy(out.dma_address(), edu::BUFFER, false)
                && copy(edu::BUFFER, back.dma_address(), true),
            "the device did not finish copying"
        );
        let mut got = alloc::vec![0u8; 4096];
        back.read_slice(0, &mut got)
            .map_err(|error| alloc::format!("{error:?}"))?;
        check!(
            got == pattern,
            "the data did not come back through the device"
        );
        Ok(alloc::format!(
            "{kind:?} interrupt, 4 KiB through the device by DMA"
        ))
    }

    pub(super) fn take_outcome() -> Option<Result<String, String>> {
        OUTCOME.lock().take()
    }
}

static EDU_DRIVER: kernel::pci::Adapter<edu_pci::EduDriver> = kernel::pci::Adapter::new("edu-rfl");

/// A PCI driver written against Linux's API binds QEMU's `edu` device on
/// a bus of its own: it maps its registers, takes its interrupt (MSI on
/// x86, the legacy pin on AArch64) and copies through it by DMA, then
/// lets it go.
pub fn a_pci_driver_takes_interrupts_and_does_dma() -> Result<(), String> {
    if kestrel_core::pci::find(super::pci::edu::VENDOR, super::pci::edu::DEVICE).is_none() {
        kestrel_core::kprintln!("        (no edu device on this machine; not exercised)");
        return Ok(());
    }
    if !kestrel_core::dma::available() {
        kestrel_core::kprintln!("        (no IOMMU on this machine; not exercised)");
        return Ok(());
    }
    let bus: &'static kernel::pci::Bus = Box::leak(Box::new(kernel::pci::Bus::new()));
    bus.register(&EDU_DRIVER);
    bus.populate();
    let bound = bus
        .devices()
        .into_iter()
        .any(|(_, _, driver)| driver == Some("edu-rfl"));
    let outcome = edu_pci::take_outcome();
    bus.unregister("edu-rfl");
    check!(bound, "the driver did not bind: {:?}", outcome);
    let summary = outcome.ok_or("the driver did not run")??;
    kestrel_core::kprintln!("        ({summary})");
    // Unbound, the function is free for the core's own tests again.
    let info = kestrel_core::pci::find(super::pci::edu::VENDOR, super::pci::edu::DEVICE)
        .ok_or("the edu device went away")?;
    check!(
        kestrel_core::pci::PciFunction::claim(info.address).is_ok(),
        "the function was not given back"
    );
    Ok(())
}
