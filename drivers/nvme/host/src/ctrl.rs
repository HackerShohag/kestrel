// SPDX-License-Identifier: GPL-2.0-only

// Copyright (c) 2011-2014, Intel Corporation.

// Translated in part from Linux 7.3.5's drivers/nvme/host/core.c
// (GPL-2.0-only), onto kestrel-rfl.

//! A controller that is up: what it can do, and its namespaces as disks.

use alloc::sync::Arc as StdArc;
use alloc::vec::Vec;

use kernel::block::SECTOR_SHIFT;
use kernel::block::mq::TagSet;
use kernel::block::mq::gen_disk::{GenDisk, GenDiskBuilder};
use kernel::dma;
use kernel::error::code::{EIO, ENODEV};
use kernel::prelude::*;
use kernel::sync::{Arc, Mutex};
use kernel::time::Delta;

use crate::admin::{Admin, Failure, wait_ready};
use crate::io::{Host, IoQueue, Namespace, NvmeDisk};
use crate::queue::Registers;
use crate::spec::{
    CTRL_PAGE_SHIFT, Command, IDENTIFY_LEN, IdCtrl, IdNs, LOG_CHANGED_NS, NSID_ALL, cap, cc, cns,
    csts, le32, reg, vs,
};

/// What is wrong with some controllers (`enum nvme_quirks`): those that
/// concern this driver.
pub mod quirk {
    /// Identify takes only namespaces and the controller.
    pub const IDENTIFY_CNS: u32 = 1 << 1;
    /// Deallocated blocks read as zeroes, which is to be used for zeroing.
    pub const DEALLOCATE_ZEROES: u32 = 1 << 2;
    /// The status must not be read right after a reset.
    pub const DELAY_BEFORE_CHK_RDY: u32 = 1 << 3;
    /// Submission queues need medium priority.
    pub const MEDIUM_PRIO_SQ: u32 = 1 << 7;
    /// Write Zeroes does not work.
    pub const DISABLE_WRITE_ZEROES: u32 = 1 << 9;
    /// The list of a namespace's identifiers does not work.
    pub const NO_NS_DESC_LIST: u32 = 1 << 15;
    /// Addresses have 48 bits.
    pub const DMA_ADDRESS_BITS_48: u32 = 1 << 16;
    /// MSI (not MSI-X) does not work.
    pub const BROKEN_MSI: u32 = 1 << 21;
}

/// `NVME_QUIRK_DELAY_AMOUNT`, in milliseconds.
const QUIRK_DELAY_MS: u32 = 2300;
/// The largest transfer the driver asks for (`NVME_MAX_BYTES`).
const MAX_BYTES: usize = 8 << 20;
/// How long a controller may take to shut down (`shutdown_timeout`).
const SHUTDOWN_SECS: u32 = 5;
/// The namespaces a list has room for.
const LIST_ENTRIES: usize = IDENTIFY_LEN / 4;

/// `nvme_disable_ctrl` for a reset: it forgets its queues.
pub fn disable(admin_dev: &kernel::device::Device, registers: &Registers, quirks: u32) -> Result {
    let config = registers.read32(reg::CC)?;
    registers.write32(reg::CC, config & !(cc::SHN_MASK | cc::ENABLE))?;
    if quirks & quirk::DELAY_BEFORE_CHK_RDY != 0 {
        kernel::time::delay::msleep(QUIRK_DELAY_MS);
    }
    let timeout = half_seconds(cap::timeout(registers.read64(reg::CAP)?));
    wait_ready(admin_dev, registers, csts::RDY, 0, timeout, "reset")
}

/// `nvme_disable_ctrl` for good: it writes its caches first.
pub fn shutdown(dev: &kernel::device::Device, registers: &Registers, seconds: u32) -> Result {
    let config = registers.read32(reg::CC)?;
    registers.write32(reg::CC, config & !cc::SHN_MASK | cc::SHN_NORMAL)?;
    wait_ready(
        dev,
        registers,
        csts::SHST_MASK,
        csts::SHST_CMPLT,
        Delta::from_secs(i64::from(seconds)),
        "shutdown",
    )
}

/// `nvme_enable_ctrl`.
pub fn enable(dev: &kernel::device::Device, registers: &Registers) -> Result {
    let capabilities = registers.read64(reg::CAP)?;
    let page_min = cap::mpsmin(capabilities) + 12;
    if CTRL_PAGE_SHIFT < page_min {
        kernel::dev_err!(
            dev,
            "Minimum device page size {} too large for host ({})\n",
            1u64 << page_min,
            1 << CTRL_PAGE_SHIFT
        );
        return Err(ENODEV);
    }
    let sets = if cap::css(capabilities) & cap::CSS_CSI != 0 {
        cc::CSS_CSI
    } else {
        cc::CSS_NVM
    };
    let config = sets | (CTRL_PAGE_SHIFT - 12) << cc::MPS_SHIFT | cc::IOSQES | cc::IOCQES;
    registers.write32(reg::CC, config)?;
    // The capabilities may change with that.
    let capabilities = registers.read64(reg::CAP)?;
    let mut timeout = cap::timeout(capabilities);
    if capabilities & cap::CRMS_CRWMS != 0 {
        // Some controllers give less here than there: the larger counts.
        timeout = timeout.max(registers.read32(reg::CRTO)? & 0xffff);
    }
    registers.write32(reg::CC, config | cc::ENABLE)?;
    wait_ready(
        dev,
        registers,
        csts::RDY,
        csts::RDY,
        half_seconds(timeout),
        "initialisation",
    )
}

/// `(timeout + 1) / 2` seconds, as Linux rounds the controller's half ones.
fn half_seconds(timeout: u32) -> Delta {
    Delta::from_secs(i64::from(timeout.div_ceil(2)))
}

/// What a controller says of itself, and what follows for the disks.
pub struct Description {
    pub version: u32,
    pub capabilities: u64,
    pub quirks: u32,
    pub id: IdCtrl,
    /// The largest transfer, in sectors.
    pub max_hw_sectors: u32,
    /// The most sectors zeroed at once: 0 if it cannot.
    pub max_zeroes_sectors: u32,
    /// The most blocks deallocated at once: 0 if there is no limit.
    pub dmrsl: u32,
}

impl Description {
    /// `nvme_init_identify` and `nvme_init_non_mdts_limits`.
    pub fn read(admin: &Admin, registers: &Registers, quirks: u32) -> Result<Description> {
        let capabilities = registers.read64(reg::CAP)?;
        let data = admin
            .read(Command::identify(cns::CTRL, 0, 0), IDENTIFY_LEN)
            .map_err(|failure| {
                kernel::dev_err!(admin.dev(), "Identify Controller failed ({:?})\n", failure);
                EIO
            })?;
        let id = IdCtrl::parse(&data);
        let mut description = Description {
            version: registers.read32(reg::VS)?,
            capabilities,
            quirks,
            max_hw_sectors: 0,
            max_zeroes_sectors: 0,
            dmrsl: 0,
            id,
        };
        // No longer than a buffer the core maps.
        let host = MAX_BYTES.min(dma::MAX_MAPPING_SIZE) >> SECTOR_SHIFT;
        description.max_hw_sectors = match description.id.mdts {
            0 => host as u32,
            units => description.sectors(units).min(host as u32),
        };
        let writes_zeroes = description.id.oncs & IdCtrl::ONCS_WRITE_ZEROES != 0
            && quirks & quirk::DISABLE_WRITE_ZEROES == 0;
        if writes_zeroes {
            description.max_zeroes_sectors = description.max_hw_sectors;
        }
        if description.takes_cns(cns::CS_CTRL)
            && let Ok(data) = admin.read(Command::identify(cns::CS_CTRL, 0, 0), IDENTIFY_LEN)
        {
            // `struct nvme_id_ctrl_nvm`.
            if data[1] != 0 && writes_zeroes {
                description.max_zeroes_sectors = description.sectors(data[1]);
            }
            description.dmrsl = le32(&data, 4);
        }
        Ok(description)
    }

    /// `nvme_mps_to_sectors`: 2 to the power of `units` smallest pages.
    fn sectors(&self, units: u8) -> u32 {
        let shift = u32::from(units) + cap::mpsmin(self.capabilities) + 12 - SECTOR_SHIFT;
        1u32.checked_shl(shift).unwrap_or(u32::MAX)
    }

    /// `nvme_id_cns_ok`: whether Identify can be asked for `cns`.
    fn takes_cns(&self, cns: u8) -> bool {
        if self.version >= vs(1, 2, 0) {
            true
        } else if self.version >= vs(1, 1, 0) && self.quirks & quirk::IDENTIFY_CNS == 0 {
            cns <= 3
        } else {
            cns <= 1
        }
    }

    /// How long it may take to shut down, in seconds.
    pub fn shutdown_seconds(&self) -> u32 {
        (self.id.rtd3e / 1_000_000).clamp(SHUTDOWN_SECS, 60)
    }
}

/// A namespace that is a disk.
struct Listed {
    nsid: u32,
    blocks: u64,
    _disk: GenDisk<NvmeDisk>,
}

/// A controller with its queues.
pub struct Ctrl {
    /// The number in the disks' names.
    pub instance: u32,
    pub admin: StdArc<Admin>,
    pub description: Description,
    pub host: StdArc<Host>,
    pub queues: Vec<StdArc<IoQueue>>,
    pub tags: Option<Arc<TagSet<NvmeDisk>>>,
    namespaces: Mutex<Vec<Listed>>,
}

impl Ctrl {
    /// A controller without disks: [`Ctrl::scan`] finds them.
    pub fn new(
        instance: u32,
        admin: StdArc<Admin>,
        description: Description,
        host: StdArc<Host>,
        queues: Vec<StdArc<IoQueue>>,
    ) -> Result<Ctrl> {
        let tags = match queues.first() {
            Some(queue) => {
                let set = TagSet::new(queues.len() as u32, u32::from(queue.queue().depth() - 1), 1);
                Some(Arc::pin_init(set, GFP_KERNEL)?)
            }
            None => None,
        };
        Ok(Ctrl {
            instance,
            admin,
            description,
            host,
            queues,
            tags,
            namespaces: Mutex::__new(Vec::new()),
        })
    }

    /// Find the namespaces, make disks of the new ones, and take the disks
    /// of those that are gone (`nvme_scan_work`).
    pub fn scan(&self) {
        if self.tags.is_none() {
            return;
        }
        let mut listed = self.namespaces.lock();
        let found = match self.active() {
            Ok(found) => found,
            Err(error) => {
                kernel::dev_warn!(self.admin.dev(), "Identify NS List failed ({:?})\n", error);
                return;
            }
        };
        let mut present = Vec::new();
        for nsid in found {
            match self.identify(nsid) {
                Ok(Some(id)) => {
                    present.push(nsid);
                    match listed.iter().find(|known| known.nsid == nsid) {
                        Some(known) if known.blocks != id.nsze => kernel::dev_warn!(
                            self.admin.dev(),
                            "namespace {} changed from {} to {} blocks; its disk keeps its size\n",
                            nsid,
                            known.blocks,
                            id.nsze
                        ),
                        Some(_) => {}
                        None => match self.add(nsid, &id) {
                            Ok(Some(disk)) => listed.push(Listed {
                                nsid,
                                blocks: id.nsze,
                                _disk: disk,
                            }),
                            Ok(None) => {}
                            Err(error) => kernel::dev_warn!(
                                self.admin.dev(),
                                "namespace {}: no disk: {:?}\n",
                                nsid,
                                error
                            ),
                        },
                    }
                }
                Ok(None) => {}
                Err(error) => {
                    // Nothing says that it is gone.
                    present.push(nsid);
                    kernel::dev_warn!(
                        self.admin.dev(),
                        "Identify namespace {} failed ({:?})\n",
                        nsid,
                        error
                    );
                }
            }
        }
        listed.retain(|known| {
            let stays = present.contains(&known.nsid);
            if !stays {
                kernel::dev_info!(self.admin.dev(), "namespace {} is gone\n", known.nsid);
            }
            stays
        });
    }

    /// Take every disk down (`nvme_remove_namespaces`).
    pub fn remove_namespaces(&self) {
        let listed = core::mem::take(&mut *self.namespaces.lock());
        drop(listed);
    }

    /// Read the log of changed namespaces, which has the controller tell of
    /// the next change (`nvme_clear_changed_ns_log`).
    pub fn clear_changed(&self) {
        let log = Command::get_log_page(LOG_CHANGED_NS, NSID_ALL, IDENTIFY_LEN);
        if let Err(failure) = self.admin.read(log, IDENTIFY_LEN) {
            kernel::dev_warn!(
                self.admin.dev(),
                "reading changed ns log failed: {:?}\n",
                failure
            );
        }
    }

    /// The numbers of the active namespaces (`nvme_scan_ns_list`, or
    /// `nvme_scan_ns_sequential` for controllers without the list).
    fn active(&self) -> Result<Vec<u32>, Failure> {
        let every = || Ok((1..=self.description.id.nn).collect());
        if !self.description.takes_cns(cns::NS_ACTIVE_LIST) {
            return every();
        }
        let mut found: Vec<u32> = Vec::new();
        loop {
            let last = found.last().copied().unwrap_or(0);
            let list = Command::identify(cns::NS_ACTIVE_LIST, last, 0);
            let data = match self.admin.read(list, IDENTIFY_LEN) {
                Ok(data) => data,
                Err(Failure::Status(status)) if !status.may_retry() && found.is_empty() => {
                    return every();
                }
                Err(failure) => return Err(failure),
            };
            for index in 0..LIST_ENTRIES {
                let nsid = le32(&data, 4 * index);
                // They rise; anything else would have this go on for ever.
                if nsid <= found.last().copied().unwrap_or(0) {
                    return Ok(found);
                }
                found.push(nsid);
            }
        }
    }

    /// `nvme_identify_ns`: `None` if there is no such namespace, or it is
    /// of another command set than NVM.
    fn identify(&self, nsid: u32) -> Result<Option<IdNs>, Failure> {
        if !self.is_nvm(nsid)? {
            return Ok(None);
        }
        let data = self
            .admin
            .read(Command::identify(cns::NS, nsid, 0), IDENTIFY_LEN)?;
        let id = IdNs::parse(&data);
        Ok((id.ncap != 0).then_some(id))
    }

    /// Whether the namespace is of the NVM command set, from the list of its
    /// identifiers (`nvme_identify_ns_descs`).
    fn is_nvm(&self, nsid: u32) -> Result<bool, Failure> {
        const CSI: u8 = 4;
        if cap::css(self.description.capabilities) & cap::CSS_CSI == 0
            || self.description.version < vs(1, 3, 0)
            || self.description.quirks & quirk::NO_NS_DESC_LIST != 0
        {
            return Ok(true);
        }
        let list = Command::identify(cns::NS_DESC_LIST, nsid, 0);
        let data = self.admin.read(list, IDENTIFY_LEN)?;
        let mut at = 0;
        while at + 4 < data.len() && data[at + 1] != 0 {
            if data[at] == CSI {
                if data[at + 4] != 0 {
                    kernel::dev_warn!(
                        self.admin.dev(),
                        "namespace {} has command set {}, which is not supported\n",
                        nsid,
                        data[at + 4]
                    );
                }
                return Ok(data[at + 4] == 0);
            }
            at += 4 + usize::from(data[at + 1]);
        }
        Ok(true)
    }

    /// Make a disk of namespace `nsid` (`nvme_alloc_ns`,
    /// `nvme_update_ns_info_block`): `None` if it cannot be one.
    fn add(&self, nsid: u32, id: &IdNs) -> Result<Option<GenDisk<NvmeDisk>>> {
        let Some(tags) = &self.tags else {
            return Ok(None);
        };
        let dev = self.admin.dev();
        let shift = u32::from(id.block_shift);
        if shift < SECTOR_SHIFT || GenDiskBuilder::validate_block_size(1 << shift.min(31)).is_err()
        {
            kernel::dev_warn!(dev, "invalid LBA data size {}, skipping namespace\n", shift);
            return Ok(None);
        }
        if id.metadata != 0 {
            kernel::dev_warn!(
                dev,
                "namespace {} has {} bytes of metadata per block, which is not supported\n",
                nsid,
                id.metadata
            );
            return Ok(None);
        }
        let Some(capacity) = id.nsze.checked_mul(1 << (shift - SECTOR_SHIFT)) else {
            return Ok(None);
        };
        let description = &self.description;
        let zero_by_deallocating = description.quirks & quirk::DEALLOCATE_ZEROES != 0
            && description.id.oncs & IdCtrl::ONCS_DSM != 0;
        let namespace = Namespace {
            nsid,
            block_shift: shift,
            deallocate_zeroes: id.zeroing_may_deallocate(),
            zero_by_deallocating,
            host: self.host.clone(),
            queues: self.queues.clone(),
        };
        let max_bytes = (description.max_hw_sectors as usize) << SECTOR_SHIFT;
        let block = 1u32 << shift;
        let disk = GenDiskBuilder::new()
            .logical_block_size(block)?
            .physical_block_size(physical_block_size(id, block))?
            .capacity_sectors(capacity)
            .read_only(id.is_read_only())
            .write_cache(description.id.vwc & IdCtrl::VWC_PRESENT != 0)
            .max_hw_sectors(description.max_hw_sectors)
            // `nvme_max_drv_segments`.
            .max_segments(description.max_hw_sectors / 8 + 1)
            .max_segment_size(u32::MAX)
            .max_mapped_size(if dma::maps_in_place() { max_bytes } else { 0 })
            .max_hw_discard_sectors(self.max_discard_sectors(shift))
            .discard_granularity(discard_granularity(id, block))
            // The command counts blocks in 16 bits, which a controller's limit
            // may exceed.
            .max_write_zeroes_sectors(if zero_by_deallocating {
                u32::MAX
            } else {
                let most = 0x1_0000u32.saturating_mul(1 << (shift - SECTOR_SHIFT));
                description.max_zeroes_sectors.min(most)
            })
            // Linux counts the namespaces of a subsystem instead, which is
            // the same unless numbers are left out. By its number a disk
            // has the same name after the driver was started again.
            .build(
                fmt!("nvme{}n{}", self.instance, nsid),
                tags.clone(),
                Arc::new(namespace, GFP_KERNEL)?,
            )?;
        kernel::dev_info!(
            dev,
            "[{}] {} {}-byte logical blocks ({} MiB)\n",
            disk.name(),
            id.nsze,
            block,
            capacity >> 11
        );
        Ok(Some(disk))
    }

    /// The most sectors a request may deallocate: 0 if there is no such
    /// command.
    fn max_discard_sectors(&self, shift: u32) -> u32 {
        if self.description.id.oncs & IdCtrl::ONCS_DSM == 0 {
            return 0;
        }
        match self.description.dmrsl {
            0 => u32::MAX,
            blocks => blocks.saturating_mul(1 << (shift - SECTOR_SHIFT)),
        }
    }
}

/// What the namespace writes without reading first and in one piece also if
/// the power fails, as `nvme_update_disk_info` has it, but no more than a
/// page.
fn physical_block_size(id: &IdNs, block: u32) -> u32 {
    let preferred = if id.nsfeat >> 4 != 0 {
        1 + u32::from(id.npwg)
    } else {
        1
    };
    let atomic = if id.nsfeat & 1 << 1 != 0 && id.nawupf != 0 {
        1 + u32::from(id.nawupf)
    } else {
        1
    };
    let size = block.saturating_mul(preferred.min(atomic));
    if size.is_power_of_two() {
        size.min(4096)
    } else {
        block
    }
}

/// `nvme_update_disk_info`'s discard granularity, from the fields every
/// controller has.
fn discard_granularity(id: &IdNs, block: u32) -> u32 {
    let features = id.nsfeat >> 4;
    let granularity = if features & 1 != 0 {
        1 + u32::from(id.npdg)
    } else {
        1
    };
    let alignment = if features != 0 {
        1 + u32::from(id.npda)
    } else {
        1
    };
    granularity
        .max(alignment)
        .checked_mul(block)
        .unwrap_or(block)
}
