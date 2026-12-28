// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2011-2014, Intel Corporation.

// Translated in part from Linux 7.3.5's drivers/nvme/host/pci.c
// (GPL-2.0-only), onto kestrel-rfl.

//! The PCI driver: brings a controller up with a queue for each CPU.
//!
//! With MSI-X, vector 0 is the admin queue's and vector `n` that of queue
//! `n`. A function with a single interrupt has one handler look at every
//! queue.

use alloc::boxed::Box;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use kernel::device::{self, Bound, Core};
use kernel::dma::{BufferPool, Device as _, DmaDevice, DmaMask};
use kernel::error::code::ENODEV;
use kernel::ida::Ida;
use kernel::irq::{self, IrqRequest, IrqReturn};
use kernel::pci::{self, IrqType, IrqTypes};
use kernel::prelude::*;
use kernel::sync::SpinLock;
use kernel::sync::aref::ARef;
use kernel::workqueue::Work;

use crate::admin::{AQ_DEPTH, Admin, Failure};
use crate::ctrl::{self, Ctrl, Description, quirk};
use crate::io::{Host, IoQueue};
use crate::queue::{Queue, Registers, Shadow};
use crate::spec::{Command, IdCtrl, admin_op, aer, cap, feature, queue_flag, reg};

/// The most entries of a queue the driver asks for (`io_queue_depth`).
const IO_QUEUE_DEPTH: u32 = 1024;

/// The numbers of controllers (`nvme_instance_ida`).
static INSTANCES: Ida = Ida::new();

/// Controllers whose quirks concern this driver, by vendor and device
/// (`nvme_id_table`).
const QUIRKS: &[(u16, u16, u32)] = &[
    // Intel 750/P3500/P3600/P3700, P3520, 600P/P3100.
    (0x8086, 0x0953, quirk::DEALLOCATE_ZEROES),
    (0x8086, 0x0a53, quirk::DEALLOCATE_ZEROES),
    (
        0x8086,
        0xf1a5,
        quirk::MEDIUM_PRIO_SQ | quirk::DISABLE_WRITE_ZEROES,
    ),
    // QEMU's older controller.
    (
        0x8086,
        0x5845,
        quirk::IDENTIFY_CNS | quirk::DISABLE_WRITE_ZEROES,
    ),
    // Silicon Motion, Seagate Nytro, HGST, WDC SN200, Memblaze Pblaze4 and 5.
    (0x126f, 0x2263, quirk::NO_NS_DESC_LIST),
    (
        0x1bb1,
        0x0100,
        quirk::DELAY_BEFORE_CHK_RDY | quirk::NO_NS_DESC_LIST,
    ),
    (0x1c58, 0x0003, quirk::DELAY_BEFORE_CHK_RDY),
    (0x1c58, 0x0023, quirk::DELAY_BEFORE_CHK_RDY),
    (0x1c5f, 0x0540, quirk::DELAY_BEFORE_CHK_RDY),
    (0x1c5f, 0x0555, quirk::NO_NS_DESC_LIST),
    // Samsung PM1725 and PM1725a.
    (0x144d, 0xa821, quirk::DELAY_BEFORE_CHK_RDY),
    (
        0x144d,
        0xa822,
        quirk::DELAY_BEFORE_CHK_RDY | quirk::DISABLE_WRITE_ZEROES,
    ),
    // Sandisk SN530, SN550.
    (0x15b7, 0x5008, quirk::BROKEN_MSI),
    (0x15b7, 0x5009, quirk::BROKEN_MSI),
    // Phison E19, E21.
    (0x1987, 0x5019, quirk::DISABLE_WRITE_ZEROES),
    (0x1987, 0x5021, quirk::DISABLE_WRITE_ZEROES),
    // Lexar 256 GB.
    (0x1b4b, 0x1092, quirk::NO_NS_DESC_LIST),
    // SK Hynix PC400, BC901; Sandisk Skyhawk; SPCC.
    (0x1c5c, 0x1504, quirk::DISABLE_WRITE_ZEROES),
    (0x1c5c, 0x1d59, quirk::DISABLE_WRITE_ZEROES),
    (0x15b7, 0x2001, quirk::DISABLE_WRITE_ZEROES),
    (0x1d97, 0x2263, quirk::DISABLE_WRITE_ZEROES),
    // Samsung PM9B1, MZALQ256HBJD.
    (0x144d, 0xa80b, quirk::DISABLE_WRITE_ZEROES),
    (0x144d, 0xa809, quirk::DISABLE_WRITE_ZEROES),
    // UMIS.
    (0x1cc4, 0x6303, quirk::DISABLE_WRITE_ZEROES),
    (0x1cc4, 0x6302, quirk::DISABLE_WRITE_ZEROES),
    // Kingston.
    (0x2646, 0x5018, quirk::DISABLE_WRITE_ZEROES),
    (0x2646, 0x5016, quirk::DISABLE_WRITE_ZEROES),
    (0x2646, 0x501a, quirk::DISABLE_WRITE_ZEROES),
    (0x2646, 0x501b, quirk::DISABLE_WRITE_ZEROES),
    (0x2646, 0x501e, quirk::DISABLE_WRITE_ZEROES),
    (0x2646, 0x502f, quirk::DISABLE_WRITE_ZEROES),
    // Amazon.
    (0x1d0f, 0x0061, quirk::DMA_ADDRESS_BITS_48),
    (0x1d0f, 0x0065, quirk::DMA_ADDRESS_BITS_48),
    (0x1d0f, 0x8061, quirk::DMA_ADDRESS_BITS_48),
    (0x1d0f, 0xcd00, quirk::DMA_ADDRESS_BITS_48),
    (0x1d0f, 0xcd01, quirk::DMA_ADDRESS_BITS_48),
    (0x1d0f, 0xcd02, quirk::DMA_ADDRESS_BITS_48),
];

/// The queues a handler that has the only interrupt looks at.
type Every = Arc<SpinLock<Vec<Arc<IoQueue>>>>;

/// What a vector serves.
enum Handler {
    Admin(Arc<Admin>),
    Queue(Arc<IoQueue>),
    Every(Arc<Admin>, Every),
}

impl irq::Handler for Handler {
    fn handle(&self) -> IrqReturn {
        let found = match self {
            Handler::Admin(admin) => admin.poll(),
            Handler::Queue(queue) => queue.poll(),
            Handler::Every(admin, queues) => {
                let queues = queues.lock().clone();
                queues
                    .iter()
                    .fold(admin.poll(), |found, queue| queue.poll() | found)
            }
        };
        if found {
            IrqReturn::Handled
        } else {
            IrqReturn::None
        }
    }
}

/// A number of a controller, given back when it goes.
struct Instance(u32);

impl Drop for Instance {
    fn drop(&mut self) {
        INSTANCES.free(self.0);
    }
}

/// What the driver keeps for a bound function.
pub struct Nvme<'bound> {
    /// Finds the namespaces again when the controller says they changed.
    rescan: Arc<Work>,
    ctrl: Arc<Ctrl>,
    registers: Arc<Registers>,
    /// The controller was shut down.
    down: AtomicBool,
    // The handlers go before the queues they look at.
    _irqs: Vec<irq::Registration<'bound, Handler>>,
    _instance: Instance,
}

/// The PCI driver.
pub struct NvmeDriver;

kernel::pci_device_table!(
    PCI_TABLE,
    <NvmeDriver as pci::Driver>::IdInfo,
    // `PCI_CLASS_STORAGE_EXPRESS`.
    [(pci::DeviceId::from_class(0x01_0802, 0xff_ffff), ())]
);

impl pci::Driver for NvmeDriver {
    type IdInfo = ();
    type Data<'bound> = Nvme<'bound>;
    const ID_TABLE: pci::IdTable<()> = &PCI_TABLE;
    const ISOLATED: bool = true;

    fn probe<'bound>(
        pdev: &'bound pci::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<Nvme<'bound>, Error> + 'bound {
        kernel::init::pin_init_from_fn(move || probe(pdev))
    }

    /// `nvme_shutdown`: a disk that is not told first may take long to
    /// start the next time, and counts it as an unsafe shutdown.
    fn shutdown<'bound>(_pdev: &'bound pci::Device<Core<'_>>, this: Pin<&Nvme<'bound>>) {
        this.ctrl.admin.stop_listening();
        this.rescan.disable_sync();
        this.disable();
    }

    /// `nvme_remove`.
    fn unbind<'bound>(_pdev: &'bound pci::Device<Core<'_>>, this: Pin<&Nvme<'bound>>) {
        this.ctrl.admin.stop_listening();
        this.rescan.disable_sync();
        // No new requests from here on.
        this.ctrl.remove_namespaces();
        this.disable();
    }
}

impl Nvme<'_> {
    /// `nvme_dev_disable`, for good.
    fn disable(&self) {
        if self.down.swap(true, Ordering::SeqCst) {
            return;
        }
        let admin = &self.ctrl.admin;
        // The controller ends the commands of a queue it deletes.
        for opcode in [admin_op::DELETE_SQ, admin_op::DELETE_CQ] {
            for queue in &self.ctrl.queues {
                queue.set_enabled(false);
                let command = Command::delete_queue(opcode, queue.queue().qid());
                if let Err(failure) = admin.command(command) {
                    kernel::dev_warn!(
                        admin.dev(),
                        "queue {} is not deleted: {:?}\n",
                        queue.queue().qid(),
                        failure
                    );
                }
            }
            // What the interrupt handler has not seen yet.
            for queue in &self.ctrl.queues {
                queue.poll();
            }
        }
        // It says itself if that fails.
        let _ = ctrl::shutdown(
            admin.dev(),
            &self.registers,
            self.ctrl.description.shutdown_seconds(),
        );
    }
}

/// The interrupt vectors of a function, and who they go to.
struct Vectors<'bound> {
    allocated: pci::IrqVectorRegistration<'bound>,
    irqs: Vec<irq::Registration<'bound, Handler>>,
}

impl<'bound> Vectors<'bound> {
    /// One for the admin queue and one for each CPU, or as many as there
    /// are (`nvme_setup_irqs`).
    fn new(pdev: &'bound pci::Device<Bound>, quirks: u32) -> Result<Vectors<'bound>> {
        let mut kinds = IrqTypes::default().with(IrqType::MsiX).with(IrqType::Intx);
        if quirks & quirk::BROKEN_MSI == 0 {
            kinds = kinds.with(IrqType::Msi);
        }
        Ok(Vectors {
            allocated: pdev.alloc_irq_vectors(1, 1 + kernel::cpu::nr_cpu_ids(), kinds)?,
            irqs: Vec::new(),
        })
    }

    /// `queue_request_irq`.
    fn request(&mut self, vector: usize, handler: Handler) -> Result {
        let request: IrqRequest<'bound> = self.allocated.index(vector)?.into();
        let flags = if self.allocated.irq_type() == IrqType::Intx {
            irq::Flags::SHARED
        } else {
            irq::Flags::TRIGGER_NONE
        };
        let registration = irq::Registration::new(request, flags, c"nvme", handler);
        self.irqs.push(registration.__pinned_init()?);
        Ok(())
    }
}

/// `nvme_probe`.
fn probe<'bound>(pdev: &'bound pci::Device<Core<'_>>) -> Result<Nvme<'bound>> {
    let quirks = QUIRKS
        .iter()
        .find(|(vendor, device, _)| {
            (*vendor, *device) == (pdev.vendor_id().as_raw(), pdev.device_id())
        })
        .map_or(0, |(_, _, quirks)| *quirks);
    pdev.enable_device_mem()?;
    pdev.dma_set_mask_and_coherent(if quirks & quirk::DMA_ADDRESS_BITS_48 != 0 {
        DmaMask::new::<48>()
    } else {
        DmaMask::new::<64>()
    })?;
    pdev.set_master();
    let bound: &'bound pci::Device<Bound> = pdev;
    let dev: &device::Device<Bound> = bound.as_ref();
    let bar = bound.iomap_region(0, c"nvme")?;
    let registers = Arc::new(Registers::new(bar.into_devres()?));
    let dma = DmaDevice::new(dev)?;
    let instance = Instance(INSTANCES.alloc()?);
    if registers.read32(reg::CSTS)? == !0 {
        return Err(ENODEV);
    }

    // `nvme_pci_configure_admin_queue`. The controller may be running, for
    // the firmware or for this driver's last life.
    let capabilities = registers.read64(reg::CAP)?;
    let stride = 1usize << cap::stride(capabilities);
    // The doorbells of the admin queue and one more.
    let room = registers.len().saturating_sub(reg::DBS) / (8 * stride);
    if room < 2 {
        kernel::dev_err!(dev, "only {} bytes of registers\n", registers.len());
        return Err(ENODEV);
    }
    ctrl::disable(dev, &registers, quirks)?;
    let queue = Queue::new(&registers, &dma, 0, AQ_DEPTH, stride)?;
    let attributes = u32::from(AQ_DEPTH - 1);
    registers.write32(reg::AQA, attributes << 16 | attributes)?;
    registers.write64(reg::ASQ, queue.sq_address())?;
    registers.write64(reg::ACQ, queue.cq_address())?;
    let admin = Arc::new(Admin::new(ARef::from(dev), dma.clone(), queue));
    ctrl::enable(dev, &registers)?;

    let mut vectors = Vectors::new(bound, quirks)?;
    let every: Every = Arc::new(SpinLock::__new(Vec::new()));
    let single = vectors.allocated.len() == 1;
    vectors.request(
        0,
        if single {
            Handler::Every(admin.clone(), every.clone())
        } else {
            Handler::Admin(admin.clone())
        },
    )?;

    let description = Description::read(&admin, &registers, quirks)?;
    let host = Arc::new(Host {
        dev: ARef::from(dev),
        dma: dma.clone(),
        pool: BufferPool::new(),
        sgls: description.id.has_sgls(),
    });

    // `nvme_setup_io_queues`.
    let wanted = set_queue_count(&admin, kernel::cpu::nr_cpu_ids())?;
    let most = if single {
        1
    } else {
        vectors.allocated.len() as u32 - 1
    };
    let count = wanted.min(most).min(room as u32 - 1) as u16;
    let depth = (cap::mqes(capabilities) + 1).clamp(2, IO_QUEUE_DEPTH) as u16;
    let mut queues: Vec<Arc<IoQueue>> = Vec::new();
    for qid in 1..=count {
        let queue = Queue::new(&registers, &dma, qid, depth, stride)?;
        let queue = Arc::new(IoQueue::new(queue, host.clone()));
        let vector = if single { 0 } else { qid };
        if let Err(failure) = create_queue(&admin, queue.queue(), vector, quirks) {
            // It works with fewer.
            kernel::dev_warn!(dev, "queue {} is not created: {:?}\n", qid, failure);
            break;
        }
        if single {
            every.lock().push(queue.clone());
        } else {
            vectors.request(usize::from(vector), Handler::Queue(queue.clone()))?;
        }
        queues.push(queue);
    }
    if queues.is_empty() {
        kernel::dev_warn!(dev, "IO queues not created\n");
    }
    if description.id.oacs & IdCtrl::OACS_DBBUF != 0
        && let Err(error) = set_shadow(&admin, &dma, &queues, stride)
    {
        kernel::dev_warn!(dev, "unable to set dbbuf: {:?}\n", error);
    }
    for queue in &queues {
        queue.set_enabled(true);
    }
    kernel::dev_info!(dev, "{}/0/0 default/read/poll queues\n", queues.len());

    let events = description.id.oaes & aer::CFG_NS_ATTR;
    let ctrl = Arc::new(Ctrl::new(
        instance.0,
        admin.clone(),
        description,
        host,
        queues,
    )?);
    let weak: Weak<Ctrl> = Arc::downgrade(&ctrl);
    let rescan = Arc::new(Work::new(move || {
        if let Some(ctrl) = weak.upgrade() {
            kernel::dev_info!(ctrl.admin.dev(), "rescanning namespaces.\n");
            ctrl.clear_changed();
            ctrl.scan();
        }
    }));
    let nvme = Nvme {
        rescan,
        ctrl,
        registers,
        down: AtomicBool::new(false),
        _irqs: vectors.irqs,
        _instance: instance,
    };
    // Before the scan, so that no change is missed. Without the events the
    // disks are those there are now.
    if events != 0
        && let Err(error) = listen(&nvme, events)
    {
        kernel::dev_warn!(dev, "Failed to configure AEN: {:?}\n", error);
    }
    nvme.ctrl.scan();
    Ok(nvme)
}

/// `nvme_set_queue_count`: ask for `count` queues; how many there are.
fn set_queue_count(admin: &Admin, count: u32) -> Result<u32> {
    let value = (count - 1) | (count - 1) << 16;
    match admin.command(Command::set_features(feature::NUM_QUEUES, value)) {
        Ok(result) => Ok(count.min((result & 0xffff).min(result >> 16) + 1)),
        Err(Failure::Status(status)) => {
            kernel::dev_err!(admin.dev(), "Could not set queue count ({:#x})\n", status.0);
            Ok(0)
        }
        Err(Failure::Host(error)) => Err(error),
    }
}

/// `nvme_create_queue`.
fn create_queue(admin: &Admin, queue: &Queue, vector: u16, quirks: u32) -> Result<(), Failure> {
    let (qid, depth) = (queue.qid(), queue.depth());
    admin.command(Command::create_cq(qid, depth, queue.cq_address(), vector))?;
    let priority = if quirks & quirk::MEDIUM_PRIO_SQ != 0 {
        queue_flag::SQ_PRIO_MEDIUM
    } else {
        0
    };
    let create = Command::create_sq(qid, depth, queue.sq_address(), priority);
    if let Err(failure) = admin.command(create) {
        admin.command(Command::delete_queue(admin_op::DELETE_CQ, qid))?;
        return Err(failure);
    }
    Ok(())
}

/// `nvme_dbbuf_set`: have the controller read `queues`' doorbells from
/// memory.
fn set_shadow(admin: &Admin, dma: &DmaDevice, queues: &[Arc<IoQueue>], stride: usize) -> Result {
    let Some(last) = queues.last() else {
        return Ok(());
    };
    let shadow = Arc::new(Shadow::new(dma, last.queue().qid(), stride)?);
    let mut command = Command::new(admin_op::DBBUF, 0);
    command.set_prps(shadow.doorbells.dma_address(), shadow.events.dma_address());
    admin.command(command)?;
    for queue in queues {
        queue.queue().set_shadow(&shadow);
    }
    Ok(())
}

/// `nvme_enable_aen`: scan again when the namespaces change.
fn listen(nvme: &Nvme<'_>, events: u32) -> Result {
    let admin = &nvme.ctrl.admin;
    admin.command(Command::set_features(feature::ASYNC_EVENT, events))?;
    let rescan = Arc::downgrade(&nvme.rescan);
    admin.listen(Box::new(move |result| {
        if result & 7 == aer::NOTICE
            && result >> 8 & 0xff == aer::NOTICE_NS_CHANGED
            && let Some(rescan) = rescan.upgrade()
        {
            rescan.schedule();
        }
    }))
}

kernel::module_pci_driver! {
    type: NvmeDriver,
    name: "nvme",
    author: "Matthew Wilcox <willy@linux.intel.com>",
    description: "NVMe host PCIe transport driver",
    license: "GPL",
}
