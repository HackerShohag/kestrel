// SPDX-License-Identifier: GPL-2.0-only

// Copyright (C) 2008, 2009 Provigent Ltd.
// Author: Baruch Siach <baruch@tkos.co.il>

// Translated from Linux 7.3.5's drivers/gpio/gpio-pl061.c (GPL-2.0), onto
// kestrel-rfl.

//! Driver for the ARM PrimeCell(tm) General Purpose Input/Output (PL061).
//!
//! Data sheet: ARM DDI 0190B, September 2000
//!
//! QEMU's `virt` machine has one, with its power button (a `gpio-keys`
//! button) on line 3.
//!
//! Differences from the C driver: Linux binds it as an AMBA device, by
//! the peripheral ID in its registers; here it is a platform device
//! matched by `arm,pl061`, and probe does what Linux's AMBA bus does
//! before the driver's probe, as `rtc-pl031` does: it enables the bus
//! clock (`apb_pclk`) and checks the peripheral ID against the same
//! table. The interrupts of the lines are a domain of the driver's own
//! (what gpiolib's irqchip helpers make in Linux), and the parent
//! interrupt's handler runs them, as Linux's chained handler does.
//! Without a parent interrupt the chip has no interrupts, where Linux
//! registers an irqchip that never fires. There is no suspend (the
//! registers saved and restored) and no wake-up (`irq_set_wake`).

use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;

use kernel::device::Core;
use kernel::gpio::{self, Direction, GpioChip, GpioChipOps, GpioDevice};
use kernel::io::Io;
use kernel::io::mem::DevresIoMem;
use kernel::irq::domain::{
    self, IRQ_TYPE_EDGE_BOTH, IRQ_TYPE_EDGE_RISING, IRQ_TYPE_LEVEL_HIGH, IRQ_TYPE_LEVEL_MASK,
    IrqChip, IrqDomain, Xlate,
};
use kernel::irq::{self, IrqReturn};
use kernel::of;
use kernel::platform;
use kernel::prelude::*;
use kernel::str::CString;
use kernel::sync::SpinLock;

const GPIODIR: usize = 0x400;
const GPIOIS: usize = 0x404;
const GPIOIBE: usize = 0x408;
const GPIOIEV: usize = 0x40C;
const GPIOIE: usize = 0x410;
#[allow(dead_code)]
const GPIORIS: usize = 0x414;
const GPIOMIS: usize = 0x418;
const GPIOIC: usize = 0x41C;

const PL061_GPIO_NR: u32 = 8;

/// The register window an AMBA device decodes.
const SIZE: usize = 0x1000;

/// PrimeCell peripheral identification registers.
const PERIPH_ID: usize = 0xfe0;

/// Linux's `pl061_ids`: the peripheral ID and the bits of it that count.
const PL061_IDS: [(u32, u32); 1] = [(0x0004_1061, 0x000f_ffff)];

/// The bit of line `offset` in the 8-bit registers.
fn bit(offset: u32) -> u8 {
    1 << (offset % PL061_GPIO_NR)
}

/// The data register through which only line `offset` is read and
/// written: the address bits [9:2] mask the access.
fn data(offset: u32) -> usize {
    1 << (offset % PL061_GPIO_NR + 2)
}

/// Linux's `struct pl061`.
struct Pl061 {
    lock: SpinLock<()>,
    base: DevresIoMem<SIZE>,
    /// The device's name, for messages.
    label: CString,
    /// The interrupt domain and the GPIO chip, which hold the controller
    /// as their operations: weak, or neither would ever be freed.
    domain: SpinLock<Option<Weak<IrqDomain>>>,
    gdev: SpinLock<Option<Weak<GpioDevice>>>,
}

impl Pl061 {
    /// `readb`; the registers are gone once the driver is unbound.
    fn readb(&self, offset: usize) -> Result<u8> {
        let base = self.base.try_access().ok_or(ENXIO)?;
        Ok((&*base).read8(offset))
    }

    /// `writeb`.
    fn writeb(&self, value: u8, offset: usize) -> Result {
        let base = self.base.try_access().ok_or(ENXIO)?;
        (&*base).write8(value, offset);
        Ok(())
    }

    fn domain(&self) -> Option<Arc<IrqDomain>> {
        self.domain.lock().as_ref().and_then(Weak::upgrade)
    }

    fn gdev(&self) -> Option<Arc<GpioDevice>> {
        self.gdev.lock().as_ref().and_then(Weak::upgrade)
    }

    /// Change the bits `mask` of register `offset` to `value`, under the
    /// lock.
    fn update(&self, offset: usize, mask: u8, set: bool) -> Result {
        let _guard = self.lock.lock();
        let value = self.readb(offset)?;
        self.writeb(if set { value | mask } else { value & !mask }, offset)
    }
}

impl GpioChipOps for Pl061 {
    fn get_direction(&self, offset: u32) -> Result<Direction> {
        if self.readb(GPIODIR)? & bit(offset) != 0 {
            return Ok(Direction::Out);
        }
        Ok(Direction::In)
    }

    fn direction_input(&self, offset: u32) -> Result {
        self.update(GPIODIR, bit(offset), false)
    }

    fn direction_output(&self, offset: u32, value: bool) -> Result {
        let _guard = self.lock.lock();
        let level = if value { bit(offset) } else { 0 };
        self.writeb(level, data(offset))?;
        let gpiodir = self.readb(GPIODIR)? | bit(offset);
        self.writeb(gpiodir, GPIODIR)?;
        // gpio value is set again, because pl061 doesn't allow to set
        // value of a gpio pin before configuring it in OUT mode.
        self.writeb(level, data(offset))
    }

    fn get(&self, offset: u32) -> Result<bool> {
        Ok(self.readb(data(offset))? != 0)
    }

    fn set(&self, offset: u32, value: bool) -> Result {
        self.writeb(if value { bit(offset) } else { 0 }, data(offset))
    }

    /// `gpiochip_to_irq`.
    fn to_irq(&self, offset: u32) -> Result<u32> {
        let domain = self.domain().ok_or(ENXIO)?;
        domain.create_mapping(offset, domain::IRQ_TYPE_NONE)
    }
}

impl IrqChip for Pl061 {
    fn irq_mask(&self, hwirq: u32) {
        let _ = self.update(GPIOIE, bit(hwirq), false);
    }

    fn irq_unmask(&self, hwirq: u32) {
        let _ = self.update(GPIOIE, bit(hwirq), true);
    }

    /// Acknowledge an edge interrupt in the interrupt-clear register.
    /// Level interrupts go away when the level signal goes away.
    fn irq_ack(&self, hwirq: u32) {
        let _guard = self.lock.lock();
        let _ = self.writeb(bit(hwirq), GPIOIC);
    }

    fn irq_set_type(&self, offset: u32, trigger: u32) -> Result {
        let label = &self.label;
        if offset >= PL061_GPIO_NR {
            return Err(EINVAL);
        }
        let bit = bit(offset);
        if trigger & IRQ_TYPE_LEVEL_MASK != 0 && trigger & IRQ_TYPE_EDGE_BOTH != 0 {
            pr_err!(
                "{}: trying to configure line {} for both level and edge detection, choose one!\n",
                label,
                offset
            );
            return Err(EINVAL);
        }

        let _guard = self.lock.lock();
        let mut gpioiev = self.readb(GPIOIEV)?;
        let mut gpiois = self.readb(GPIOIS)?;
        let mut gpioibe = self.readb(GPIOIBE)?;

        if trigger & IRQ_TYPE_LEVEL_MASK != 0 {
            let polarity = trigger & IRQ_TYPE_LEVEL_HIGH != 0;
            // Disable edge detection.
            gpioibe &= !bit;
            // Enable level detection.
            gpiois |= bit;
            // Select polarity.
            if polarity {
                gpioiev |= bit;
            } else {
                gpioiev &= !bit;
            }
            pr_debug!(
                "{}: line {}: IRQ on {} level\n",
                label,
                offset,
                if polarity { "HIGH" } else { "LOW" }
            );
        } else if trigger & IRQ_TYPE_EDGE_BOTH == IRQ_TYPE_EDGE_BOTH {
            // Disable level detection.
            gpiois &= !bit;
            // Select both edges, setting this makes GPIOEV be ignored.
            gpioibe |= bit;
            pr_debug!("{}: line {}: IRQ on both edges\n", label, offset);
        } else if trigger & IRQ_TYPE_EDGE_BOTH != 0 {
            let rising = trigger & IRQ_TYPE_EDGE_RISING != 0;
            // Disable level detection.
            gpiois &= !bit;
            // Clear detection on both edges.
            gpioibe &= !bit;
            // Select edge.
            if rising {
                gpioiev |= bit;
            } else {
                gpioiev &= !bit;
            }
            pr_debug!(
                "{}: line {}: IRQ on {} edge\n",
                label,
                offset,
                if rising { "RISING" } else { "FALLING" }
            );
        } else {
            // No trigger: disable everything.
            gpiois &= !bit;
            gpioibe &= !bit;
            gpioiev &= !bit;
            pr_warn!("{}: no trigger selected for line {}\n", label, offset);
        }

        self.writeb(gpiois, GPIOIS)?;
        self.writeb(gpioibe, GPIOIBE)?;
        self.writeb(gpioiev, GPIOIEV)
    }

    /// `gpiochip_reqres_irq`: the line stays an input while it is an
    /// interrupt.
    fn irq_request_resources(&self, hwirq: u32) -> Result {
        let gdev = self.gdev().ok_or(ENODEV)?;
        gdev.lock_as_irq(hwirq).inspect_err(|_| {
            pr_err!("{}: unable to lock HW IRQ {} for IRQ\n", self.label, hwirq);
        })
    }

    /// `gpiochip_relres_irq`.
    fn irq_release_resources(&self, hwirq: u32) {
        if let Some(gdev) = self.gdev() {
            gdev.unlock_as_irq(hwirq);
        }
    }
}

/// The parent interrupt, Linux's `pl061_irq_handler`.
struct Pl061Irq(Arc<Pl061>);

impl irq::Handler for Pl061Irq {
    fn handle(&self) -> IrqReturn {
        let pl061 = &self.0;
        let Some(domain) = pl061.domain() else {
            return IrqReturn::None;
        };
        let pending = pl061.readb(GPIOMIS).unwrap_or(0);
        for offset in 0..PL061_GPIO_NR {
            if pending & bit(offset) != 0 {
                domain.handle(offset);
            }
        }
        if pending == 0 {
            IrqReturn::None
        } else {
            IrqReturn::Handled
        }
    }
}

/// What a bound PL061 keeps: dropped in this order.
struct Pl061Data<'bound> {
    _irq: Option<irq::Registration<'bound, Pl061Irq>>,
    _gpio: gpio::Registration,
    _domain: Option<domain::Registration>,
    /// The AMBA bus clock, enabled while bound.
    _pclk: kernel::clk::OptionalClk,
}

/// `pl061_probe`.
fn pl061_probe<'bound>(adev: &'bound platform::Device<Core<'_>>) -> Result<Pl061Data<'bound>> {
    let dev = adev.as_ref();
    let node = dev.fwnode().ok_or(ENODEV)?.clone();
    // The AMBA bus's part (amba_get_enable_pclk, then the ID match).
    let pclk = kernel::clk::OptionalClk::get(dev, Some(c"apb_pclk"))?;
    pclk.prepare_enable()?;
    let base = adev
        .io_request_by_index(0)
        .ok_or(ENODEV)?
        .iomap_sized::<SIZE>()?;
    let periphid = (0..4).fold(0u32, |id, index| {
        id | (base.read32(PERIPH_ID + 4 * index) & 0xff) << (8 * index)
    });
    if !PL061_IDS.iter().any(|&(id, mask)| periphid & mask == id) {
        return Err(ENODEV);
    }

    // irq_chip support
    base.write8(0, GPIOIE); // disable irqs
    let pl061 = Arc::new(Pl061 {
        lock: SpinLock::__new(()),
        base: base.into_devres()?,
        label: CString::try_from_fmt(fmt!("{}", dev.name()))?,
        domain: SpinLock::__new(None),
        gdev: SpinLock::__new(None),
    });

    let irq = if adev.irq_count() > 0 {
        Some(adev.irq_by_index(0)?)
    } else {
        dev_warn!(dev, "IRQ support disabled\n");
        None
    };
    // The domain before the chip, as gpiolib adds the irqchip before the
    // chip's consumers can find it.
    let domain = match irq {
        Some(_) => {
            let domain = domain::add_linear(&node, PL061_GPIO_NR, pl061.clone(), Xlate::TwoCell)?;
            *pl061.domain.lock() = Some(Arc::downgrade(domain.domain()));
            Some(domain)
        }
        None => None,
    };
    let gpio = gpio::add(
        GpioChip {
            label: CString::try_from_fmt(fmt!("{}", dev.name()))?,
            ngpio: PL061_GPIO_NR,
            node,
            invalid: Vec::new(),
        },
        pl061.clone(),
    )?;
    *pl061.gdev.lock() = Some(Arc::downgrade(gpio.device()));
    let irq = match irq {
        Some(request) => Some(
            irq::Registration::new(
                request,
                irq::Flags::TRIGGER_NONE,
                c"pl061",
                Pl061Irq(pl061.clone()),
            )
            .__pinned_init()?,
        ),
        None => None,
    };

    dev_info!(dev, "PL061 GPIO chip registered\n");
    Ok(Pl061Data {
        _irq: irq,
        _gpio: gpio,
        _domain: domain,
        _pclk: pclk,
    })
}

kernel::of_device_table!(OF_TABLE, (), [(of::DeviceId::new(c"arm,pl061"), ())]);

struct Pl061Driver;

impl platform::Driver for Pl061Driver {
    type IdInfo = ();
    type Data<'bound> = Pl061Data<'bound>;
    const OF_ID_TABLE: Option<of::IdTable<()>> = Some(&OF_TABLE);

    fn probe<'bound>(
        adev: &'bound platform::Device<Core<'_>>,
        _info: Option<&'bound ()>,
    ) -> impl PinInit<Pl061Data<'bound>, Error> + 'bound {
        pl061_probe(adev)
    }
}

kernel::module_platform_driver! {
    type: Pl061Driver,
    name: "pl061_gpio",
    authors: ["Baruch Siach <baruch@tkos.co.il>"],
    description: "Driver for the ARM PrimeCell(tm) General Purpose Input/Output (PL061)",
    license: "GPL v2",
}
