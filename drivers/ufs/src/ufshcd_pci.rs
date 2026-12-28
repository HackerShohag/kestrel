// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2011-2013 Samsung India Software Operations

// Translated in part from Linux 7.3.5's drivers/ufs/host/ufshcd-pci.c
// (by Santosh Yaraganavi, Vinayak Holikatti and others), which is
// GPL-2.0-or-later; this translation uses it under version 2, as the rest
// of the tree is. Only QEMU's controller is matched here.

//! UFS host controllers on PCI: QEMU's `ufs` device (1b36:0013).
//!
//! QEMU's controller is the one UFS host Kestrel lets write: its storage
//! is an image file. Linux's variant hooks for it only configure MCQ,
//! which is not used here.

use alloc::string::String;
use alloc::sync::Arc;

use kernel::device::Core;
use kernel::io::Io;
use kernel::pci::{self, DeviceId, DevresBar, IrqTypes, Vendor};
use kernel::prelude::*;
use kernel::{irq, pci_device_table, scsi};
use kestrel_core::sync::SpinLock;

use crate::ufshcd::{Hba, Interrupt, Regs, VariantOps};
use crate::ufshci::UFSHCI_REG_SPACE_SIZE;

/// The registers the core uses, in BAR 0.
const BAR_SIZE: usize = 0x100;

struct PciRegs(Arc<DevresBar<BAR_SIZE>>);

impl Regs for PciRegs {
    fn readl(&self, offset: usize) -> Result<u32> {
        let bar = self.0.try_access().ok_or(ENODEV)?;
        (&*bar).try_read32(offset)
    }

    fn writel(&self, value: u32, offset: usize) -> Result {
        let bar = self.0.try_access().ok_or(ENODEV)?;
        (&*bar).try_write32(value, offset)
    }
}

/// QEMU's controller (Linux's `ufs_qemu_hba_vops`).
struct Qemu;

impl VariantOps for Qemu {
    fn name(&self) -> &'static str {
        "qemu-pci"
    }

    fn writable(&self) -> bool {
        true
    }
}

pub struct UfshcdPci;

/// A bound controller: its SCSI host until unbind, its interrupt and the
/// core.
pub struct UfshcdPciData<'bound> {
    host: SpinLock<Option<scsi::Host>>,
    _irq: Option<irq::Registration<'bound, kernel::sync::Arc<Interrupt>>>,
    hba: Arc<Hba>,
}

pci_device_table!(
    UFSHCD_PCI_TBL,
    <UfshcdPci as pci::Driver>::IdInfo,
    [(DeviceId::from_id(Vendor::REDHAT, 0x0013), ())]
);

impl pci::Driver for UfshcdPci {
    type IdInfo = ();
    type Data<'bound> = UfshcdPciData<'bound>;
    const ID_TABLE: pci::IdTable<()> = &UFSHCD_PCI_TBL;

    /// Linux's `ufshcd_pci_probe`.
    fn probe<'bound>(
        pdev: &'bound pci::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<UfshcdPciData<'bound>, Error> + 'bound {
        kernel::init::pin_init_from_fn(move || {
            const _: () = assert!(BAR_SIZE >= UFSHCI_REG_SPACE_SIZE);
            pdev.enable_device_mem()?;
            pdev.set_master();
            let bar = Arc::new(
                pdev.iomap_region_sized::<BAR_SIZE>(0, c"ufshcd")?
                    .into_devres()?,
            );
            let name = String::from("ufshcd-pci");
            let hba = Hba::new(pdev.as_ref(), name, Arc::new(PciRegs(bar)), Arc::new(Qemu))?;
            // QEMU's controller has only the legacy pin, which Kestrel
            // routes on AArch64 but not on x86 (that needs ACPI's _PRT):
            // there the driver polls, as Linux's polled queues do.
            let registration = match pdev.alloc_irq_vectors(1, 1, IrqTypes::all()) {
                Ok(vectors) => Some(
                    irq::Registration::new(
                        vectors.index(0)?.into(),
                        irq::Flags::SHARED,
                        c"ufshcd",
                        kernel::sync::Arc::new(Interrupt { hba: hba.clone() }, GFP_KERNEL)?,
                    )
                    .__pinned_init()?,
                ),
                Err(error) if error == ENOSPC => {
                    hba.set_polled();
                    None
                }
                Err(error) => return Err(error),
            };
            hba.init()?;
            let host = hba.add_scsi_host()?;
            Ok(UfshcdPciData {
                host: SpinLock::new(Some(host)),
                _irq: registration,
                hba,
            })
        })
    }

    /// Linux's `ufshcd_pci_remove`: the disks go first, then the
    /// controller is stopped while its registers are still mapped.
    fn unbind<'bound>(
        _dev: &'bound pci::Device<Core<'_>>,
        this: core::pin::Pin<&UfshcdPciData<'bound>>,
    ) {
        // Not under the lock: its disks write their caches back.
        let host = this.host.lock().take();
        drop(host);
        let _ = this.hba.stop();
    }
}

kernel::module_pci_driver! {
    type: UfshcdPci,
    name: "ufshcd-pci",
    authors: ["Santosh Yaraganavi", "Vinayak Holikatti"],
    description: "UFS host controller PCI glue driver",
    license: "GPL",
}
