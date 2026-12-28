// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2008 Intel Corp.
// Copyright (c) 1999 Martin Mares <mj@ucw.cz>

// Translated in part from Linux 7.3.5's drivers/usb/host/xhci-pci.c and
// pci-quirks.c (GPL-2.0-only), onto kestrel-rfl.

//! The PCI driver.

use alloc::sync::Arc;

use kernel::device::{self, Bound, Core};
use kernel::dma::{Device as _, DmaDevice, DmaMask};
use kernel::irq::{self, IrqRequest, IrqReturn};
use kernel::pci::{self, IrqType, IrqTypes};
use kernel::prelude::*;
use kernel::sync::aref::ARef;
use kernel::time::Delta;

use crate::ctrl::{Ctrl, wait_at};
use crate::host::Host;
use crate::regs::{Registers, capability, op, status};

struct Handler(Arc<Ctrl>);

impl irq::Handler for Handler {
    fn handle(&self) -> IrqReturn {
        if self.0.interrupt() {
            IrqReturn::Handled
        } else {
            IrqReturn::None
        }
    }
}

/// What the driver keeps for a bound function.
pub struct Xhci<'bound> {
    host: Arc<Host>,
    _irq: irq::Registration<'bound, Handler>,
    _vectors: pci::IrqVectorRegistration<'bound>,
}

/// The PCI driver.
pub struct XhciDriver;

kernel::pci_device_table!(
    PCI_TABLE,
    <XhciDriver as pci::Driver>::IdInfo,
    // `PCI_CLASS_SERIAL_USB_XHCI`.
    [(pci::DeviceId::from_class(0x0c_0330, 0xff_ffff), ())]
);

impl pci::Driver for XhciDriver {
    type IdInfo = ();
    type Data<'bound> = Xhci<'bound>;
    const ID_TABLE: pci::IdTable<()> = &PCI_TABLE;
    const ISOLATED: bool = true;

    fn probe<'bound>(
        pdev: &'bound pci::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<Xhci<'bound>, Error> + 'bound {
        kernel::init::pin_init_from_fn(move || probe(pdev))
    }

    /// `xhci_shutdown`.
    fn shutdown<'bound>(_pdev: &'bound pci::Device<Core<'_>>, this: Pin<&Xhci<'bound>>) {
        this.host.stop();
    }

    fn unbind<'bound>(_pdev: &'bound pci::Device<Core<'_>>, this: Pin<&Xhci<'bound>>) {
        this.host.stop();
    }
}

/// `xhci_pci_probe`.
fn probe<'bound>(pdev: &'bound pci::Device<Core<'_>>) -> Result<Xhci<'bound>> {
    pdev.enable_device_mem()?;
    let bound: &'bound pci::Device<Bound> = pdev;
    let dev: &device::Device<Bound> = bound.as_ref();
    let registers = Registers::new(bound.iomap_region(0, c"xhci_hcd")?.into_devres()?)?;
    pdev.dma_set_mask_and_coherent(if registers.layout.wide {
        DmaMask::new::<64>()
    } else {
        DmaMask::new::<32>()
    })?;
    hand_over(dev, &registers)?;
    pdev.set_master();
    let ctrl = Arc::new(Ctrl::new(ARef::from(dev), DmaDevice::new(dev)?, registers)?);

    // `xhci_try_enable_msi`. One interrupter is enough for all.
    let kinds = IrqTypes::default()
        .with(IrqType::MsiX)
        .with(IrqType::Msi)
        .with(IrqType::Intx);
    let vectors = bound.alloc_irq_vectors(1, 1, kinds)?;
    let pin = vectors.irq_type() == IrqType::Intx;
    let request: IrqRequest<'bound> = vectors.index(0)?.into();
    let flags = if pin {
        irq::Flags::SHARED
    } else {
        irq::Flags::TRIGGER_NONE
    };
    let handler = Handler(ctrl.clone());
    let irq = irq::Registration::new(request, flags, c"xhci_hcd", handler).__pinned_init()?;
    ctrl.start(!pin)?;
    #[cfg(test)]
    crate::tests::fake::started(&ctrl);
    let layout = ctrl.registers.layout;
    kernel::dev_info!(
        dev,
        "xHCI Host Controller, version {:x}.{:02x}, {} ports, {} slots\n",
        layout.version >> 8,
        layout.version & 0xff,
        layout.ports,
        layout.slots
    );
    let host = Host::register(ctrl.clone()).inspect_err(|_| ctrl.stop())?;
    Ok(Xhci {
        host,
        _irq: irq,
        _vectors: vectors,
    })
}

/// Take the controller from the firmware, which may use it for a keyboard
/// (`quirk_usb_handoff_xhci`).
fn hand_over(dev: &device::Device, registers: &Registers) -> Result {
    let legacy = registers
        .capabilities()?
        .into_iter()
        .find(|at| at.id == capability::LEGACY);
    if let Some(at) = legacy {
        let value = registers.read32(at.offset)?;
        if value & capability::BIOS_OWNED != 0 {
            registers.write32(at.offset, value | capability::OS_OWNED)?;
            let second = Delta::from_secs(1);
            if wait_at(registers, at.offset, capability::BIOS_OWNED, 0, second).is_err() {
                kernel::dev_warn!(dev, "xHCI BIOS handoff failed (BIOS bug ?) {:08x}\n", value);
                registers.write32(at.offset, value & !capability::BIOS_OWNED)?;
            }
        }
        // No more interrupts for the firmware.
        let control = at.offset + capability::LEGACY_CONTROL;
        let value = registers.read32(control)? & capability::LEGACY_KEEP;
        registers.write32(control, value | capability::LEGACY_EVENTS)?;
    }
    let ready = registers.layout.operational + op::STATUS;
    if wait_at(registers, ready, status::NOT_READY, 0, Delta::from_secs(5)).is_err() {
        kernel::dev_warn!(dev, "xHCI HW not ready after 5 sec (HC bug?)\n");
    }
    Ok(())
}

kernel::module_pci_driver! {
    type: XhciDriver,
    name: "xhci_hcd",
    authors: ["Sarah Sharp"],
    description: "'eXtensible' USB 3.0 Host Controller Driver",
    license: "GPL v2",
}
