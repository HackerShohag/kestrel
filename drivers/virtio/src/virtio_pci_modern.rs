// SPDX-License-Identifier: GPL-2.0-only

// Copyright IBM Corp. 2007
// Copyright Red Hat, Inc. 2014
// Authors: Anthony Liguori, Rusty Russell, Michael S. Tsirkin.

// Translated in part (the configuration operations and the queues) from
// Linux 7.3.5's drivers/virtio/virtio_pci_modern.c (GPL-2.0-or-later,
// used here under GPL-2.0), and the queue setup of
// drivers/virtio/virtio_pci_common.c, onto kestrel-rfl.

//! Virtio PCI driver: modern (virtio 1.0) device support, the
//! [`ConfigOps`] of a [`VpDevice`].

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec::Vec;

use kernel::error::{EBUSY, EINVAL, ENOENT, ENOSPC, Result};
use kernel::str::CStr;
use kernel::sync::SpinLock;
use kernel::virtio::ring::{self, Callback, Virtqueue};
use kernel::virtio::{ConfigOps, VirtqueueInfo, feature};

use crate::virtio_pci_common::{
    VP_MSIX_CONFIG_VECTOR, VP_MSIX_VQ_VECTOR, Vectors, VpDevice, VqInfo,
};
use crate::virtio_pci_modern_dev::{Notifier, VIRTIO_MSI_NO_VECTOR};

/// The ring's alignment: a cache line (`SMP_CACHE_BYTES`).
const SMP_CACHE_BYTES: usize = 64;

/// The end of `queue_reset` in `struct virtio_pci_modern_common_cfg`,
/// which a device offering `VIRTIO_F_RING_RESET` must have.
const QUEUE_RESET_END: usize = 0x3c;

/// How long a device may take to reset, in milliseconds. Linux waits for
/// ever; a device that never resets is left broken instead.
const RESET_TIMEOUT_MS: u32 = 1000;

impl VpDevice {
    /// Whether `vq` is one of the queues the driver has now.
    fn has_queue(&self, vq: &Virtqueue) -> bool {
        matches!(self.info.lock().get(usize::from(vq.index())), Some(Some(info)) if info.vq.same(vq))
    }

    fn msix_enabled(&self) -> bool {
        matches!(self.vectors, Vectors::Each | Vectors::Shared)
    }

    /// Make queue `index` (Linux's `setup_vq` and `vp_active_vq`).
    fn setup_vq(
        &self,
        index: u16,
        features: u64,
        callback: Option<Callback>,
        name: &'static CStr,
        msix_vec: u16,
    ) -> Result<Virtqueue> {
        let mdev = &self.mdev;
        if index >= mdev.get_num_queues() {
            return Err(EINVAL);
        }
        let num = mdev.get_queue_size(index);
        // The queue is either not there or already in use.
        if num == 0 || mdev.get_queue_enable(index) {
            return Err(ENOENT);
        }
        // The doorbell is looked up once the queue is active, as Linux
        // does; nothing rings it before the queue is handed out.
        let doorbell = Arc::new(SpinLock::__new(None::<Notifier>));
        let ring_it = doorbell.clone();
        let vq = ring::vring_create_virtqueue(
            index,
            u32::from(num),
            SMP_CACHE_BYTES,
            &self.dma,
            features,
            true,
            Box::new(move |vq: &Virtqueue| {
                ring_it
                    .lock()
                    .as_ref()
                    .is_some_and(|notifier| notifier.notify(vq.index()))
            }),
            callback,
            name,
        )?;
        self.active_vq(&vq, msix_vec)?;
        *doorbell.lock() = Some(mdev.map_vq_notify(&self.dev, index)?);
        Ok(vq)
    }

    /// Tell the device where queue `vq` is and which vector it
    /// interrupts on (Linux's `vp_active_vq`).
    fn active_vq(&self, vq: &Virtqueue, msix_vec: u16) -> Result {
        let (mdev, index) = (&self.mdev, vq.index());
        mdev.set_queue_size(index, vq.vring_size() as u16);
        mdev.queue_address(index, vq.desc_addr(), vq.avail_addr(), vq.used_addr());
        if msix_vec != VIRTIO_MSI_NO_VECTOR
            && mdev.queue_vector(index, msix_vec) == VIRTIO_MSI_NO_VECTOR
        {
            // Not enough resources for the vector.
            return Err(EBUSY);
        }
        Ok(())
    }

    /// Let queue `index` go (Linux's `del_vq`).
    fn del_vq(&self, index: u16) {
        if self.msix_enabled() {
            self.mdev.queue_vector(index, VIRTIO_MSI_NO_VECTOR);
        }
    }

    /// Make the queues and route their interrupts (Linux's
    /// `vp_find_vqs_msix` and `vp_find_vqs_intx`, with the vectors
    /// chosen at probe).
    fn find_vqs_vectors(
        &self,
        features: u64,
        vqs_info: &[VirtqueueInfo],
        made: &mut Vec<VqInfo>,
    ) -> Result<Vec<Option<Virtqueue>>> {
        if self.msix_enabled()
            && self.mdev.config_vector(VP_MSIX_CONFIG_VECTOR) == VIRTIO_MSI_NO_VECTOR
        {
            // Not enough resources for the configuration vector.
            return Err(EBUSY);
        }
        let mut vqs = Vec::new();
        let mut queue_idx: u16 = 0;
        for info in vqs_info {
            let Some(name) = info.name else {
                vqs.push(None);
                continue;
            };
            let msix_vec = match (info.callback.is_some(), self.vectors) {
                (false, _) | (true, Vectors::Intx) => VIRTIO_MSI_NO_VECTOR,
                (true, Vectors::Each) => queue_idx.checked_add(1).ok_or(ENOSPC)?,
                (true, Vectors::Shared) => VP_MSIX_VQ_VECTOR,
                // No interrupt to call the callback from.
                (true, Vectors::None) => return Err(ENOSPC),
            };
            let vq = self.setup_vq(queue_idx, features, info.callback.clone(), name, msix_vec)?;
            made.push(VqInfo {
                vq: vq.clone(),
                msix_vector: msix_vec,
                callback: info.callback.is_some(),
                reset: false,
            });
            vqs.push(Some(vq));
            queue_idx = queue_idx.checked_add(1).ok_or(EINVAL)?;
        }
        Ok(vqs)
    }

    /// Delete the queues in `made` and stop routing interrupts (Linux's
    /// `vp_del_vqs`).
    fn del_vqs_of(&self, made: &[VqInfo]) {
        for info in made {
            self.del_vq(info.vq.index());
        }
        if self.msix_enabled() {
            // Disable the vector used for configuration.
            self.mdev.config_vector(VIRTIO_MSI_NO_VECTOR);
        }
    }
}

impl ConfigOps for VpDevice {
    /// Linux's `vp_get`: one access of the width asked for, two for 64
    /// bits. Outside the device's configuration the bytes read as 0.
    fn get(&self, offset: usize, buf: &mut [u8]) {
        let Some(device) = self.mdev.device() else {
            buf.fill(0);
            return;
        };
        let mut read = || -> Option<()> {
            match buf.len() {
                1 => buf[0] = device.read8(offset)?,
                2 => buf.copy_from_slice(&device.read16(offset)?.to_le_bytes()),
                4 => buf.copy_from_slice(&device.read32(offset)?.to_le_bytes()),
                8 => {
                    buf[..4].copy_from_slice(&device.read32(offset)?.to_le_bytes());
                    buf[4..].copy_from_slice(&device.read32(offset + 4)?.to_le_bytes());
                }
                _ => return None,
            }
            Some(())
        };
        if read().is_none() {
            kernel::dev_warn!(
                &*self.dev,
                "virtio_pci: bad configuration read of {} bytes at {}\n",
                buf.len(),
                offset
            );
            buf.fill(0);
        }
    }

    /// Linux's `vp_set`, symmetric to [`get`](Self::get).
    fn set(&self, offset: usize, buf: &[u8]) {
        let written = self.mdev.device().is_some_and(|device| match buf.len() {
            1 => device.write8(offset, buf[0]),
            2 => device.write16(offset, u16::from_le_bytes([buf[0], buf[1]])),
            4 => device.write32(offset, u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]])),
            8 => {
                device.write32(offset, u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]))
                    && device.write32(
                        offset + 4,
                        u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]),
                    )
            }
            _ => false,
        });
        if !written {
            kernel::dev_warn!(
                &*self.dev,
                "virtio_pci: bad configuration write of {} bytes at {}\n",
                buf.len(),
                offset
            );
        }
    }

    fn generation(&self) -> u32 {
        self.mdev.generation()
    }

    fn get_status(&self) -> u8 {
        self.mdev.get_status()
    }

    fn set_status(&self, status: u8) {
        // A status of 0 is a reset.
        if status != 0 {
            self.mdev.set_status(status);
        }
    }

    /// Linux's `vp_reset`.
    fn reset(&self) {
        // 0 status means a reset.
        self.mdev.set_status(0);
        // After writing 0 the driver must wait for a read of the status
        // to return 0 before reinitializing the device. The read flushes
        // out the write, and flushes in the device's writes, its
        // interrupts included.
        let mut waited = 0;
        while self.mdev.get_status() != 0 {
            if waited == RESET_TIMEOUT_MS {
                kernel::dev_err!(&*self.dev, "virtio_pci: device does not reset\n");
                self.break_vqs();
                break;
            }
            kernel::time::delay::msleep(1);
            waited += 1;
        }
        // Flush pending queue and configuration callbacks.
        self.synchronize_vectors();
    }

    fn get_features(&self) -> u64 {
        self.mdev.get_features()
    }

    /// Linux's `vp_finalize_features`. Of the transport features PCI
    /// adds back, Kestrel takes queue reset; SR-IOV and the
    /// administration queue it does not support.
    fn finalize_features(&self, features: &mut u64) -> Result {
        let offered = *features;
        // Give the ring a chance to accept features.
        ring::vring_transport_features(features);
        // Give virtio_pci a chance to accept features
        // (`vp_transport_features`).
        *features |= offered & 1 << feature::RING_RESET;
        if *features & 1 << feature::VERSION_1 == 0 {
            kernel::dev_err!(
                &*self.dev,
                "virtio: device uses modern interface but does not have VIRTIO_F_VERSION_1\n"
            );
            return Err(EINVAL);
        }
        // Linux's `vp_check_common_size`: the register the feature needs
        // has to be there.
        if *features & 1 << feature::RING_RESET != 0 && self.mdev.common_len() < QUEUE_RESET_END {
            kernel::dev_err!(
                &*self.dev,
                "virtio: common cfg size({}) does not match the feature VIRTIO_F_RING_RESET\n",
                self.mdev.common_len()
            );
            return Err(EINVAL);
        }
        self.mdev.set_features(*features);
        Ok(())
    }

    /// Linux's `vp_modern_find_vqs`.
    fn find_vqs(
        &self,
        features: u64,
        vqs_info: &[VirtqueueInfo],
    ) -> Result<Vec<Option<Virtqueue>>> {
        let mut made = Vec::new();
        let vqs = match self.find_vqs_vectors(features, vqs_info, &mut made) {
            Ok(vqs) => vqs,
            Err(error) => {
                self.del_vqs_of(&made);
                return Err(error);
            }
        };
        let indexes: Vec<u16> = made.iter().map(|info| info.vq.index()).collect();
        {
            // The handlers see the queues with callbacks.
            let mut all = self.info.lock();
            let mut table = self.vqs.lock();
            for info in made {
                let index = usize::from(info.vq.index());
                if info.callback {
                    if table.len() <= index {
                        table.resize(index + 1, None);
                    }
                    table[index] = Some(info.vq.clone());
                }
                if all.len() <= index {
                    all.resize_with(index + 1, || None);
                }
                all[index] = Some(info);
            }
        }
        // Select and activate all queues. Has to be done last: once this
        // is done, there is no way back except a reset.
        for index in indexes {
            self.mdev.set_queue_enable(index, true);
        }
        Ok(vqs)
    }

    /// Linux's `vp_del_vqs`; the device is reset already.
    fn del_vqs(&self) {
        let made: Vec<VqInfo> = {
            let mut all = self.info.lock();
            self.vqs.lock().clear();
            core::mem::take(&mut *all).into_iter().flatten().collect()
        };
        self.del_vqs_of(&made);
    }

    /// Every queue, with a callback or not (`virtio_break_device`).
    fn break_vqs(&self) {
        for info in self.info.lock().iter().flatten() {
            info.vq.break_queue();
        }
    }

    /// Linux's `vp_synchronize_vectors`.
    fn synchronize_cbs(&self) {
        self.synchronize_vectors();
    }

    fn bus_name(&self) -> &CStr {
        &self.name
    }

    /// Linux's `vp_modern_disable_vq_and_reset`. `ENOENT` for a queue
    /// that is not this device's now.
    fn disable_vq_and_reset(&self, vq: &Virtqueue) -> Result {
        let index = vq.index();
        if !self.has_queue(vq) {
            return Err(ENOENT);
        }
        if !self.mdev.set_queue_reset(index) {
            kernel::dev_err!(&*self.dev, "virtio_pci: queue {} does not reset\n", index);
            return Err(EBUSY);
        }
        {
            // Delete the queue from the interrupt handler.
            let mut all = self.info.lock();
            if let Some(slot) = self.vqs.lock().get_mut(usize::from(index)) {
                *slot = None;
            }
            if let Some(Some(info)) = all.get_mut(usize::from(index)) {
                info.reset = true;
            }
        }
        // Wait for handlers running its callback to end.
        self.synchronize_vectors();
        Ok(())
    }

    /// Linux's `vp_modern_enable_vq_after_reset`.
    fn enable_vq_after_reset(&self, vq: &Virtqueue) -> Result {
        let index = vq.index();
        let (msix_vector, callback) = {
            let all = self.info.lock();
            match all.get(usize::from(index)) {
                Some(Some(info)) if info.vq.same(vq) && info.reset => {
                    (info.msix_vector, info.callback)
                }
                _ => return Err(EBUSY),
            }
        };
        if self.mdev.get_queue_reset(index) || self.mdev.get_queue_enable(index) {
            return Err(EBUSY);
        }
        self.active_vq(vq, msix_vector)?;
        {
            let mut all = self.info.lock();
            let Some(Some(info)) = all
                .get_mut(usize::from(index))
                .filter(|info| info.as_ref().is_some_and(|info| info.vq.same(vq)))
            else {
                // The queues were deleted meanwhile.
                return Err(EBUSY);
            };
            info.reset = false;
            if callback {
                let mut table = self.vqs.lock();
                if table.len() <= usize::from(index) {
                    table.resize(usize::from(index) + 1, None);
                }
                table[usize::from(index)] = Some(vq.clone());
            }
        }
        self.mdev.set_queue_enable(index, true);
        Ok(())
    }
}
