// SPDX-License-Identifier: GPL-2.0-only

// Copyright(c) 1999 - 2018 Intel Corporation.

// Translated in part from Linux 7.3.5's drivers/net/ethernet/intel/e1000e/netdev.c
// (GPL-2.0-only), onto kestrel-rfl.

//! The PCI driver: finds a card's variant, takes it over from the firmware
//! and gives the stack its interface.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use kernel::device::{self, Bound, Core};
use kernel::dma::{Device as _, DmaDevice, DmaMask};
use kernel::error::code::{EIO, ENODEV};
use kernel::io::Io;
use kernel::irq::{self, IrqRequest, IrqReturn};
use kernel::net::{ETH_ALEN, ETH_DATA_LEN, NAPI_POLL_WEIGHT, Napi, Registration};
use kernel::net::{is_valid_ether_addr, register_netdev};
use kernel::pci::{self, IrqType, IrqTypes};
use kernel::prelude::*;
use kernel::sync::SpinLock;
use kernel::sync::aref::ARef;

use super::hw::{
    Hw, INFO_82571, INFO_82572, INFO_82573, INFO_82574, INFO_82583, Info, MacType, Regs, flag,
    sleep_us,
};
use super::netdev::{Adapter, IntMode, Ops};
use super::regs::{REGISTERS_LEN, icr, nvm, reg};

/// `PCI_CAP_ID_EXP`, its link control register, and the bits there that
/// allow the link to sleep.
const CAP_ID_EXP: u8 = 0x10;
const EXP_LNKCTL: usize = 16;
const LNKCTL_ASPM_L0S: u16 = 1 << 0;
const LNKCTL_ASPM_L1: u16 = 1 << 1;

/// How long the test interrupt may take (`e1000_test_msi_interrupt`).
const MSI_TEST_US: i64 = 100_000;

/// The PCI driver.
pub struct E1000e;

const fn id(device: u32) -> pci::DeviceId {
    pci::DeviceId::from_id(pci::Vendor::INTEL, device)
}

kernel::pci_device_table!(
    PCI_TABLE,
    <E1000e as pci::Driver>::IdInfo,
    // The ones with copper ports.
    [
        (id(0x105e), &INFO_82571),
        (id(0x10a4), &INFO_82571),
        (id(0x10bc), &INFO_82571),
        (id(0x10d5), &INFO_82571),
        (id(0x107d), &INFO_82572),
        (id(0x10b9), &INFO_82572),
        (id(0x108b), &INFO_82573),
        (id(0x108c), &INFO_82573),
        (id(0x109a), &INFO_82573),
        (id(0x10d3), &INFO_82574),
        (id(0x10f6), &INFO_82574),
        (id(0x150c), &INFO_82583),
    ]
);

/// What a vector is for.
enum Handler {
    /// The only one.
    Every(Arc<Adapter>),
    Rx(Arc<Adapter>),
    Tx(Arc<Adapter>),
    Other(Arc<Adapter>),
    /// Notes that the interrupt came (`e1000_intr_msi_test`).
    Test(Arc<Regs>, Arc<AtomicBool>),
}

impl irq::Handler for Handler {
    fn handle(&self) -> IrqReturn {
        match self {
            Handler::Every(adapter) => adapter.interrupt(),
            Handler::Rx(adapter) => adapter.interrupt_rx(),
            Handler::Tx(adapter) => adapter.interrupt_tx(),
            Handler::Other(adapter) => adapter.interrupt_other(),
            Handler::Test(regs, came) => {
                if regs.read(reg::ICR) & icr::RXSEQ != 0 {
                    came.store(true, Ordering::Release);
                }
                IrqReturn::Handled
            }
        }
    }
}

type Irqs<'bound> = Vec<irq::Registration<'bound, Handler>>;

/// The driver's data for a bound card.
pub struct Card<'bound> {
    adapter: Arc<Adapter>,
    /// These three go in [`pci::Driver::unbind`], in this order.
    registration: SpinLock<Option<Registration>>,
    napi: SpinLock<Option<Napi>>,
    _irqs: Irqs<'bound>,
    _vectors: pci::IrqVectorRegistration<'bound>,
}

impl pci::Driver for E1000e {
    type IdInfo = &'static Info;
    type Data<'bound> = Card<'bound>;
    const ID_TABLE: pci::IdTable<&'static Info> = &PCI_TABLE;
    const ISOLATED: bool = true;

    fn probe<'bound>(
        pdev: &'bound pci::Device<Core<'_>>,
        info: Option<&'bound &'static Info>,
    ) -> impl PinInit<Card<'bound>, Error> + 'bound {
        kernel::init::pin_init_from_fn(move || probe(pdev, info.ok_or(ENODEV)?))
    }

    /// `e1000_shutdown`.
    fn shutdown<'bound>(_pdev: &'bound pci::Device<Core<'_>>, this: Pin<&Card<'bound>>) {
        this.remove();
    }

    /// `e1000_remove`.
    fn unbind<'bound>(_pdev: &'bound pci::Device<Core<'_>>, this: Pin<&Card<'bound>>) {
        this.remove();
    }
}

impl Card<'_> {
    fn remove(&self) {
        self.adapter.end_watchdog();
        // Out of the lock first: this stops the interface, which sleeps.
        let registration = self.registration.lock().take();
        drop(registration);
        let napi = self.napi.lock().take();
        drop(napi);
        self.adapter.attach(None, None);
        self.adapter.release();
    }
}

/// `__e1000e_disable_aspm`, for the card's end of the link; the other end
/// belongs to another driver.
fn disable_aspm(pdev: &pci::Device<Bound>, info: &Info) {
    // There is no L1 without L0s.
    let mut mask = 0;
    if info.flags & flag::DISABLE_ASPM_L1 != 0 {
        mask |= LNKCTL_ASPM_L1;
    }
    if info.flags & flag::DISABLE_ASPM_L0S != 0 {
        mask |= LNKCTL_ASPM_L0S | LNKCTL_ASPM_L1;
    }
    let Some(capability) = pdev.find_capability(CAP_ID_EXP) else {
        return;
    };
    let offset = usize::from(capability) + EXP_LNKCTL;
    let config = pdev.config_space();
    let control = config.read16(offset);
    if control & mask == 0 {
        return;
    }
    kernel::dev_info!(
        pdev,
        "Disabling ASPM {} {}\n",
        if control & mask & LNKCTL_ASPM_L0S != 0 {
            "L0s"
        } else {
            ""
        },
        if control & mask & LNKCTL_ASPM_L1 != 0 {
            "L1"
        } else {
            ""
        }
    );
    config.write16(control & !mask, offset);
}

/// Request the interrupt of `vector`.
fn request<'bound>(
    vectors: &pci::IrqVectorRegistration<'bound>,
    vector: usize,
    handler: Handler,
) -> Result<irq::Registration<'bound, Handler>> {
    let request: IrqRequest<'bound> = vectors.index(vector)?.into();
    let flags = if vectors.irq_type() == IrqType::Intx {
        irq::Flags::SHARED
    } else {
        irq::Flags::TRIGGER_NONE
    };
    irq::Registration::new(request, flags, c"e1000e", handler).__pinned_init()
}

/// `e1000_test_msi`: some chipsets lose this card's messages, so see
/// whether one arrives.
fn msi_arrives(vectors: &pci::IrqVectorRegistration<'_>, regs: &Arc<Regs>) -> Result<bool> {
    let came = Arc::new(AtomicBool::new(false));
    let handler = Handler::Test(regs.clone(), came.clone());
    let registration = request(vectors, 0, handler)?;
    regs.read(reg::ICR);
    regs.write(reg::IMS, icr::RXSEQ);
    regs.write(reg::ICS, icr::RXSEQ);
    regs.flush();
    sleep_us(MSI_TEST_US);
    regs.write(reg::IMC, !0);
    regs.flush();
    drop(registration);
    Ok(came.load(Ordering::Acquire))
}

/// `e1000e_set_interrupt_capability`, and the test.
fn interrupts<'bound>(
    pdev: &'bound pci::Device<Bound>,
    info: &Info,
    regs: &Arc<Regs>,
) -> Result<(pci::IrqVectorRegistration<'bound>, IntMode)> {
    if info.flags & flag::HAS_MSIX != 0 {
        let only = IrqTypes::default().with(IrqType::MsiX);
        if let Ok(vectors) = pdev.alloc_irq_vectors(3, 3, only) {
            return Ok((vectors, IntMode::MsiX));
        }
        kernel::dev_info!(
            pdev,
            "Failed to initialize MSI-X interrupts.  Falling back to MSI interrupts.\n"
        );
    }
    if let Ok(vectors) = pdev.alloc_irq_vectors(1, 1, IrqTypes::default().with(IrqType::Msi)) {
        if msi_arrives(&vectors, regs)? {
            return Ok((vectors, IntMode::Msi));
        }
        kernel::dev_info!(pdev, "MSI interrupt test failed, using legacy interrupt.\n");
    }
    let vectors = pdev.alloc_irq_vectors(1, 1, IrqTypes::default().with(IrqType::Intx))?;
    Ok((vectors, IntMode::Legacy))
}

/// A MAC address as Linux's `%pM` prints it.
struct Mac([u8; ETH_ALEN]);

impl kernel::fmt::Display for Mac {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let [a, b, c, d, e, g] = self.0;
        write!(f, "{a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{g:02x}")
    }
}

/// `e1000_eeprom_checks`.
fn eeprom_checks(hw: &Hw) {
    if hw.mac == MacType::M82573
        && let Ok(word) = hw.read_nvm(nvm::INIT_CONTROL2_REG)
        && word & 1 == 0
    {
        kernel::dev_warn!(&*hw.dev, "Warning: detected DSPD enabled in EEPROM\n");
    }
}

/// `e1000_probe`.
fn probe<'bound>(pdev: &'bound pci::Device<Core<'_>>, info: &'static Info) -> Result<Card<'bound>> {
    disable_aspm(pdev, info);
    pdev.enable_device_mem()?;
    pdev.dma_set_mask_and_coherent(DmaMask::new::<64>())?;
    pdev.set_master();
    let bound: &'bound pci::Device<Bound> = pdev;
    let dev: &device::Device<Bound> = bound.as_ref();
    let bar = bound.iomap_region(0, c"e1000e")?;
    let len = (&bar).size();
    if len < REGISTERS_LEN {
        kernel::dev_err!(dev, "only {} bytes of registers\n", len);
        return Err(ENODEV);
    }
    let regs = Arc::new(Regs::new(bar.into_devres()?));
    if regs.read(reg::STATUS) == !0 {
        return Err(ENODEV);
    }
    // The firmware, or this driver's last life, may have left them on.
    regs.write(reg::IMC, !0);
    if info.flags & flag::HAS_MSIX != 0 {
        regs.write(reg::EIAC_82574, 0);
    }
    regs.flush();

    let get_link_status = Arc::new(AtomicBool::new(true));
    let mut hw = Hw::new(regs.clone(), ARef::from(dev), info, get_link_status);
    hw.init_mac_params();
    hw.init_nvm_params();
    hw.init_phy_params()?;
    if hw.phy_reset_blocked() {
        kernel::dev_info!(dev, "PHY reset is blocked due to SOL/IDER session.\n");
    }
    // Before the NVM is read: from a state that is known.
    hw.reset_hw()?;
    if hw.validate_nvm_checksum().is_err() {
        kernel::dev_err!(dev, "The NVM Checksum Is Not Valid\n");
        return Err(EIO);
    }
    eeprom_checks(&hw);
    if hw.read_mac_addr().is_err() {
        kernel::dev_err!(dev, "NVM Read Error while reading MAC address\n");
    }
    if !is_valid_ether_addr(&hw.addr) {
        kernel::dev_err!(dev, "Invalid MAC Address: {}\n", Mac(hw.addr));
        return Err(EIO);
    }

    let (vectors, mode) = interrupts(bound, info, &regs)?;
    let addr = hw.addr;
    let (kind, phy) = (hw.mac as u32, hw.phy.kind as u32);
    let part = hw.read_pba_string();
    let adapter = Adapter::new(ARef::from(dev), DmaDevice::new(dev)?, hw, info, mode);
    // With AMT, the firmware keeps the card until the interface is up.
    adapter.first_reset();

    let mut irqs = Vec::new();
    let handlers: &[fn(Arc<Adapter>) -> Handler] = match mode {
        IntMode::MsiX => &[Handler::Rx, Handler::Tx, Handler::Other],
        IntMode::Msi | IntMode::Legacy => &[Handler::Every],
    };
    for (vector, handler) in handlers.iter().enumerate() {
        irqs.push(request(&vectors, vector, handler(adapter.clone()))?);
    }

    let napi = Napi::new("e1000e-napi", NAPI_POLL_WEIGHT, {
        let adapter = adapter.clone();
        Box::new(move |budget| adapter.poll(budget))
    })?;
    adapter.attach(None, Some(napi.scheduler()));
    let ops = Arc::new(Ops(adapter.clone()));
    let registration = register_netdev("eth%d", addr, ETH_DATA_LEN, ops)?;
    let netdev = registration.device().clone();
    let name = netdev.name();
    kernel::dev_info!(dev, "{}: (PCI Express) {}\n", name, Mac(addr));
    kernel::dev_info!(dev, "{}: Intel(R) PRO/1000 Network Connection\n", name);
    kernel::dev_info!(
        dev,
        "{}: MAC: {}, PHY: {}, PBA No: {}\n",
        name,
        kind,
        phy,
        part.as_deref().unwrap_or("Unknown")
    );
    adapter.attach(Some(netdev.clone()), Some(napi.scheduler()));
    Ok(Card {
        adapter,
        registration: SpinLock::__new(Some(registration)),
        napi: SpinLock::__new(Some(napi)),
        _irqs: irqs,
        _vectors: vectors,
    })
}
