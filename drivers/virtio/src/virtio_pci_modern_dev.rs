// SPDX-License-Identifier: GPL-2.0-only

// Copyright IBM Corp. 2007
// Copyright Red Hat, Inc. 2014
// Authors: Anthony Liguori, Rusty Russell, Michael S. Tsirkin; split out
// as a library by Jason Wang.

// Translated from Linux 7.3.5's drivers/virtio/virtio_pci_modern_dev.c
// (GPL-2.0-or-later, used here under GPL-2.0), with the layout of
// include/uapi/linux/virtio_pci.h, onto kestrel-rfl.

//! The registers of a modern (virtio 1.0) PCI device: the vendor
//! capabilities that say where its structures are, and the common
//! configuration, notification, interrupt status and device-specific
//! configuration structures in its BARs.
//!
//! Every structure is a [`Window`] into a BAR the driver mapped: an access
//! outside the window does nothing, and once the driver is unbound the
//! BAR is gone and reads give 0.

use alloc::sync::Arc;

use kernel::device::Core;
use kernel::dma::{Device as _, DmaMask};
use kernel::error::{EINVAL, ENODEV, ENOMEM, Result};
use kernel::io::Io;
use kernel::pci::{self, DevresBar};
use kernel::sync::SpinLock;
use kernel::virtio::DeviceId;

/// A vendor-specific capability (`PCI_CAP_ID_VNDR`), the kind virtio's are.
const PCI_CAP_ID_VNDR: u8 = 0x09;
/// The number of standard BARs.
const PCI_STD_NUM_BARS: usize = 6;

/// The structures a capability can point at (`VIRTIO_PCI_CAP_*_CFG`).
const VIRTIO_PCI_CAP_COMMON_CFG: u8 = 1;
const VIRTIO_PCI_CAP_NOTIFY_CFG: u8 = 2;
const VIRTIO_PCI_CAP_ISR_CFG: u8 = 3;
const VIRTIO_PCI_CAP_DEVICE_CFG: u8 = 4;

/// Fields of `struct virtio_pci_cap` and `struct virtio_pci_notify_cap`.
const VIRTIO_PCI_CAP_CFG_TYPE: u8 = 3;
const VIRTIO_PCI_CAP_BAR: u8 = 4;
const VIRTIO_PCI_CAP_OFFSET: u8 = 8;
const VIRTIO_PCI_CAP_LENGTH: u8 = 12;
const VIRTIO_PCI_NOTIFY_CAP_MULT: u8 = 16;

/// The 32-bit feature words Linux reads and writes
/// (`VIRTIO_FEATURES_BITS / 32`: 128 feature bits).
const FEATURE_WORDS: u32 = 4;

/// Fields of `struct virtio_pci_common_cfg`.
const VIRTIO_PCI_COMMON_DFSELECT: usize = 0x00;
const VIRTIO_PCI_COMMON_DF: usize = 0x04;
const VIRTIO_PCI_COMMON_GFSELECT: usize = 0x08;
const VIRTIO_PCI_COMMON_GF: usize = 0x0c;
const VIRTIO_PCI_COMMON_MSIX: usize = 0x10;
const VIRTIO_PCI_COMMON_NUMQ: usize = 0x12;
const VIRTIO_PCI_COMMON_STATUS: usize = 0x14;
const VIRTIO_PCI_COMMON_CFGGENERATION: usize = 0x15;
const VIRTIO_PCI_COMMON_Q_SELECT: usize = 0x16;
const VIRTIO_PCI_COMMON_Q_SIZE: usize = 0x18;
const VIRTIO_PCI_COMMON_Q_MSIX: usize = 0x1a;
const VIRTIO_PCI_COMMON_Q_ENABLE: usize = 0x1c;
const VIRTIO_PCI_COMMON_Q_NOFF: usize = 0x1e;
const VIRTIO_PCI_COMMON_Q_DESCLO: usize = 0x20;
const VIRTIO_PCI_COMMON_Q_AVAILLO: usize = 0x28;
const VIRTIO_PCI_COMMON_Q_USEDLO: usize = 0x30;
/// `queue_reset` of `struct virtio_pci_modern_common_cfg`.
const VIRTIO_PCI_COMMON_Q_RESET: usize = 0x3a;
/// How long a queue may take to reset, in milliseconds. Linux waits for
/// ever.
const QUEUE_RESET_TIMEOUT_MS: u32 = 1000;
/// The size of `struct virtio_pci_common_cfg`.
const COMMON_CFG_LEN: u32 = 0x38;
/// The end of `struct virtio_pci_modern_common_cfg` (up to
/// `admin_queue_num`), which is mapped if the device has it.
const MODERN_COMMON_CFG_END: u32 = 0x40;

/// No MSI-X vector (`VIRTIO_MSI_NO_VECTOR`).
pub const VIRTIO_MSI_NO_VECTOR: u16 = 0xffff;
/// The interrupt status bit for a configuration change
/// (`VIRTIO_PCI_ISR_CONFIG`); bit 0 is for the queues.
pub const VIRTIO_PCI_ISR_CONFIG: u8 = 0x2;

/// More than enough device-specific configuration for every device
/// there is, as Linux maps it (`PAGE_SIZE`).
const DEVICE_CFG_MAX: u32 = 4096;

/// A structure in a BAR: where it starts and how long it is.
#[derive(Clone)]
pub struct Window {
    bar: Arc<DevresBar>,
    offset: usize,
    len: usize,
}

macro_rules! window_access {
    ($read:ident, $try_read:ident, $write:ident, $try_write:ident, $type:ty) => {
        /// Read at `at`; `None` outside the window or once the BAR is gone.
        pub fn $read(&self, at: usize) -> Option<$type> {
            if at.checked_add(size_of::<$type>())? > self.len {
                return None;
            }
            let bar = self.bar.try_access()?;
            (&*bar).$try_read(self.offset + at).ok()
        }

        /// Write at `at`; false outside the window or once the BAR is gone.
        pub fn $write(&self, at: usize, value: $type) -> bool {
            if at
                .checked_add(size_of::<$type>())
                .is_none_or(|end| end > self.len)
            {
                return false;
            }
            let Some(bar) = self.bar.try_access() else {
                return false;
            };
            (&*bar).$try_write(value, self.offset + at).is_ok()
        }
    };
}

impl Window {
    window_access!(read8, try_read8, write8, try_write8, u8);
    window_access!(read16, try_read16, write16, try_write16, u16);
    window_access!(read32, try_read32, write32, try_write32, u32);

    /// Its length in bytes.
    pub(crate) fn len(&self) -> usize {
        self.len
    }
}

/// A modern virtio PCI device (Linux's `struct virtio_pci_modern_device`).
pub struct ModernDevice {
    /// The virtio identity: the device type from the PCI device
    /// identifier, the vendor from the subsystem vendor.
    pub id: DeviceId,
    common: Window,
    isr: Window,
    notify: Window,
    notify_offset_multiplier: u32,
    device: Option<Window>,
    /// The feature and queue selectors make two accesses one operation.
    select: SpinLock<()>,
}

/// The offset of the first vendor capability describing a structure of
/// `cfg_type` in a BAR the device has, adding the BAR to `bars` (Linux's
/// `virtio_pci_find_capability`).
fn find_capability(pdev: &pci::Device<Core<'_>>, cfg_type: u8, bars: &mut u32) -> Option<u8> {
    let config = pdev.config_space();
    let mut found = pdev.find_capability(PCI_CAP_ID_VNDR);
    // Configuration space has room for 48 capabilities: a longer list
    // loops, and Linux's walk would never end.
    for _ in 0..48 {
        let pos = found?;
        let kind = config.read8(usize::from(pos + VIRTIO_PCI_CAP_CFG_TYPE));
        let bar = config.read8(usize::from(pos + VIRTIO_PCI_CAP_BAR));
        // Structures with reserved BAR values are ignored.
        if usize::from(bar) < PCI_STD_NUM_BARS
            && kind == cfg_type
            && pdev.resource_len(u32::from(bar)).unwrap_or(0) > 0
        {
            *bars |= 1 << bar;
            return Some(pos);
        }
        found = pdev.find_next_capability(pos, PCI_CAP_ID_VNDR);
    }
    None
}

/// The BARs a device's structures are in, mapped.
type Bars = [Option<Arc<DevresBar>>; PCI_STD_NUM_BARS];

/// The window of at most `size` bytes, at least `minlen`, from `start` in
/// the structure the capability at `off` describes (Linux's
/// `vp_modern_map_capability`).
fn map_capability(
    pdev: &pci::Device<Core<'_>>,
    bars: &Bars,
    off: u8,
    minlen: u32,
    align: u32,
    start: u32,
    size: u32,
) -> Result<Window> {
    let dev = pdev.as_ref();
    let config = pdev.config_space();
    let bar = config.read8(usize::from(off + VIRTIO_PCI_CAP_BAR));
    let offset = config.read32(usize::from(off + VIRTIO_PCI_CAP_OFFSET));
    let mut length = config.read32(usize::from(off + VIRTIO_PCI_CAP_LENGTH));
    // The BAR may have changed since it was mapped.
    let Some(mapped) = bars.get(usize::from(bar)).and_then(Option::as_ref) else {
        kernel::dev_err!(dev, "virtio_pci: bar unexpectedly changed to {}\n", bar);
        return Err(EINVAL);
    };
    if length <= start {
        kernel::dev_err!(
            dev,
            "virtio_pci: bad capability len {} (>{} expected)\n",
            length,
            start
        );
        return Err(EINVAL);
    }
    if length - start < minlen {
        kernel::dev_err!(
            dev,
            "virtio_pci: bad capability len {} (>={} expected)\n",
            length,
            minlen
        );
        return Err(EINVAL);
    }
    length -= start;
    let Some(offset) = offset.checked_add(start) else {
        kernel::dev_err!(dev, "virtio_pci: map wrap-around {}+{}\n", start, offset);
        return Err(EINVAL);
    };
    if offset & (align - 1) != 0 {
        kernel::dev_err!(
            dev,
            "virtio_pci: offset {} not aligned to {}\n",
            offset,
            align
        );
        return Err(EINVAL);
    }
    length = length.min(size);
    let bar_len = pdev.resource_len(u32::from(bar))?;
    if u64::from(minlen) + u64::from(offset) > bar_len {
        kernel::dev_err!(
            dev,
            "virtio_pci: map virtio {}@{} out of range on bar {} length {}\n",
            minlen,
            offset,
            bar,
            bar_len
        );
        return Err(EINVAL);
    }
    // What lies past the BAR is not the device's.
    let len = u64::from(length).min(bar_len - u64::from(offset));
    Ok(Window {
        bar: mapped.clone(),
        offset: offset as usize,
        len: len as usize,
    })
}

impl ModernDevice {
    /// Find and map the device's structures (Linux's `vp_modern_probe`).
    /// `ENODEV` for a function that is not a virtio device, or a legacy
    /// one.
    pub fn probe(pdev: &pci::Device<Core<'_>>) -> Result<ModernDevice> {
        let dev = pdev.as_ref();
        let device_id = pdev.device_id();
        // Only devices 0x1000 to 0x107f are virtio's.
        if !(0x1000..=0x107f).contains(&device_id) {
            return Err(ENODEV);
        }
        let device = if device_id < 0x1040 {
            // Transitional devices: the subsystem device identifier is
            // the virtio device type, as the legacy driver always took.
            u32::from(pdev.subsystem_device_id())
        } else {
            // Modern devices: the device identifier, from 0x1040.
            u32::from(device_id - 0x1040)
        };
        let id = DeviceId::with_vendor(device, u32::from(pdev.subsystem_vendor_id()));

        let mut used = 0;
        // Without a common configuration it is a legacy device.
        let Some(common) = find_capability(pdev, VIRTIO_PCI_CAP_COMMON_CFG, &mut used) else {
            kernel::dev_info!(dev, "virtio_pci: leaving for legacy driver\n");
            return Err(ENODEV);
        };
        // If common is there, these should be too.
        let isr = find_capability(pdev, VIRTIO_PCI_CAP_ISR_CFG, &mut used);
        let notify = find_capability(pdev, VIRTIO_PCI_CAP_NOTIFY_CFG, &mut used);
        let (Some(isr), Some(notify)) = (isr, notify) else {
            kernel::dev_err!(
                dev,
                "virtio_pci: missing capabilities {}/{}/{}\n",
                common,
                isr.unwrap_or(0),
                notify.unwrap_or(0)
            );
            return Err(EINVAL);
        };
        if pdev
            .dma_set_mask_and_coherent(DmaMask::new::<64>())
            .or_else(|_| pdev.dma_set_mask_and_coherent(DmaMask::new::<32>()))
            .is_err()
        {
            kernel::dev_warn!(
                dev,
                "Failed to enable 64-bit or 32-bit DMA.  Trying to continue, but this might not work.\n"
            );
        }
        // The device-specific configuration is only there for devices
        // that have one.
        let device_cfg = find_capability(pdev, VIRTIO_PCI_CAP_DEVICE_CFG, &mut used);

        let mut bars: Bars = Default::default();
        for (index, slot) in bars.iter_mut().enumerate() {
            if used & 1 << index != 0 {
                let bar = pdev.iomap_region(index as u32, c"virtio-pci-modern")?;
                *slot = Some(Arc::new(bar.into_devres()?));
            }
        }
        let common = map_capability(
            pdev,
            &bars,
            common,
            COMMON_CFG_LEN,
            4,
            0,
            MODERN_COMMON_CFG_END,
        )?;
        let isr = map_capability(pdev, &bars, isr, 1, 1, 0, 1)?;
        let config = pdev.config_space();
        let notify_offset_multiplier =
            config.read32(usize::from(notify + VIRTIO_PCI_NOTIFY_CAP_MULT));
        let notify_length = config.read32(usize::from(notify + VIRTIO_PCI_CAP_LENGTH));
        let notify = map_capability(pdev, &bars, notify, 2, 2, 0, notify_length)?;
        let device = device_cfg
            .map(|device| map_capability(pdev, &bars, device, 0, 4, 0, DEVICE_CFG_MAX))
            .transpose()?;
        Ok(ModernDevice {
            id,
            common,
            isr,
            notify,
            notify_offset_multiplier,
            device,
            select: SpinLock::__new(()),
        })
    }

    /// The features the device offers (`vp_modern_get_extended_features`).
    /// Linux reads all [`FEATURE_WORDS`] words; no feature above bit 63
    /// is known yet, so those are read and dropped.
    pub fn get_features(&self) -> u64 {
        let _select = self.select.lock();
        let mut features = 0;
        for select in 0..FEATURE_WORDS {
            self.common.write32(VIRTIO_PCI_COMMON_DFSELECT, select);
            let word = u64::from(self.common.read32(VIRTIO_PCI_COMMON_DF).unwrap_or(0));
            if select < 2 {
                features |= word << (32 * select);
            }
        }
        features
    }

    /// Tell the device the features the driver takes
    /// (`vp_modern_set_extended_features`), every word of them.
    pub fn set_features(&self, features: u64) {
        let _select = self.select.lock();
        for select in 0..FEATURE_WORDS {
            let word = if select < 2 {
                (features >> (32 * select)) as u32
            } else {
                0
            };
            self.common.write32(VIRTIO_PCI_COMMON_GFSELECT, select);
            self.common.write32(VIRTIO_PCI_COMMON_GF, word);
        }
    }

    /// The configuration generation (`vp_modern_generation`).
    pub fn generation(&self) -> u32 {
        u32::from(
            self.common
                .read8(VIRTIO_PCI_COMMON_CFGGENERATION)
                .unwrap_or(0),
        )
    }

    /// The device status (`vp_modern_get_status`): 0 once the BAR is gone.
    pub fn get_status(&self) -> u8 {
        self.common.read8(VIRTIO_PCI_COMMON_STATUS).unwrap_or(0)
    }

    /// Set the device status; 0 resets it (`vp_modern_set_status`). The
    /// register write orders earlier writes to memory before it.
    pub fn set_status(&self, status: u8) {
        self.common.write8(VIRTIO_PCI_COMMON_STATUS, status);
    }

    /// Route queue `index`'s interrupts to MSI-X `vector`; the vector the
    /// device took, [`VIRTIO_MSI_NO_VECTOR`] if it had no room
    /// (`vp_modern_queue_vector`).
    pub fn queue_vector(&self, index: u16, vector: u16) -> u16 {
        let _select = self.select.lock();
        self.common.write16(VIRTIO_PCI_COMMON_Q_SELECT, index);
        self.common.write16(VIRTIO_PCI_COMMON_Q_MSIX, vector);
        // The read flushes the write out to the device.
        self.common
            .read16(VIRTIO_PCI_COMMON_Q_MSIX)
            .unwrap_or(VIRTIO_MSI_NO_VECTOR)
    }

    /// Route configuration change interrupts to MSI-X `vector`, as
    /// [`queue_vector`](Self::queue_vector) (`vp_modern_config_vector`).
    pub fn config_vector(&self, vector: u16) -> u16 {
        self.common.write16(VIRTIO_PCI_COMMON_MSIX, vector);
        self.common
            .read16(VIRTIO_PCI_COMMON_MSIX)
            .unwrap_or(VIRTIO_MSI_NO_VECTOR)
    }

    /// Tell the device where queue `index`'s rings are
    /// (`vp_modern_queue_address`).
    pub fn queue_address(&self, index: u16, desc: u64, driver: u64, device: u64) {
        let _select = self.select.lock();
        self.common.write16(VIRTIO_PCI_COMMON_Q_SELECT, index);
        for (at, address) in [
            (VIRTIO_PCI_COMMON_Q_DESCLO, desc),
            (VIRTIO_PCI_COMMON_Q_AVAILLO, driver),
            (VIRTIO_PCI_COMMON_Q_USEDLO, device),
        ] {
            self.common.write32(at, address as u32);
            self.common.write32(at + 4, (address >> 32) as u32);
        }
    }

    /// Turn queue `index` on, or off (`vp_modern_set_queue_enable`).
    pub fn set_queue_enable(&self, index: u16, enable: bool) {
        let _select = self.select.lock();
        self.common.write16(VIRTIO_PCI_COMMON_Q_SELECT, index);
        self.common
            .write16(VIRTIO_PCI_COMMON_Q_ENABLE, u16::from(enable));
    }

    /// How much of the common configuration the device has
    /// (`common_len`).
    pub fn common_len(&self) -> usize {
        self.common.len
    }

    /// Reset queue `index` alone and wait until it is off
    /// (`vp_modern_set_queue_reset`). `false` if the device did not
    /// within [`QUEUE_RESET_TIMEOUT_MS`].
    pub fn set_queue_reset(&self, index: u16) -> bool {
        let busy = |first: bool| {
            let _select = self.select.lock();
            self.common.write16(VIRTIO_PCI_COMMON_Q_SELECT, index);
            if first {
                self.common.write16(VIRTIO_PCI_COMMON_Q_RESET, 1);
            }
            // A register that cannot be read reads as busy.
            self.common.read16(VIRTIO_PCI_COMMON_Q_RESET).unwrap_or(1) != 0
                || self.common.read16(VIRTIO_PCI_COMMON_Q_ENABLE).unwrap_or(1) != 0
        };
        // The select lock cannot be held while sleeping: after a sleep
        // the queue is selected again.
        let mut still = busy(true);
        let mut waited = 0;
        while still {
            if waited == QUEUE_RESET_TIMEOUT_MS {
                return false;
            }
            kernel::time::delay::msleep(1);
            waited += 1;
            still = busy(false);
        }
        true
    }

    /// Whether queue `index` is still being reset
    /// (`vp_modern_get_queue_reset`).
    pub fn get_queue_reset(&self, index: u16) -> bool {
        let _select = self.select.lock();
        self.common.write16(VIRTIO_PCI_COMMON_Q_SELECT, index);
        self.common.read16(VIRTIO_PCI_COMMON_Q_RESET).unwrap_or(1) != 0
    }

    /// Whether queue `index` is on (`vp_modern_get_queue_enable`).
    pub fn get_queue_enable(&self, index: u16) -> bool {
        let _select = self.select.lock();
        self.common.write16(VIRTIO_PCI_COMMON_Q_SELECT, index);
        self.common.read16(VIRTIO_PCI_COMMON_Q_ENABLE).unwrap_or(0) != 0
    }

    /// Set queue `index`'s size (`vp_modern_set_queue_size`).
    pub fn set_queue_size(&self, index: u16, size: u16) {
        let _select = self.select.lock();
        self.common.write16(VIRTIO_PCI_COMMON_Q_SELECT, index);
        self.common.write16(VIRTIO_PCI_COMMON_Q_SIZE, size);
    }

    /// Queue `index`'s largest size, 0 if it is not there
    /// (`vp_modern_get_queue_size`).
    pub fn get_queue_size(&self, index: u16) -> u16 {
        let _select = self.select.lock();
        self.common.write16(VIRTIO_PCI_COMMON_Q_SELECT, index);
        self.common.read16(VIRTIO_PCI_COMMON_Q_SIZE).unwrap_or(0)
    }

    /// How many queues the device has (`vp_modern_get_num_queues`).
    pub fn get_num_queues(&self) -> u16 {
        self.common.read16(VIRTIO_PCI_COMMON_NUMQ).unwrap_or(0)
    }

    /// Where in the notification structure queue `index`'s doorbell is:
    /// a notifier that writes it (`vp_modern_map_vq_notify`). `ENOMEM` if
    /// the device puts it outside the structure.
    pub fn map_vq_notify(&self, dev: &kernel::device::Device, index: u16) -> Result<Notifier> {
        let off = {
            let _select = self.select.lock();
            self.common.write16(VIRTIO_PCI_COMMON_Q_SELECT, index);
            self.common.read16(VIRTIO_PCI_COMMON_Q_NOFF).unwrap_or(0)
        };
        // The offset must not wrap.
        let at = u64::from(off) * u64::from(self.notify_offset_multiplier);
        if at + 2 > self.notify.len() as u64 {
            kernel::dev_warn!(
                dev,
                "bad notification offset {} (x {}) for queue {} > {}",
                off,
                self.notify_offset_multiplier,
                index,
                self.notify.len()
            );
            return Err(ENOMEM);
        }
        Ok(Notifier {
            window: self.notify.clone(),
            at: at as usize,
        })
    }

    /// Read and so clear the interrupt status: bit 0 for the queues,
    /// [`VIRTIO_PCI_ISR_CONFIG`] for a configuration change. `None` once
    /// the BAR is gone.
    pub fn read_isr(&self) -> Option<u8> {
        self.isr.read8(0)
    }

    /// The device-specific configuration, if the device has one.
    pub fn device(&self) -> Option<&Window> {
        self.device.as_ref()
    }
}

/// A queue's doorbell.
pub struct Notifier {
    window: Window,
    at: usize,
}

impl Notifier {
    /// Ring it for queue `index`; false once the BAR is gone.
    pub fn notify(&self, index: u16) -> bool {
        self.window.write16(self.at, index)
    }
}
