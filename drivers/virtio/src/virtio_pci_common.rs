// SPDX-License-Identifier: GPL-2.0-only

// Copyright IBM Corp. 2007
// Copyright Red Hat, Inc. 2014
// Authors: Anthony Liguori, Rusty Russell, Michael S. Tsirkin.

// Translated from Linux 7.3.5's drivers/virtio/virtio_pci_common.c
// (GPL-2.0-or-later, used here under GPL-2.0), onto kestrel-rfl.

//! Virtio PCI driver: common functionality for all device versions.
//!
//! The PCI driver binds virtio functions, maps their structures
//! ([`ModernDevice`]) and registers each as a virtio device, whose
//! drivers then ask for queues ([`ConfigOps`](kernel::virtio::ConfigOps),
//! in `virtio_pci_modern`).
//!
//! Where Kestrel differs from Linux: the interrupt vectors are requested
//! when the function is bound, not when a driver asks for queues, because
//! a handler lives as long as the PCI binding and the queues are made by
//! the virtio driver's. The handlers find the queues through a table
//! that `find_vqs` fills and `del_vqs` empties. With MSI-X the
//! configuration vector is 0 and queue `n`'s is `n + 1` if the function
//! has that many, else all queues share vector 1; without MSI-X the
//! legacy pin serves everything, as Linux's last fallback.

use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::device::{self, Bound, Core};
use kernel::dma::DmaDevice;
use kernel::error::{Error, Result};
use kernel::init::PinInit;
use kernel::irq::{self, IrqRequest, IrqReturn};
use kernel::pci::{self, IrqType, IrqTypes};
use kernel::str::{CStr, CStrExt, CString};
use kernel::sync::SpinLock;
use kernel::sync::aref::ARef;
use kernel::virtio::{ConfigNotifier, Registration, Virtqueue};

use crate::virtio_pci_modern_dev::{ModernDevice, VIRTIO_PCI_ISR_CONFIG};

/// How the function interrupts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Vectors {
    /// MSI-X: one vector for configuration changes and one per queue.
    Each,
    /// MSI-X: one vector for configuration changes, one for all queues.
    Shared,
    /// The legacy pin, for everything.
    Intx,
    /// Not at all: queues work only without callbacks.
    None,
}

/// The MSI-X vector of configuration changes.
pub(crate) const VP_MSIX_CONFIG_VECTOR: u16 = 0;
/// The MSI-X vector all queues share, with [`Vectors::Shared`].
pub(crate) const VP_MSIX_VQ_VECTOR: u16 = 1;

/// Where configuration changes go: to the virtio device once it is
/// registered; one that came before is remembered.
struct ConfigSlot {
    notifier: Option<ConfigNotifier>,
    missed: bool,
}

/// What the transport keeps of a queue (Linux's
/// `struct virtio_pci_vq_info`).
pub(crate) struct VqInfo {
    pub(crate) vq: Virtqueue,
    /// Its MSI-X vector, or `VIRTIO_MSI_NO_VECTOR`.
    pub(crate) msix_vector: u16,
    /// It has a callback, for the handlers to run.
    pub(crate) callback: bool,
    /// It was taken from the device alone and not given back yet
    /// (Linux's `vq->reset`).
    pub(crate) reset: bool,
}

/// A bound virtio PCI function (Linux's `struct virtio_pci_device`).
pub struct VpDevice {
    pub(crate) mdev: ModernDevice,
    pub(crate) dev: ARef<device::Device>,
    pub(crate) name: CString,
    pub(crate) dma: DmaDevice,
    pub(crate) vectors: Vectors,
    /// The queues by index, for the interrupt handlers. A handler holds
    /// the lock while it runs a queue's callback, so taking it waits for
    /// running handlers.
    pub(crate) vqs: SpinLock<Vec<Option<Virtqueue>>>,
    /// Every queue the driver has, by index (Linux's `vp_dev->vqs`).
    /// Taken before [`vqs`](Self::vqs) where both are.
    pub(crate) info: SpinLock<Vec<Option<VqInfo>>>,
    config: SpinLock<ConfigSlot>,
}

impl VpDevice {
    /// Wait until no handler runs a callback or reports a change
    /// (`vp_synchronize_vectors`).
    pub(crate) fn synchronize_vectors(&self) {
        drop(self.vqs.lock());
        drop(self.config.lock());
    }

    /// Handle a configuration change: tell the driver if it wants to know
    /// (`vp_config_changed`).
    fn config_changed(&self) -> IrqReturn {
        let mut slot = self.config.lock();
        match &slot.notifier {
            Some(notifier) => notifier.config_changed(),
            None => slot.missed = true,
        }
        IrqReturn::Handled
    }

    /// Report changes to `notifier` from now on, and one that came
    /// before.
    fn set_notifier(&self, notifier: ConfigNotifier) {
        let mut slot = self.config.lock();
        if core::mem::take(&mut slot.missed) {
            notifier.config_changed();
        }
        slot.notifier = Some(notifier);
    }

    /// Queue `index`'s interrupt (`vring_interrupt` on its own vector).
    fn vring_interrupt_one(&self, index: usize) -> IrqReturn {
        match self.vqs.lock().get(index) {
            Some(Some(vq)) => vq.interrupt(),
            _ => IrqReturn::None,
        }
    }

    /// Notify all queues on an interrupt (`vp_vring_interrupt`).
    fn vring_interrupt(&self) -> IrqReturn {
        let mut ret = IrqReturn::None;
        for vq in self.vqs.lock().iter().flatten() {
            if vq.interrupt() == IrqReturn::Handled {
                ret = IrqReturn::Handled;
            }
        }
        ret
    }

    /// The legacy pin's interrupt (`vp_interrupt`). Reading the
    /// interrupt status also clears it, so it is read once.
    fn interrupt(&self) -> IrqReturn {
        // It is definitely not us if the status is not high.
        let isr = self.mdev.read_isr().unwrap_or(0);
        if isr == 0 {
            return IrqReturn::None;
        }
        if isr & VIRTIO_PCI_ISR_CONFIG != 0 {
            self.config_changed();
        }
        self.vring_interrupt();
        IrqReturn::Handled
    }
}

/// What a vector serves.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Config,
    Queue(usize),
    Queues,
    Intx,
}

/// The handler of one of the function's interrupt vectors.
struct VpHandler {
    vp: Arc<VpDevice>,
    kind: Kind,
}

impl irq::Handler for VpHandler {
    fn handle(&self) -> IrqReturn {
        match self.kind {
            Kind::Config => self.vp.config_changed(),
            Kind::Queue(index) => self.vp.vring_interrupt_one(index),
            Kind::Queues => self.vp.vring_interrupt(),
            Kind::Intx => self.vp.interrupt(),
        }
    }
}

/// What the PCI driver keeps for a bound function. The virtio device is
/// dropped first: its driver is unbound and the device reset while the
/// handlers still run.
pub struct VirtioPci<'bound> {
    _registration: Registration,
    _irqs: Vec<irq::Registration<'bound, VpHandler>>,
    vp: Arc<VpDevice>,
}

impl Drop for VirtioPci<'_> {
    fn drop(&mut self) {
        // The notifier holds the virtio device, which holds this one as
        // its operations: let go of it, or neither is ever freed, nor the
        // BARs they hold.
        self.vp.config.lock().notifier = None;
    }
}

/// The function's vectors, the best kind it has for `nvqs` queues
/// (Linux's fallbacks in `vp_find_vqs`).
fn alloc_vectors(
    pdev: &pci::Device<Bound>,
    nvqs: u16,
) -> (Vectors, Option<pci::IrqVectorRegistration<'_>>) {
    let wanted = 1 + u32::from(nvqs);
    let msix = IrqTypes::default().with(IrqType::MsiX);
    if let Ok(vectors) = pdev.alloc_irq_vectors(2, wanted.max(2), msix) {
        let kind = if vectors.len() as u32 >= wanted {
            Vectors::Each
        } else {
            Vectors::Shared
        };
        return (kind, Some(vectors));
    }
    let intx = IrqTypes::default().with(IrqType::Intx);
    match pdev.alloc_irq_vectors(1, 1, intx) {
        Ok(vectors) => (Vectors::Intx, Some(vectors)),
        Err(_) => (Vectors::None, None),
    }
}

/// The PCI driver.
pub struct VirtioPciDriver;

kernel::pci_device_table!(
    PCI_TABLE,
    <VirtioPciDriver as pci::Driver>::IdInfo,
    // Every Red Hat/Qumranet function; the probe leaves the ones that are
    // not virtio devices.
    [(pci::DeviceId::from_id(pci::Vendor::REDHAT_QUMRANET, !0), ())]
);

impl pci::Driver for VirtioPciDriver {
    type IdInfo = ();
    type Data<'bound> = VirtioPci<'bound>;
    const ID_TABLE: pci::IdTable<()> = &PCI_TABLE;
    const ISOLATED: bool = true;

    fn probe<'bound>(
        pdev: &'bound pci::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<VirtioPci<'bound>, Error> + 'bound {
        kernel::init::pin_init_from_fn(move || {
            pdev.enable_device_mem()?;
            let mdev = ModernDevice::probe(pdev)?;
            pdev.set_master();
            let bound: &'bound pci::Device<Bound> = pdev;
            let dev: &device::Device<Bound> = bound.as_ref();
            let id = mdev.id;
            let nvqs = mdev.get_num_queues();
            let (vectors, allocated) = alloc_vectors(bound, nvqs);
            if vectors == Vectors::None {
                kernel::dev_warn!(dev, "virtio_pci: no interrupt\n");
            }
            let vp = Arc::new(VpDevice {
                mdev,
                dev: ARef::from(dev),
                name: dev.name().to_cstring()?,
                dma: DmaDevice::new(dev)?,
                vectors,
                vqs: SpinLock::__new(Vec::new()),
                info: SpinLock::__new(Vec::new()),
                config: SpinLock::__new(ConfigSlot {
                    notifier: None,
                    missed: false,
                }),
            });
            let mut irqs = Vec::new();
            if let Some(allocated) = &allocated {
                let mut request = |entry: u16, kind: Kind, name: &'static CStr| -> Result {
                    let request: IrqRequest<'bound> = allocated.index(usize::from(entry))?.into();
                    let flags = if kind == Kind::Intx {
                        irq::Flags::SHARED
                    } else {
                        irq::Flags::TRIGGER_NONE
                    };
                    let handler = VpHandler {
                        vp: vp.clone(),
                        kind,
                    };
                    irqs.push(
                        irq::Registration::new(request, flags, name, handler).__pinned_init()?,
                    );
                    Ok(())
                };
                match vectors {
                    Vectors::Each => {
                        request(VP_MSIX_CONFIG_VECTOR, Kind::Config, c"virtio-pci-config")?;
                        for index in 0..nvqs {
                            request(
                                index + 1,
                                Kind::Queue(usize::from(index)),
                                c"virtio-pci-virtqueue",
                            )?;
                        }
                    }
                    Vectors::Shared => {
                        request(VP_MSIX_CONFIG_VECTOR, Kind::Config, c"virtio-pci-config")?;
                        request(VP_MSIX_VQ_VECTOR, Kind::Queues, c"virtio-pci-virtqueues")?;
                    }
                    Vectors::Intx => request(0, Kind::Intx, c"virtio-pci")?,
                    Vectors::None => {}
                }
            }
            let registration = Registration::add(dev, id, vp.clone())?;
            vp.set_notifier(registration.notifier());
            Ok(VirtioPci {
                _registration: registration,
                _irqs: irqs,
                vp,
            })
        })
    }
}

kernel::module_pci_driver! {
    type: VirtioPciDriver,
    name: "virtio-pci",
    author: "Anthony Liguori <aliguori@us.ibm.com>",
    description: "virtio-pci",
    license: "GPL",
}
